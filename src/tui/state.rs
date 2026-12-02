use crate::auth::AuthStore;
use crate::config::{Config, CustomRedactionRule};
use crate::llm::providers::{
    collect_model_choices, resolve_active_targets, resolve_all_providers, ModelChoice, ProviderApi,
    ProviderDescriptor, ResolvedTarget,
};
use crate::redactor::RedactorEngine;
use crate::tui::picker::{filter_model_choices, fuzzy_match_score};
use regex::Regex;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Llm,
    Capture,
    Title,
    Redaction,
    Sandbox,
}

impl ActiveTab {
    pub const ALL: [ActiveTab; 5] = [
        ActiveTab::Llm,
        ActiveTab::Capture,
        ActiveTab::Title,
        ActiveTab::Redaction,
        ActiveTab::Sandbox,
    ];

    pub fn index(self) -> usize {
        match self {
            Self::Llm => 0,
            Self::Capture => 1,
            Self::Title => 2,
            Self::Redaction => 3,
            Self::Sandbox => 4,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Llm => "[1] 模型与API",
            Self::Capture => "[2] 采集与触发",
            Self::Title => "[3] 窗口标题",
            Self::Redaction => "[4] 隐私与脱敏",
            Self::Sandbox => "[5] 实时脱敏沙盒",
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedactionPane {
    Switches,
    Lists,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedactionListKind {
    CustomRules,
    AllowPatterns,
    IgnoredCommands,
    IgnoredDirs,
}

impl RedactionListKind {
    pub const ALL: [RedactionListKind; 4] = [
        RedactionListKind::CustomRules,
        RedactionListKind::AllowPatterns,
        RedactionListKind::IgnoredCommands,
        RedactionListKind::IgnoredDirs,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::CustomRules => "自定义脱敏规则",
            Self::AllowPatterns => "白名单正则",
            Self::IgnoredCommands => "零采集命令通配",
            Self::IgnoredDirs => "零采集目录列表",
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&x| x == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&x| x == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextTarget {
    Temperature,
    TimeoutSecs,
    TitleTemplate,
    EntropyThreshold,
    SandboxSample,
    ListSingleItem {
        kind: RedactionListKind,
        index: Option<usize>,
    },
}

#[derive(Debug, Clone)]
pub enum ModalState {
    None,
    EditText {
        title: String,
        buf: String,
        cursor: usize,
        secret: bool,
        reveal_secret: bool,
        target: TextTarget,
        error: Option<String>,
    },
    ConnectProvider {
        search: String,
        cursor: usize,
        selected: usize,
    },
    EnterProviderKey {
        provider: ProviderDescriptor,
        buf: String,
        cursor: usize,
        reveal: bool,
        error: Option<String>,
    },
    AddCustomProvider {
        field: usize, // 0 = id, 1 = name, 2 = api, 3 = base_url, 4 = key
        id: String,
        name: String,
        api: ProviderApi,
        base_url: String,
        key: String,
        reveal: bool,
        error: Option<String>,
    },
    SelectModel {
        for_small: bool,
        query: String,
        cursor: usize,
        selected: usize,
        error: Option<String>,
    },
    EditCustomRule {
        index: Option<usize>,
        field: usize, // 0 = name, 1 = pattern, 2 = placeholder
        name: String,
        pattern: String,
        placeholder: String,
        error: Option<String>,
    },
    ConfirmQuit,
}

#[derive(Debug, Clone, Default)]
pub struct DaemonStatusInfo {
    pub online: bool,
    pub pid: Option<u32>,
    pub config_generation: u64,
    pub last_config_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub enum ProbeStatus {
    #[default]
    Idle,
    Testing,
    Success {
        ms: u64,
        spec: String,
    },
    Failed(String),
}

pub const DEFAULT_SANDBOX_SAMPLE: &str =
    "curl -H 'Authorization: Bearer sk-proj-9876543210abcdefghijkl' postgres://admin:MyS3cr3t!@10.24.8.15:5432/prod --token myToken998877";

pub struct TuiState {
    pub config_path: PathBuf,
    pub auth_path: PathBuf,
    pub saved: Config,
    pub draft: Config,
    pub auth: AuthStore,
    pub model_choices: Vec<ModelChoice>,
    pub syncing_models: bool,
    pub tab: ActiveTab,
    pub llm_idx: usize,
    pub capture_idx: usize,
    pub title_idx: usize,
    pub redaction_pane: RedactionPane,
    pub redaction_switch_idx: usize,
    pub redaction_list_kind: RedactionListKind,
    pub redaction_list_idx: usize,
    pub sandbox_input: String,
    pub modal: ModalState,
    pub daemon: DaemonStatusInfo,
    pub probe: ProbeStatus,
    pub status_banner: Option<(String, bool)>, // (msg, is_error)
    pub should_quit: bool,
}

impl TuiState {
    #[cfg(test)]
    pub fn new(config_path: PathBuf, cfg: Config) -> Self {
        let auth_path = config_path.with_file_name("auth.json");
        Self::with_auth(config_path, auth_path, cfg, AuthStore::default())
    }

    pub fn with_auth(
        config_path: PathBuf,
        auth_path: PathBuf,
        cfg: Config,
        auth: AuthStore,
    ) -> Self {
        let static_choices = build_static_model_choices(&cfg, &auth);
        Self {
            config_path,
            auth_path,
            saved: cfg.clone(),
            draft: cfg,
            auth,
            model_choices: static_choices,
            syncing_models: false,
            tab: ActiveTab::Llm,
            llm_idx: 0,
            capture_idx: 0,
            title_idx: 0,
            redaction_pane: RedactionPane::Switches,
            redaction_switch_idx: 0,
            redaction_list_kind: RedactionListKind::CustomRules,
            redaction_list_idx: 0,
            sandbox_input: DEFAULT_SANDBOX_SAMPLE.to_string(),
            modal: ModalState::None,
            daemon: DaemonStatusInfo::default(),
            probe: ProbeStatus::Idle,
            status_banner: None,
            should_quit: false,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.draft != self.saved
    }

    pub fn refresh_static_choices(&mut self) {
        self.model_choices = build_static_model_choices(&self.draft, &self.auth);
    }

    pub fn resolved_targets(&self) -> Option<(ResolvedTarget, ResolvedTarget)> {
        resolve_active_targets(
            &self.draft.llm.model,
            &self.draft.llm.small_model,
            &self.draft.providers,
            &self.auth,
        )
        .ok()
    }

    pub fn all_providers(&self) -> Vec<ProviderDescriptor> {
        resolve_all_providers(&self.draft.providers)
    }

    pub fn filtered_provider_indices(&self, search: &str) -> Vec<usize> {
        let providers = self.all_providers();
        providers
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let hay = format!("{} {} {}", p.id, p.name, p.base_url);
                fuzzy_match_score(&hay, search).map(|_| i)
            })
            .collect()
    }

    pub fn filtered_model_indices(&self, query: &str) -> Vec<usize> {
        filter_model_choices(&self.model_choices, query)
    }

    pub fn list_len(&self, kind: RedactionListKind) -> usize {
        match kind {
            RedactionListKind::CustomRules => self.draft.redaction.custom_rules.len(),
            RedactionListKind::AllowPatterns => self.draft.redaction.allow_patterns.len(),
            RedactionListKind::IgnoredCommands => self.draft.redaction.ignored_commands.len(),
            RedactionListKind::IgnoredDirs => self.draft.redaction.ignored_dirs.len(),
        }
    }

    pub fn clamp_list_idx(&mut self) {
        let len = self.list_len(self.redaction_list_kind);
        if len == 0 {
            self.redaction_list_idx = 0;
        } else if self.redaction_list_idx >= len {
            self.redaction_list_idx = len - 1;
        }
    }

    pub fn open_text_modal(
        &mut self,
        title: &str,
        initial: &str,
        secret: bool,
        target: TextTarget,
    ) {
        let cursor = initial.chars().count();
        self.modal = ModalState::EditText {
            title: title.to_string(),
            buf: initial.to_string(),
            cursor,
            secret,
            reveal_secret: false,
            target,
            error: None,
        };
    }

    pub fn commit_text_modal(&mut self) -> bool {
        let ModalState::EditText {
            ref buf, target, ..
        } = self.modal.clone()
        else {
            return false;
        };

        let val = buf.trim();
        let err: Option<String> = match target {
            TextTarget::Temperature => match val.parse::<f32>() {
                Ok(v) if (0.0..=2.0).contains(&v) => {
                    self.draft.llm.temperature = v;
                    None
                }
                _ => Some("请输入 0.0 ~ 2.0 之间的数值".into()),
            },
            TextTarget::TimeoutSecs => match val.parse::<u64>() {
                Ok(v) if (3..=300).contains(&v) => {
                    self.draft.llm.timeout_secs = v;
                    None
                }
                _ => Some("请输入 3 ~ 300 之间的整数秒".into()),
            },
            TextTarget::TitleTemplate => {
                if val.is_empty() {
                    Some("标题模板不能为空 (例如 {icon} {title})".into())
                } else {
                    self.draft.title.template = buf.clone();
                    None
                }
            }
            TextTarget::EntropyThreshold => match val.parse::<f64>() {
                Ok(v) if (2.0..=6.5).contains(&v) => {
                    self.draft.redaction.entropy_threshold = v;
                    None
                }
                _ => Some("信息熵阈值建议在 2.0 ~ 6.5 之间 (默认 4.2)".into()),
            },
            TextTarget::SandboxSample => {
                self.sandbox_input = buf.clone();
                None
            }
            TextTarget::ListSingleItem { kind, index } => {
                if val.is_empty() {
                    Some("内容不能为空".into())
                } else if let (RedactionListKind::AllowPatterns, Err(re_err)) =
                    (kind, Regex::new(val))
                {
                    Some(format!("无效的正则表达式: {re_err}"))
                } else if kind == RedactionListKind::IgnoredCommands
                    && globset::Glob::new(val).is_err()
                {
                    Some("无效的通配符表达式".into())
                } else {
                    let vec_ref = match kind {
                        RedactionListKind::AllowPatterns => {
                            &mut self.draft.redaction.allow_patterns
                        }
                        RedactionListKind::IgnoredCommands => {
                            &mut self.draft.redaction.ignored_commands
                        }
                        RedactionListKind::IgnoredDirs => &mut self.draft.redaction.ignored_dirs,
                        RedactionListKind::CustomRules => unreachable!(),
                    };
                    if let Some(i) = index {
                        if i < vec_ref.len() {
                            vec_ref[i] = val.to_string();
                        }
                    } else {
                        vec_ref.push(val.to_string());
                        self.redaction_list_idx = vec_ref.len().saturating_sub(1);
                    }
                    None
                }
            }
        };

        if let Some(e) = err {
            if let ModalState::EditText { ref mut error, .. } = self.modal {
                *error = Some(e);
            }
            false
        } else {
            self.modal = ModalState::None;
            true
        }
    }

    pub fn commit_custom_rule_modal(&mut self) -> bool {
        let ModalState::EditCustomRule {
            index,
            ref name,
            ref pattern,
            ref placeholder,
            ..
        } = self.modal.clone()
        else {
            return false;
        };

        let n = name.trim();
        let p = pattern.trim();
        let ph = placeholder.trim();

        let err = if n.is_empty() {
            Some("规则名称 (name) 不能为空".to_string())
        } else if p.is_empty() {
            Some("匹配正则 (pattern) 不能为空".to_string())
        } else if let Err(re_err) = Regex::new(p) {
            Some(format!("正则表达式语法错误: {re_err}"))
        } else {
            None
        };

        if let Some(e) = err {
            if let ModalState::EditCustomRule { ref mut error, .. } = self.modal {
                *error = Some(e);
            }
            return false;
        }

        let rule = CustomRedactionRule {
            name: n.to_string(),
            pattern: p.to_string(),
            placeholder: if ph.is_empty() {
                None
            } else {
                Some(ph.to_string())
            },
        };

        if let Some(i) = index {
            if i < self.draft.redaction.custom_rules.len() {
                self.draft.redaction.custom_rules[i] = rule;
            }
        } else {
            self.draft.redaction.custom_rules.push(rule);
            self.redaction_list_idx = self.draft.redaction.custom_rules.len().saturating_sub(1);
        }
        self.modal = ModalState::None;
        true
    }

    /// Evaluate sandbox sample live against current unsaved `draft.redaction`.
    pub fn render_sandbox_output(&self) -> Result<String, String> {
        let engine = RedactorEngine::new(self.draft.redaction.clone())
            .map_err(|e| format!("脱敏配置校验错误: {e}"))?;
        let mut vault = engine.new_vault();
        Ok(engine.redact(&self.sandbox_input, &mut vault))
    }
}

fn build_static_model_choices(cfg: &Config, auth: &AuthStore) -> Vec<ModelChoice> {
    let providers = resolve_all_providers(&cfg.providers);
    let mut connected = Vec::new();
    let mut unconnected = Vec::new();

    for p in providers {
        let (_, src) = crate::llm::providers::resolve_provider_credential(&p, auth, false);
        let is_conn = if p.is_builtin && p.keyless_local {
            auth.get_api_key(&p.id).is_some() || cfg.providers.contains_key(&p.id)
        } else {
            src.is_ready()
        };
        let bucket = if is_conn {
            &mut connected
        } else {
            &mut unconnected
        };
        for m in &p.static_models {
            bucket.push(ModelChoice {
                full_spec: format!("{}/{}", p.id, m),
                provider_id: p.id.clone(),
                provider_name: p.name.clone(),
                model_id: m.clone(),
                connected: is_conn,
                from_live_api: false,
            });
        }
    }

    connected.extend(unconnected);
    connected
}

pub async fn load_live_model_choices_for_tui(cfg: Config, auth: AuthStore) -> Vec<ModelChoice> {
    collect_model_choices(&cfg.providers, &auth, true, true).await
}

/// Insert a char at a character-index cursor safely for multi-byte UTF-8 strings.
pub fn insert_char_at(s: &mut String, char_idx: &mut usize, ch: char) {
    let byte_idx = char_to_byte_idx(s, *char_idx);
    s.insert(byte_idx, ch);
    *char_idx += 1;
}

pub fn backspace_at(s: &mut String, char_idx: &mut usize) {
    if *char_idx == 0 {
        return;
    }
    let remove_char_pos = *char_idx - 1;
    let byte_idx = char_to_byte_idx(s, remove_char_pos);
    s.remove(byte_idx);
    *char_idx -= 1;
}

pub fn delete_at(s: &mut String, char_idx: usize) {
    let total = s.chars().count();
    if char_idx >= total {
        return;
    }
    let byte_idx = char_to_byte_idx(s, char_idx);
    s.remove(byte_idx);
}

pub fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_model_selection_and_dirty_detection() {
        let mut state = TuiState::new(PathBuf::from("/tmp/config.toml"), Config::default());
        assert!(!state.is_dirty());

        state.draft.llm.model = "deepseek/deepseek-chat".into();
        assert!(state.is_dirty());
        let (sum_t, title_t) = state.resolved_targets().unwrap();
        assert_eq!(sum_t.full_spec(), "deepseek/deepseek-chat");
        assert_eq!(title_t.full_spec(), "deepseek/deepseek-chat");
    }

    #[test]
    fn test_custom_rule_validation_and_sandbox() {
        let mut state = TuiState::new(PathBuf::from("/tmp/config.toml"), Config::default());
        state.modal = ModalState::EditCustomRule {
            index: None,
            field: 1,
            name: "BAD".into(),
            pattern: "[unclosed".into(),
            placeholder: String::new(),
            error: None,
        };
        assert!(!state.commit_custom_rule_modal());

        state.modal = ModalState::EditCustomRule {
            index: None,
            field: 1,
            name: "PROD_PORT".into(),
            pattern: r":5432\b".into(),
            placeholder: "PG_PORT".into(),
            error: None,
        };
        assert!(state.commit_custom_rule_modal());

        let redacted = state.render_sandbox_output().unwrap();
        assert!(!redacted.contains("sk-proj-9876543210abcdefghijkl"));
        assert!(!redacted.contains("MyS3cr3t!"));
        assert!(redacted.contains("<PG_PORT_1>"));
    }
}
