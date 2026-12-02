use crate::auth::{is_sensitive_header_name, write_atomic_0600, REDACTED_VALUE};
use crate::llm::providers::{
    find_builtin_provider, resolve_provider, CustomProviderConfig, ModelSpec, ProviderApi,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMode {
    /// Prefer native multiplexer/terminal APIs (tmux/WezTerm/Kitty/Zellij),
    /// use PTY buffer if inside `tbrief wrap`, otherwise fall back to command telemetry.
    #[default]
    Auto,
    /// Automatically wrap interactive shell sessions in the built-in transparent VT100 PTY proxy
    /// when no native multiplexer capture API is present.
    Pty,
    /// Only use native multiplexer/terminal capture APIs; bare terminals use telemetry only.
    Multiplexer,
    /// Never capture command stdout/stderr; only record command text, cwd, git branch, exit code, and duration.
    Telemetry,
}

impl CaptureMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pty => "pty",
            Self::Multiplexer => "multiplexer",
            Self::Telemetry => "telemetry",
        }
    }

    pub fn next(&self) -> Self {
        match self {
            Self::Auto => Self::Pty,
            Self::Pty => Self::Multiplexer,
            Self::Multiplexer => Self::Telemetry,
            Self::Telemetry => Self::Auto,
        }
    }

    pub fn prev(&self) -> Self {
        match self {
            Self::Auto => Self::Telemetry,
            Self::Pty => Self::Auto,
            Self::Multiplexer => Self::Pty,
            Self::Telemetry => Self::Multiplexer,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub capture: CaptureConfig,
    pub title: TitleConfig,
    pub trigger: TriggerConfig,
    pub memory: MemoryConfig,
    pub llm: LlmConfig,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, CustomProviderConfig>,
    pub redaction: RedactionConfig,
    pub daemon: DaemonConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub mode: CaptureMode,
    pub max_lines_per_cmd: usize,
    pub head_lines: usize,
    pub tail_lines: usize,
    pub max_chars_per_cmd: usize,
    pub poll_running_interval_secs: u64,
    pub poll_max_interval_secs: u64,
    pub skip_unchanged_poll: bool,
    pub interactive_commands: Vec<String>,
    pub pty_scrollback_lines: usize,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            mode: CaptureMode::Auto,
            max_lines_per_cmd: 60,
            head_lines: 15,
            tail_lines: 35,
            max_chars_per_cmd: 1800,
            poll_running_interval_secs: 15,
            poll_max_interval_secs: 300,
            skip_unchanged_poll: true,
            interactive_commands: vec![
                "agy", "claude", "codex", "gemini", "aider", "vim", "nvim", "vi", "nano", "emacs",
                "htop", "top", "btop", "less", "more", "man", "watch", "ssh", "mosh", "tmux",
                "zellij", "lazygit", "tig", "k9s",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            pty_scrollback_lines: 1000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TmuxTarget {
    Window,
    Pane,
    #[default]
    Both,
    UserVar,
}

impl TmuxTarget {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Pane => "pane",
            Self::Both => "both",
            Self::UserVar => "uservar",
        }
    }

    pub fn next(&self) -> Self {
        match self {
            Self::Both => Self::Window,
            Self::Window => Self::Pane,
            Self::Pane => Self::UserVar,
            Self::UserVar => Self::Both,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TmuxMultiPaneStrategy {
    #[default]
    Active,
    Merge,
}

impl TmuxMultiPaneStrategy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Merge => "merge",
        }
    }

    pub fn toggle(&self) -> Self {
        match self {
            Self::Active => Self::Merge,
            Self::Merge => Self::Active,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TitleConfig {
    pub enabled: bool,
    pub max_width: usize,
    pub template: String,
    pub show_status_icon: bool,
    pub tmux_target: TmuxTarget,
    pub tmux_multi_pane: TmuxMultiPaneStrategy,
}

impl Default for TitleConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_width: 28,
            template: "{icon} {title}".to_string(),
            show_status_icon: true,
            tmux_target: TmuxTarget::Both,
            tmux_multi_pane: TmuxMultiPaneStrategy::Active,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TriggerConfig {
    pub debounce_secs: u64,
    pub min_commands: usize,
    pub immediate_on_error: bool,
    pub immediate_on_repo_change: bool,
    pub skip_trivial_commands: bool,
    pub trivial_commands: Vec<String>,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            debounce_secs: 4,
            min_commands: 1,
            immediate_on_error: true,
            immediate_on_repo_change: true,
            skip_trivial_commands: true,
            trivial_commands: vec![
                "ls", "ll", "la", "l", "pwd", "clear", "cls", "history", "tbrief", "tbr", "exit",
                "fg", "bg", "jobs", "true", "false", "whoami", "date",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    /// Maximum unsummarized events kept in L0 ring buffer per session.
    pub max_l0_events: usize,
    /// Maximum episodic milestones retained in L2 per session.
    pub max_l2_episodes: usize,
    /// Automatically clean up inactive sessions older than N days from SQLite.
    pub retention_days: u64,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            max_l0_events: 25,
            max_l2_episodes: 50,
            retention_days: 14,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// Primary model (`provider/model`) for `tbrief sum` & `-q` queries.
    /// Empty (`""`) automatically picks the first authenticated provider's default model.
    pub model: String,
    /// Lightweight model (`provider/model`) for background window titles & L1 transitions.
    /// Empty (`""`) follows `model` (or uses the provider's lightweight default in auto mode).
    pub small_model: String,
    pub disable_title_thinking: bool,
    pub timeout_secs: u64,
    pub temperature: f32,
    pub language: String,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            small_model: String::new(),
            disable_title_thinking: true,
            timeout_secs: 25,
            temperature: 0.2,
            language: "zh-CN".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomRedactionRule {
    pub name: String,
    pub pattern: String,
    #[serde(default)]
    pub placeholder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RedactionConfig {
    pub enabled: bool,
    pub consistent_placeholders: bool,
    pub redact_api_keys: bool,
    pub redact_cli_secrets: bool,
    pub redact_env_values: bool,
    pub redact_high_entropy: bool,
    pub redact_ips: bool,
    pub redact_private_ips_only: bool,
    pub redact_emails: bool,
    pub redact_home_dir: bool,
    pub entropy_min_len: usize,
    pub entropy_threshold: f64,
    pub sensitive_env_patterns: Vec<String>,
    pub env_value_min_len: usize,
    pub ignore_leading_space: bool,
    pub ignored_commands: Vec<String>,
    pub ignored_dirs: Vec<String>,
    pub allow_patterns: Vec<String>,
    pub custom_rules: Vec<CustomRedactionRule>,
}

impl Default for RedactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            consistent_placeholders: true,
            redact_api_keys: true,
            redact_cli_secrets: true,
            redact_env_values: true,
            redact_high_entropy: true,
            redact_ips: false,
            redact_private_ips_only: false,
            redact_emails: false,
            redact_home_dir: true,
            entropy_min_len: 20,
            entropy_threshold: 4.2,
            sensitive_env_patterns: vec![
                "*KEY*",
                "*TOKEN*",
                "*SECRET*",
                "*PASS*",
                "*CREDENTIAL*",
                "*AUTH*",
                "*COOKIE*",
                "*PRIVATE*",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            env_value_min_len: 8,
            ignore_leading_space: true,
            ignored_commands: vec![
                "pass *",
                "gpg *",
                "vault *",
                "*cat *.env*",
                "*less *.env*",
                "*more *.env*",
                "*vim *.env*",
                "*nvim *.env*",
                "*nano *.env*",
                "*cat *id_rsa*",
                "*cat *id_ed25519*",
                "*cat *id_ecdsa*",
                "*kubectl*get*secret*-o*",
                "*security find-*-password*",
                "*aws sts get-*",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            ignored_dirs: vec!["~/.ssh".to_string(), "~/.gnupg".to_string()],
            allow_patterns: Vec::new(),
            custom_rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    /// Automatically exit the background daemon after N seconds of complete inactivity (0 = never).
    pub idle_exit_secs: u64,
    pub log_level: String,
    pub max_log_size_mb: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            idle_exit_secs: 7200,
            log_level: "info".to_string(),
            max_log_size_mb: 10,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_file: PathBuf,
    pub auth_file: PathBuf,
    pub data_dir: PathBuf,
    pub db_file: PathBuf,
    pub runtime_dir: PathBuf,
    pub socket_file: PathBuf,
    pub log_file: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Self {
        let config_dir = std::env::var_os("TERMBRIEF_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::config_dir().map(|d| d.join("termbrief")))
            .unwrap_or_else(|| PathBuf::from("/tmp/termbrief-config"));

        let data_dir = std::env::var_os("TERMBRIEF_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::data_local_dir().map(|d| d.join("termbrief")))
            .unwrap_or_else(|| PathBuf::from("/tmp/termbrief-data"));

        let auth_file = std::env::var_os("TERMBRIEF_AUTH_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("auth.json"));

        // SAFETY: `getuid(2)` is always safe to call and has no preconditions.
        let uid = unsafe { libc::getuid() };
        let runtime_dir = std::env::var_os("TERMBRIEF_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::runtime_dir().map(|d| d.join("termbrief")))
            .unwrap_or_else(|| std::env::temp_dir().join(format!("termbrief-{uid}")));

        let socket_file = std::env::var_os("TERMBRIEF_SOCKET_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| runtime_dir.join("tbriefd.sock"));

        Self {
            config_file: config_dir.join("config.toml"),
            auth_file,
            db_file: data_dir.join("memory.db"),
            log_file: data_dir.join("daemon.log"),
            data_dir,
            runtime_dir,
            socket_file,
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        if let Some(parent) = self.config_file.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create config dir {:?}", parent))?;
        }
        fs::create_dir_all(&self.data_dir)
            .with_context(|| format!("Failed to create data dir {:?}", self.data_dir))?;
        fs::create_dir_all(&self.runtime_dir)
            .with_context(|| format!("Failed to create runtime dir {:?}", self.runtime_dir))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.runtime_dir, fs::Permissions::from_mode(0o700));
            let _ = fs::set_permissions(&self.data_dir, fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let mut cfg = Self::load_file_only(path)?;

        // Environment variable overrides for ergonomic `.zshrc` / shell config usage
        if let Ok(mode) = std::env::var("TERMBRIEF_CAPTURE_MODE") {
            match mode.trim().to_ascii_lowercase().as_str() {
                "auto" => cfg.capture.mode = CaptureMode::Auto,
                "pty" => cfg.capture.mode = CaptureMode::Pty,
                "multiplexer" => cfg.capture.mode = CaptureMode::Multiplexer,
                "telemetry" => cfg.capture.mode = CaptureMode::Telemetry,
                _ => {}
            }
        }
        if let Ok(model) = std::env::var("TERMBRIEF_MODEL") {
            if !model.trim().is_empty() {
                cfg.llm.model = model.trim().to_string();
            }
        }
        if let Ok(small_model) = std::env::var("TERMBRIEF_SMALL_MODEL") {
            if !small_model.trim().is_empty() {
                cfg.llm.small_model = small_model.trim().to_string();
            }
        }

        Ok(cfg)
    }

    /// Load configuration strictly from the TOML file (or default if missing), without env overrides.
    pub fn load_file_only(path: &Path) -> Result<Self> {
        if path.exists() {
            let content = fs::read_to_string(path)
                .with_context(|| format!("Failed to read config file {:?}", path))?;
            toml::from_str::<Config>(&content)
                .with_context(|| format!("Failed to parse TOML config {:?}", path))
        } else {
            Ok(Config::default())
        }
    }

    pub fn validate(&self) -> Result<()> {
        for (id, prov) in &self.providers {
            let trimmed_id = id.trim();
            if trimmed_id.is_empty() || trimmed_id.contains('/') {
                anyhow::bail!("providers 键名无效 '{}': 不能为空且不能包含 '/'", id);
            }
            let url = prov.base_url.trim();
            if find_builtin_provider(trimmed_id).is_none() && url.is_empty() {
                anyhow::bail!("自定义服务商 [providers.{}] 必须填写 base_url", trimmed_id);
            }
            if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
                anyhow::bail!(
                    "providers.{}.base_url 必须以 http:// 或 https:// 开头",
                    trimmed_id
                );
            }
        }

        if !self.llm.model.trim().is_empty() {
            let spec = ModelSpec::parse(&self.llm.model)?;
            if resolve_provider(&spec.provider_id, &self.providers).is_none() {
                anyhow::bail!(
                    "llm.model 中的服务商 '{}' 未找到：请使用内置服务商或在 [providers.{}] 中定义",
                    spec.provider_id,
                    spec.provider_id
                );
            }
        }

        if !self.llm.small_model.trim().is_empty() {
            let spec = ModelSpec::parse(&self.llm.small_model)?;
            if resolve_provider(&spec.provider_id, &self.providers).is_none() {
                anyhow::bail!(
                    "llm.small_model 中的服务商 '{}' 未找到：请使用内置服务商或在 [providers.{}] 中定义",
                    spec.provider_id,
                    spec.provider_id
                );
            }
        }

        if !(0.0..=2.0).contains(&self.llm.temperature) {
            anyhow::bail!("llm.temperature 需在 0.0 ~ 2.0 范围内");
        }
        if self.title.max_width < 8 {
            anyhow::bail!("title.max_width 至少为 8");
        }
        let lvl = self.daemon.log_level.trim().to_ascii_lowercase();
        if !matches!(lvl.as_str(), "error" | "warn" | "info" | "debug" | "trace") {
            anyhow::bail!(
                "daemon.log_level 无效 '{}': 支持 error | warn | info | debug | trace",
                self.daemon.log_level
            );
        }
        crate::redactor::RedactorEngine::new(self.redaction.clone())?;
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_preserving_comments(path)
    }

    /// Return a copy of `Config` with sensitive `providers.<id>.extra_headers` values masked
    /// for safe terminal output (e.g. `tbrief config show`).
    pub fn redacted_for_display(&self) -> Self {
        let mut copy = self.clone();
        for prov in copy.providers.values_mut() {
            for (k, v) in &mut prov.extra_headers {
                if is_sensitive_header_name(k) {
                    *v = REDACTED_VALUE.to_owned();
                }
            }
        }
        copy
    }

    /// Save configuration atomically while preserving existing block & inline comments in `config.toml`.
    pub fn save_preserving_comments(&self, path: &Path) -> Result<()> {
        self.validate()?;

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let base_text = if path.exists() {
            fs::read_to_string(path).unwrap_or_else(|_| Self::default_commented_toml().to_string())
        } else {
            Self::default_commented_toml().to_string()
        };

        let mut doc = base_text.parse::<DocumentMut>().unwrap_or_else(|_| {
            Self::default_commented_toml()
                .parse::<DocumentMut>()
                .unwrap_or_else(|_| DocumentMut::new())
        });

        {
            let tbl = ensure_table(&mut doc, "capture");
            set_val(tbl, "mode", self.capture.mode.as_str());
            set_val(
                tbl,
                "max_lines_per_cmd",
                self.capture.max_lines_per_cmd as i64,
            );
            set_val(tbl, "head_lines", self.capture.head_lines as i64);
            set_val(tbl, "tail_lines", self.capture.tail_lines as i64);
            set_val(
                tbl,
                "max_chars_per_cmd",
                self.capture.max_chars_per_cmd as i64,
            );
            set_val(
                tbl,
                "poll_running_interval_secs",
                self.capture.poll_running_interval_secs as i64,
            );
            set_val(
                tbl,
                "poll_max_interval_secs",
                self.capture.poll_max_interval_secs as i64,
            );
            set_val(tbl, "skip_unchanged_poll", self.capture.skip_unchanged_poll);
            set_str_array(
                tbl,
                "interactive_commands",
                &self.capture.interactive_commands,
            );
            set_val(
                tbl,
                "pty_scrollback_lines",
                self.capture.pty_scrollback_lines as i64,
            );
        }

        {
            let tbl = ensure_table(&mut doc, "title");
            set_val(tbl, "enabled", self.title.enabled);
            set_val(tbl, "max_width", self.title.max_width as i64);
            set_val(tbl, "template", self.title.template.as_str());
            set_val(tbl, "show_status_icon", self.title.show_status_icon);
            set_val(tbl, "tmux_target", self.title.tmux_target.as_str());
            set_val(tbl, "tmux_multi_pane", self.title.tmux_multi_pane.as_str());
        }

        {
            let tbl = ensure_table(&mut doc, "trigger");
            set_val(tbl, "debounce_secs", self.trigger.debounce_secs as i64);
            set_val(tbl, "min_commands", self.trigger.min_commands as i64);
            set_val(tbl, "immediate_on_error", self.trigger.immediate_on_error);
            set_val(
                tbl,
                "immediate_on_repo_change",
                self.trigger.immediate_on_repo_change,
            );
            set_val(
                tbl,
                "skip_trivial_commands",
                self.trigger.skip_trivial_commands,
            );
            set_str_array(tbl, "trivial_commands", &self.trigger.trivial_commands);
        }

        {
            let tbl = ensure_table(&mut doc, "memory");
            set_val(tbl, "max_l0_events", self.memory.max_l0_events as i64);
            set_val(tbl, "max_l2_episodes", self.memory.max_l2_episodes as i64);
            set_val(tbl, "retention_days", self.memory.retention_days as i64);
        }

        {
            let tbl = ensure_table(&mut doc, "llm");
            // Prune obsolete fields if saving over an older file
            for old_key in [
                "base_url",
                "api_key",
                "api_key_env",
                "title_model",
                "summary_model",
                "extra_headers",
            ] {
                tbl.remove(old_key);
            }
            set_val(tbl, "model", self.llm.model.as_str());
            set_val(tbl, "small_model", self.llm.small_model.as_str());
            set_val(
                tbl,
                "disable_title_thinking",
                self.llm.disable_title_thinking,
            );
            set_val(tbl, "timeout_secs", self.llm.timeout_secs as i64);
            let temp_rounded = ((self.llm.temperature as f64) * 100.0).round() / 100.0;
            set_val(tbl, "temperature", temp_rounded);
            set_val(tbl, "language", self.llm.language.as_str());
        }

        if self.providers.is_empty() {
            doc.remove("providers");
        } else {
            let mut providers_tbl = Table::new();
            providers_tbl.set_implicit(true);
            for (id, p) in &self.providers {
                let mut pt = Table::new();
                if let Some(ref name) = p.name {
                    if !name.trim().is_empty() {
                        pt["name"] = toml_edit::value(name.trim());
                    }
                }
                if p.api != ProviderApi::OpenaiCompatible {
                    pt["api"] = toml_edit::value(p.api.as_str());
                }
                if !p.base_url.trim().is_empty() {
                    pt["base_url"] = toml_edit::value(p.base_url.trim());
                }
                if !p.env.is_empty() {
                    set_str_array(&mut pt, "env", &p.env);
                }
                if !p.models.is_empty() {
                    set_str_array(&mut pt, "models", &p.models);
                }
                if !p.extra_headers.is_empty() {
                    let mut hdr = InlineTable::new();
                    for (hk, hv) in &p.extra_headers {
                        hdr.insert(hk, Value::from(hv.as_str()));
                    }
                    pt["extra_headers"] = Item::Value(Value::InlineTable(hdr));
                }
                providers_tbl.insert(id, Item::Table(pt));
            }
            doc.insert("providers", Item::Table(providers_tbl));
        }

        {
            let tbl = ensure_table(&mut doc, "redaction");
            set_val(tbl, "enabled", self.redaction.enabled);
            set_val(
                tbl,
                "consistent_placeholders",
                self.redaction.consistent_placeholders,
            );
            set_val(tbl, "redact_api_keys", self.redaction.redact_api_keys);
            set_val(tbl, "redact_cli_secrets", self.redaction.redact_cli_secrets);
            set_val(tbl, "redact_env_values", self.redaction.redact_env_values);
            set_val(
                tbl,
                "redact_high_entropy",
                self.redaction.redact_high_entropy,
            );
            set_val(tbl, "redact_ips", self.redaction.redact_ips);
            set_val(
                tbl,
                "redact_private_ips_only",
                self.redaction.redact_private_ips_only,
            );
            set_val(tbl, "redact_emails", self.redaction.redact_emails);
            set_val(tbl, "redact_home_dir", self.redaction.redact_home_dir);
            set_val(
                tbl,
                "entropy_min_len",
                self.redaction.entropy_min_len as i64,
            );
            let ent_rounded = (self.redaction.entropy_threshold * 100.0).round() / 100.0;
            set_val(tbl, "entropy_threshold", ent_rounded);
            set_str_array(
                tbl,
                "sensitive_env_patterns",
                &self.redaction.sensitive_env_patterns,
            );
            set_val(
                tbl,
                "env_value_min_len",
                self.redaction.env_value_min_len as i64,
            );
            set_val(
                tbl,
                "ignore_leading_space",
                self.redaction.ignore_leading_space,
            );
            set_str_array(tbl, "ignored_commands", &self.redaction.ignored_commands);
            set_str_array(tbl, "ignored_dirs", &self.redaction.ignored_dirs);
            set_str_array(tbl, "allow_patterns", &self.redaction.allow_patterns);

            if self.redaction.custom_rules.is_empty() {
                tbl.remove("custom_rules");
            } else {
                let mut aot = ArrayOfTables::new();
                for r in &self.redaction.custom_rules {
                    let mut rt = Table::new();
                    rt["name"] = toml_edit::value(r.name.as_str());
                    rt["pattern"] = toml_edit::value(r.pattern.as_str());
                    if let Some(ref ph) = r.placeholder {
                        if !ph.trim().is_empty() {
                            rt["placeholder"] = toml_edit::value(ph.as_str());
                        }
                    }
                    aot.push(rt);
                }
                tbl.insert("custom_rules", Item::ArrayOfTables(aot));
            }
        }

        {
            let tbl = ensure_table(&mut doc, "daemon");
            set_val(tbl, "idle_exit_secs", self.daemon.idle_exit_secs as i64);
            set_val(tbl, "log_level", self.daemon.log_level.as_str());
            set_val(tbl, "max_log_size_mb", self.daemon.max_log_size_mb as i64);
        }

        let serialized = doc.to_string();
        write_atomic_0600(path, serialized.as_bytes())?;

        Ok(())
    }

    /// Update well-known dotted configuration keys via `tbrief config set <key> <value>`.
    pub fn set_key(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "capture.mode" => {
                self.capture.mode = match value.to_ascii_lowercase().as_str() {
                    "auto" => CaptureMode::Auto,
                    "pty" => CaptureMode::Pty,
                    "multiplexer" => CaptureMode::Multiplexer,
                    "telemetry" => CaptureMode::Telemetry,
                    _ => anyhow::bail!(
                        "Invalid capture.mode '{}': expected auto | pty | multiplexer | telemetry",
                        value
                    ),
                };
            }
            "capture.max_lines_per_cmd" => self.capture.max_lines_per_cmd = value.parse()?,
            "capture.poll_running_interval_secs" => {
                self.capture.poll_running_interval_secs = value.parse()?;
            }
            "capture.poll_max_interval_secs" => {
                self.capture.poll_max_interval_secs = value.parse()?;
            }
            "capture.skip_unchanged_poll" => self.capture.skip_unchanged_poll = value.parse()?,
            "title.enabled" => self.title.enabled = value.parse()?,
            "title.max_width" => self.title.max_width = value.parse()?,
            "title.template" => self.title.template = value.to_string(),
            "title.show_status_icon" => self.title.show_status_icon = value.parse()?,
            "trigger.debounce_secs" => self.trigger.debounce_secs = value.parse()?,
            "trigger.min_commands" => self.trigger.min_commands = value.parse()?,
            "llm.model" => self.llm.model = value.trim().to_string(),
            "llm.small_model" => self.llm.small_model = value.trim().to_string(),
            "llm.disable_title_thinking" => self.llm.disable_title_thinking = value.parse()?,
            "llm.language" => self.llm.language = value.trim().to_string(),
            "llm.temperature" => self.llm.temperature = value.parse()?,
            "llm.timeout_secs" => self.llm.timeout_secs = value.parse()?,
            "redaction.enabled" => self.redaction.enabled = value.parse()?,
            "redaction.consistent_placeholders" => {
                self.redaction.consistent_placeholders = value.parse()?;
            }
            "redaction.redact_api_keys" => self.redaction.redact_api_keys = value.parse()?,
            "redaction.redact_cli_secrets" => self.redaction.redact_cli_secrets = value.parse()?,
            "redaction.redact_env_values" => self.redaction.redact_env_values = value.parse()?,
            "redaction.redact_high_entropy" => {
                self.redaction.redact_high_entropy = value.parse()?;
            }
            "redaction.redact_ips" => self.redaction.redact_ips = value.parse()?,
            "redaction.redact_private_ips_only" => {
                self.redaction.redact_private_ips_only = value.parse()?;
            }
            "redaction.redact_emails" => self.redaction.redact_emails = value.parse()?,
            "redaction.redact_home_dir" => self.redaction.redact_home_dir = value.parse()?,
            "redaction.entropy_min_len" => self.redaction.entropy_min_len = value.parse()?,
            "redaction.entropy_threshold" => self.redaction.entropy_threshold = value.parse()?,
            "redaction.ignore_leading_space" => {
                self.redaction.ignore_leading_space = value.parse()?;
            }
            "daemon.idle_exit_secs" => self.daemon.idle_exit_secs = value.parse()?,
            "daemon.log_level" => {
                let lvl = value.trim().to_ascii_lowercase();
                if !matches!(lvl.as_str(), "error" | "warn" | "info" | "debug" | "trace") {
                    anyhow::bail!(
                        "Invalid daemon.log_level '{}': expected error | warn | info | debug | trace",
                        value
                    );
                }
                self.daemon.log_level = lvl;
            }
            "daemon.max_log_size_mb" => self.daemon.max_log_size_mb = value.parse()?,
            _ => anyhow::bail!(
                "Unsupported config key '{}'. Use `tbrief model`, `tbrief auth`, `tbrief config` TUI, or edit config.toml.",
                key
            ),
        }
        Ok(())
    }

    pub fn default_commented_toml() -> &'static str {
        r#"# termbrief (CLI: tbrief) 配置文件
# 凭证独立存储于 ~/.local/share/termbrief/auth.json (运行 `tbrief auth` 一键绑定)

[capture]
# 终端内容采集模式:
# - "auto"        : 优先使用 tmux/WezTerm/Kitty/Zellij 原生屏幕采集；若在 tbrief wrap 内则读取 PTY 缓冲；裸终端降级为命令元数据
# - "pty"         : 在无原生 API 的普通终端下，自动通过内置透明 VT100 PTY 代理启动 Shell，捕获完整 stdout/stderr
# - "multiplexer" : 仅使用终端复用器/模拟器原生接口，普通终端仅采集命令元数据
# - "telemetry"   : 零输出采集模式，仅采集 命令原文 + 目录 + Git分支 + 退出码 + 耗时
mode = "auto"
max_lines_per_cmd = 60
head_lines = 15
tail_lines = 35
max_chars_per_cmd = 1800
poll_running_interval_secs = 15 # 长耗时命令初始轮询间隔 (0 = 关闭后台轮询)
poll_max_interval_secs = 300    # 长耗时命令指数退避上限 (15s -> 60s -> 300s)
skip_unchanged_poll = true      # 屏幕增量输出未发生变化时跳过轮询 LLM 请求
# 长驻交互式 TUI / REPL 命令：首次满间隔后仅生成一次运行态标题，不再重复定时轮询
interactive_commands = ["agy", "claude", "codex", "gemini", "aider", "vim", "nvim", "vi", "nano", "emacs", "htop", "top", "btop", "less", "more", "man", "watch", "ssh", "mosh", "tmux", "zellij", "lazygit", "tig", "k9s"]
pty_scrollback_lines = 1000

[title]
enabled = true
max_width = 28                  # 中英文感知显示宽度上限 (中文占2字符宽)
template = "{icon} {title}"     # 占位符: {icon}, {title}, {status}
show_status_icon = true
tmux_target = "both"            # "window" | "pane" | "both" | "uservar"
tmux_multi_pane = "active"      # "active" | "merge"

[trigger]
debounce_secs = 4               # 连续执行命令防抖秒数
min_commands = 1
immediate_on_error = true
immediate_on_repo_change = true
skip_trivial_commands = true
trivial_commands = ["ls", "ll", "la", "l", "pwd", "clear", "cls", "history", "tbrief", "tbr", "exit", "fg", "bg", "jobs", "true", "false", "whoami", "date"]

[memory]
max_l0_events = 25
max_l2_episodes = 50
retention_days = 14

[llm]
# 推荐直接运行 `tbrief auth` 绑定服务商凭证，再运行 `tbrief model` 模糊搜索选模型。
# 格式: "provider/model" (例如 "deepseek/deepseek-chat", "anthropic/claude-sonnet-4-5", "ollama/qwen2.5-coder:3b")
# 留空 ("") 时会自动选用首个已配置凭证 (auth.json 或环境变量) 服务商的默认推荐模型
model = ""
small_model = ""                # 高频窗口标题与增量记忆轻量模型；留空自动跟随主模型
disable_title_thinking = true   # 高频标题与增量更新时自动关闭混合推理思考模式 (省 Token 且防截断)
timeout_secs = 25
temperature = 0.2
language = "zh-CN"

# 自定义服务商或覆盖内置服务商网关地址示例 (内置主流服务商无需声明此段):
# [providers.my-gateway]
# name = "公司内网网关"
# api = "openai-compatible"     # "openai-compatible" (默认) | "anthropic"
# base_url = "https://llm.corp.example.com/v1"
# env = ["CORP_LLM_API_KEY"]    # 可选环境变量名 (也可运行 `tbrief auth` 存入 auth.json)
# models = ["qwen3-32b", "deepseek-v3"]

[redaction]
enabled = true
# 同一会话内将相同敏感串映射为稳定编号 (如 <SECRET_1>, <IP_1>)，保留排障因果拓扑
consistent_placeholders = true

# 内置脱敏模块开关
redact_api_keys = true          # OpenAI/Anthropic/AWS/GitHub/GitLab/Slack/Google/JWT/PEM私钥
redact_cli_secrets = true       # --password / --token / Authorization: Bearer / URL内嵌密码 / KEY=VALUE
redact_env_values = true        # 纯内存匹配当前环境中的敏感环境变量值
redact_high_entropy = true      # 香农信息熵检测未知随机密钥串
redact_ips = false              # 是否脱敏 IPv4 地址
redact_private_ips_only = false # 开启 redact_ips 时是否仅脱敏内网地址 (10.x / 172.16-31.x / 192.168.x)
redact_emails = false           # 是否脱敏邮箱地址
redact_home_dir = true          # 将当前用户家目录替换为 ~

# 高熵检测阈值
entropy_min_len = 20
entropy_threshold = 4.2

# 环境变量名敏感通配规则
sensitive_env_patterns = ["*KEY*", "*TOKEN*", "*SECRET*", "*PASS*", "*CREDENTIAL*", "*AUTH*", "*COOKIE*", "*PRIVATE*"]
env_value_min_len = 8

# 零采集阻断区
ignore_leading_space = true     # 以空格开头的命令跳过采集 (符合 Zsh HIST_IGNORE_SPACE 习惯)
ignored_commands = [
    "pass *",
    "gpg *",
    "vault *",
    "*cat *.env*",
    "*less *.env*",
    "*more *.env*",
    "*vim *.env*",
    "*nvim *.env*",
    "*nano *.env*",
    "*cat *id_rsa*",
    "*cat *id_ed25519*",
    "*cat *id_ecdsa*",
    "*kubectl*get*secret*-o*",
    "*security find-*-password*",
    "*aws sts get-*",
]
ignored_dirs = ["~/.ssh", "~/.gnupg"]

# 白名单正则 (匹配到的 token 不会被高熵或内置规则误伤)
allow_patterns = []

# 自定义脱敏正则规则示例:
# [[redaction.custom_rules]]
# name = "CORP_HOST"
# pattern = "[a-z0-9-]+\\.internal\\.corp\\.com"
# placeholder = "CORP_HOST"

[daemon]
idle_exit_secs = 7200
log_level = "info"              # 日志级别: "error" | "warn" | "info" | "debug" | "trace"
max_log_size_mb = 10            # 单个日志文件轮转上限 (MB)，位置: ~/.local/share/termbrief/daemon.log
"#
    }
}

fn ensure_table<'a>(doc: &'a mut DocumentMut, name: &str) -> &'a mut Table {
    if !doc[name].is_table() {
        doc[name] = Item::Table(Table::new());
    }
    match &mut doc[name] {
        Item::Table(t) => t,
        _ => unreachable!("table item ensured above"),
    }
}

/// Update a scalar/value entry in a TOML table while preserving any existing inline trailing comment.
fn set_val<V: Into<Value>>(tbl: &mut Table, key: &str, new_val: V) {
    let mut val = new_val.into();
    if let Some(existing_val) = tbl.get_mut(key).and_then(|item| item.as_value_mut()) {
        *val.decor_mut() = existing_val.decor().clone();
        *existing_val = val;
    } else {
        tbl.insert(key, Item::Value(val));
    }
}

fn set_str_array(tbl: &mut Table, key: &str, items: &[String]) {
    if let Some(existing_arr) = tbl
        .get_mut(key)
        .and_then(|i| i.as_value_mut())
        .and_then(|v| v.as_array_mut())
    {
        // Preserve multi-line formatting if existing array used newlines
        let multiline = existing_arr.iter().any(|v| {
            v.decor()
                .prefix()
                .and_then(|s| s.as_str())
                .is_some_and(|p| p.contains('\n'))
        });
        let trailing_decor = existing_arr.decor().clone();
        let trailing = existing_arr.trailing().clone();
        existing_arr.clear();
        for s in items {
            let mut v = Value::from(s.as_str());
            if multiline {
                v.decor_mut().set_prefix("\n    ");
            }
            existing_arr.push_formatted(v);
        }
        if multiline && !items.is_empty() {
            existing_arr.set_trailing("\n");
        } else {
            existing_arr.set_trailing(trailing);
        }
        *existing_arr.decor_mut() = trailing_decor;
        return;
    }

    let mut arr = Array::new();
    for s in items {
        arr.push(s.as_str());
    }
    tbl.insert(key, Item::Value(Value::Array(arr)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_save_preserving_comments_and_custom_providers() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");

        let mut initial_text = Config::default_commented_toml().to_string();
        initial_text.push_str("\n# User custom footer comment\n");
        fs::write(&cfg_path, &initial_text).unwrap();

        let mut cfg = Config::load_file_only(&cfg_path).unwrap();
        cfg.capture.mode = CaptureMode::Pty;
        cfg.llm.model = "my-gw/qwen3-32b".into();
        cfg.llm.small_model = "deepseek/deepseek-chat".into();
        cfg.providers.insert(
            "my-gw".into(),
            CustomProviderConfig {
                name: Some("内网网关".into()),
                api: ProviderApi::OpenaiCompatible,
                base_url: "https://llm.corp.example.com/v1".into(),
                env: vec!["CORP_LLM_KEY".into()],
                models: vec!["qwen3-32b".into()],
                extra_headers: BTreeMap::new(),
            },
        );
        cfg.redaction.redact_ips = true;
        cfg.redaction.custom_rules.push(CustomRedactionRule {
            name: "CORP_ID".into(),
            pattern: r"EMP-\d{6}".into(),
            placeholder: Some("EMP_ID".into()),
        });

        cfg.save_preserving_comments(&cfg_path).unwrap();

        let saved_raw = fs::read_to_string(&cfg_path).unwrap();
        // Verify original block comments, inline comments, and user custom comments survived!
        assert!(saved_raw.contains("# 终端内容采集模式:"));
        assert!(saved_raw.contains("# 中英文感知显示宽度上限"));
        assert!(saved_raw.contains("# User custom footer comment"));
        assert!(saved_raw.contains("[providers.my-gw]"));

        let reloaded = Config::load_file_only(&cfg_path).unwrap();
        assert_eq!(reloaded, cfg);
    }

    #[test]
    fn test_redacted_for_display_masks_sensitive_extra_headers() {
        let mut cfg = Config::default();
        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer top-secret-123".to_string(),
        );
        headers.insert("x-api-key".to_string(), "sk-custom-456".to_string());
        headers.insert("X-Title".to_string(), "termbrief-cli".to_string());
        cfg.providers.insert(
            "my-gw".to_string(),
            CustomProviderConfig {
                name: Some("GW".to_string()),
                api: ProviderApi::OpenaiCompatible,
                base_url: "https://gw.example.com/v1".to_string(),
                env: Vec::new(),
                models: Vec::new(),
                extra_headers: headers,
            },
        );

        let safe = cfg.redacted_for_display();
        let gw = &safe.providers["my-gw"];
        assert_eq!(gw.extra_headers["Authorization"], REDACTED_VALUE);
        assert_eq!(gw.extra_headers["x-api-key"], REDACTED_VALUE);
        assert_eq!(gw.extra_headers["X-Title"], "termbrief-cli");

        // Original config remains intact for actual HTTP calls
        assert_eq!(
            cfg.providers["my-gw"].extra_headers["Authorization"],
            "Bearer top-secret-123"
        );
    }
}
