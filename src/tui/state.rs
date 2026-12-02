use crate::config::{Config, CustomRedactionRule};
use crate::redactor::RedactorEngine;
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
pub enum LlmPreset {
    OpenAi,
    DeepSeek,
    DashScope,
    SiliconFlow,
    OpenRouter,
    Ollama,
    Custom,
}

impl LlmPreset {
    pub const CYCLE: [LlmPreset; 6] = [
        LlmPreset::OpenAi,
        LlmPreset::DeepSeek,
        LlmPreset::DashScope,
        LlmPreset::SiliconFlow,
        LlmPreset::OpenRouter,
        LlmPreset::Ollama,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI 官方",
            Self::DeepSeek => "DeepSeek",
            Self::DashScope => "通义千问 (DashScope)",
            Self::SiliconFlow => "SiliconFlow (硅基流动)",
            Self::OpenRouter => "OpenRouter",
            Self::Ollama => "本地 Ollama (离线零出网)",
            Self::Custom => "自定义 (Custom)",
        }
    }

    pub fn detect(base_url: &str) -> Self {
        let u = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
        if u == "https://api.openai.com/v1" {
            Self::OpenAi
        } else if u.contains("api.deepseek.com") {
            Self::DeepSeek
        } else if u.contains("dashscope.aliyuncs.com") {
            Self::DashScope
        } else if u.contains("siliconflow.cn") {
            Self::SiliconFlow
        } else if u.contains("openrouter.ai") {
            Self::OpenRouter
        } else if u.contains("11434") {
            Self::Ollama
        } else {
            Self::Custom
        }
    }

    pub fn apply(self, cfg: &mut Config) {
        match self {
            Self::OpenAi => {
                cfg.llm.base_url = "https://api.openai.com/v1".into();
                cfg.llm.api_key_env = "OPENAI_API_KEY".into();
                cfg.llm.title_model = "gpt-4o-mini".into();
            }
            Self::DeepSeek => {
                cfg.llm.base_url = "https://api.deepseek.com/v1".into();
                cfg.llm.api_key_env = "DEEPSEEK_API_KEY".into();
                cfg.llm.title_model = "deepseek-flash".into();
            }
            Self::DashScope => {
                cfg.llm.base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1".into();
                cfg.llm.api_key_env = "DASHSCOPE_API_KEY".into();
                cfg.llm.title_model = "qwen-turbo".into();
            }
            Self::SiliconFlow => {
                cfg.llm.base_url = "https://api.siliconflow.cn/v1".into();
                cfg.llm.api_key_env = "SILICONFLOW_API_KEY".into();
                cfg.llm.title_model = "Qwen/Qwen2.5-7B-Instruct".into();
            }
            Self::OpenRouter => {
                cfg.llm.base_url = "https://openrouter.ai/api/v1".into();
                cfg.llm.api_key_env = "OPENROUTER_API_KEY".into();
                cfg.llm.title_model = "openai/gpt-4o-mini".into();
            }
            Self::Ollama => {
                cfg.llm.base_url = "http://127.0.0.1:11434/v1".into();
                cfg.llm.api_key_env = String::new();
                cfg.llm.title_model = "qwen2.5-coder:3b".into();
            }
            Self::Custom => {}
        }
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
    BaseUrl,
    ApiKeyEnv,
    ApiKeyDirect,
    TitleModel,
    SummaryModel,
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
    Success(u64),
    Failed(String),
}

pub const DEFAULT_SANDBOX_SAMPLE: &str =
    "curl -H 'Authorization: Bearer sk-proj-9876543210abcdefghijkl' postgres://admin:MyS3cr3t!@10.24.8.15:5432/prod --token myToken998877";

pub struct TuiState {
    pub config_path: PathBuf,
    pub saved: Config,
    pub draft: Config,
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
    pub fn new(config_path: PathBuf, cfg: Config) -> Self {
        Self {
            config_path,
            saved: cfg.clone(),
            draft: cfg,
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

    pub fn current_preset(&self) -> LlmPreset {
        LlmPreset::detect(&self.draft.llm.base_url)
    }

    pub fn cycle_preset(&mut self, forward: bool) {
        let cur = self.current_preset();
        let pos = LlmPreset::CYCLE.iter().position(|&p| p == cur);
        let next = match (pos, forward) {
            (Some(i), true) => LlmPreset::CYCLE[(i + 1) % LlmPreset::CYCLE.len()],
            (Some(i), false) => {
                LlmPreset::CYCLE[(i + LlmPreset::CYCLE.len() - 1) % LlmPreset::CYCLE.len()]
            }
            (None, _) => LlmPreset::OpenAi,
        };
        next.apply(&mut self.draft);
        self.probe = ProbeStatus::Idle;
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
            TextTarget::BaseUrl => {
                if !val.starts_with("http://") && !val.starts_with("https://") {
                    Some("接口地址必须以 http:// 或 https:// 开头".into())
                } else {
                    self.draft.llm.base_url = val.to_string();
                    self.probe = ProbeStatus::Idle;
                    None
                }
            }
            TextTarget::ApiKeyEnv => {
                self.draft.llm.api_key_env = val.to_string();
                self.probe = ProbeStatus::Idle;
                None
            }
            TextTarget::ApiKeyDirect => {
                self.draft.llm.api_key = val.to_string();
                self.probe = ProbeStatus::Idle;
                None
            }
            TextTarget::TitleModel => {
                if val.is_empty() {
                    Some("标题模型名称不能为空".into())
                } else {
                    self.draft.llm.title_model = val.to_string();
                    self.probe = ProbeStatus::Idle;
                    None
                }
            }
            TextTarget::SummaryModel => {
                self.draft.llm.summary_model = val.to_string();
                None
            }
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
                } else if kind == RedactionListKind::AllowPatterns && Regex::new(val).is_err() {
                    Some(format!(
                        "无效的正则表达式: {}",
                        Regex::new(val).unwrap_err()
                    ))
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
            Some(format!("正则表达式语法错误: {}", re_err))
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
            .map_err(|e| format!("脱敏配置校验错误: {}", e))?;
        let mut vault = engine.new_vault();
        Ok(engine.redact(&self.sandbox_input, &mut vault))
    }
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
    fn test_preset_and_dirty_detection() {
        let mut state = TuiState::new(PathBuf::from("/tmp/config.toml"), Config::default());
        assert!(!state.is_dirty());
        assert_eq!(state.current_preset(), LlmPreset::OpenAi);

        state.cycle_preset(true);
        assert_eq!(state.current_preset(), LlmPreset::DeepSeek);
        assert!(state.is_dirty());
        assert_eq!(state.draft.llm.api_key_env, "DEEPSEEK_API_KEY");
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
