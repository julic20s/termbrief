use crate::auth::{is_sensitive_header_name, AuthStore, REDACTED_VALUE};
use anyhow::{Context, Result};
use futures_util::future::join_all;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::time::Duration;

fn redact_headers_for_display(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| {
            let safe_val = if is_sensitive_header_name(k) {
                REDACTED_VALUE.to_owned()
            } else {
                v.clone()
            };
            (k.clone(), safe_val)
        })
        .collect()
}

/// Wire protocol spoken by a model provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderApi {
    #[default]
    #[serde(alias = "openai", alias = "openai_compatible")]
    OpenaiCompatible,
    #[serde(alias = "anthropic-messages", alias = "anthropic_messages")]
    Anthropic,
}

impl ProviderApi {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenaiCompatible => "openai-compatible",
            Self::Anthropic => "anthropic",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenaiCompatible => "OpenAI 兼容 (/chat/completions)",
            Self::Anthropic => "Anthropic Messages (/v1/messages)",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::OpenaiCompatible => Self::Anthropic,
            Self::Anthropic => Self::OpenaiCompatible,
        }
    }
}

/// User-defined or overridden provider block under `[providers.<id>]` in `config.toml`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CustomProviderConfig {
    pub name: Option<String>,
    pub api: ProviderApi,
    pub base_url: String,
    pub env: Vec<String>,
    pub models: Vec<String>,
    pub extra_headers: BTreeMap<String, String>,
}

impl fmt::Debug for CustomProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CustomProviderConfig")
            .field("name", &self.name)
            .field("api", &self.api)
            .field("base_url", &self.base_url)
            .field("env", &self.env)
            .field("models", &self.models)
            .field(
                "extra_headers",
                &redact_headers_for_display(&self.extra_headers),
            )
            .finish()
    }
}

/// Static metadata for built-in mainstream LLM providers.
#[derive(Debug, Clone, Copy)]
pub struct BuiltinProvider {
    pub id: &'static str,
    pub name: &'static str,
    pub api: ProviderApi,
    pub base_url: &'static str,
    pub env_vars: &'static [&'static str],
    pub default_model: &'static str,
    pub default_small_model: &'static str,
    pub models: &'static [&'static str],
    pub keyless_local: bool,
}

pub const BUILTIN_PROVIDERS: &[BuiltinProvider] = &[
    BuiltinProvider {
        id: "deepseek",
        name: "DeepSeek",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://api.deepseek.com/v1",
        env_vars: &["DEEPSEEK_API_KEY"],
        default_model: "deepseek-chat",
        default_small_model: "deepseek-chat",
        models: &["deepseek-chat", "deepseek-reasoner"],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "openai",
        name: "OpenAI",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://api.openai.com/v1",
        env_vars: &["OPENAI_API_KEY"],
        default_model: "gpt-4o-mini",
        default_small_model: "gpt-4o-mini",
        models: &[
            "gpt-4o-mini",
            "gpt-4.1-mini",
            "gpt-4.1",
            "gpt-4o",
            "o4-mini",
        ],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "anthropic",
        name: "Anthropic",
        api: ProviderApi::Anthropic,
        base_url: "https://api.anthropic.com/v1",
        env_vars: &["ANTHROPIC_API_KEY"],
        default_model: "claude-sonnet-4-5",
        default_small_model: "claude-haiku-4-5",
        models: &[
            "claude-haiku-4-5",
            "claude-sonnet-4-5",
            "claude-opus-4-5",
            "claude-3-5-haiku-latest",
            "claude-3-7-sonnet-latest",
        ],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "dashscope",
        name: "通义千问 (DashScope)",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        env_vars: &["DASHSCOPE_API_KEY"],
        default_model: "qwen-plus",
        default_small_model: "qwen-turbo",
        models: &[
            "qwen-turbo",
            "qwen-plus",
            "qwen-max",
            "qwen3-8b",
            "qwen3-32b",
            "qwq-plus",
        ],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "openrouter",
        name: "OpenRouter",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://openrouter.ai/api/v1",
        env_vars: &["OPENROUTER_API_KEY"],
        default_model: "openai/gpt-4o-mini",
        default_small_model: "openai/gpt-4o-mini",
        models: &[
            "openai/gpt-4o-mini",
            "anthropic/claude-3.5-haiku",
            "anthropic/claude-sonnet-4",
            "google/gemini-2.5-flash",
            "deepseek/deepseek-chat",
        ],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "siliconflow",
        name: "SiliconFlow (硅基流动)",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://api.siliconflow.cn/v1",
        env_vars: &["SILICONFLOW_API_KEY"],
        default_model: "Qwen/Qwen2.5-7B-Instruct",
        default_small_model: "Qwen/Qwen2.5-7B-Instruct",
        models: &[
            "Qwen/Qwen2.5-7B-Instruct",
            "Qwen/Qwen3-8B",
            "deepseek-ai/DeepSeek-V3",
            "deepseek-ai/DeepSeek-R1",
        ],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "gemini",
        name: "Google Gemini",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        env_vars: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        default_model: "gemini-2.5-flash",
        default_small_model: "gemini-2.5-flash-lite",
        models: &[
            "gemini-2.5-flash-lite",
            "gemini-2.5-flash",
            "gemini-2.5-pro",
        ],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "zhipu",
        name: "智谱清言 (GLM)",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        env_vars: &["ZHIPU_API_KEY", "BIGMODEL_API_KEY"],
        default_model: "glm-4-flash",
        default_small_model: "glm-4-flash",
        models: &["glm-4-flash", "glm-4.5-air", "glm-4.5"],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "moonshot",
        name: "Moonshot (Kimi)",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://api.moonshot.cn/v1",
        env_vars: &["MOONSHOT_API_KEY"],
        default_model: "kimi-k2-0711-preview",
        default_small_model: "moonshot-v1-8k",
        models: &["moonshot-v1-8k", "moonshot-v1-32k", "kimi-k2-0711-preview"],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "volcengine",
        name: "火山方舟 (豆包)",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://ark.cn-beijing.volces.com/api/v3",
        env_vars: &["ARK_API_KEY", "VOLCENGINE_API_KEY"],
        default_model: "doubao-seed-1-6-flash-250615",
        default_small_model: "doubao-1-5-lite-32k-250115",
        models: &["doubao-1-5-lite-32k-250115", "doubao-seed-1-6-flash-250615"],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "groq",
        name: "Groq",
        api: ProviderApi::OpenaiCompatible,
        base_url: "https://api.groq.com/openai/v1",
        env_vars: &["GROQ_API_KEY"],
        default_model: "llama-3.3-70b-versatile",
        default_small_model: "llama-3.1-8b-instant",
        models: &["llama-3.1-8b-instant", "llama-3.3-70b-versatile"],
        keyless_local: false,
    },
    BuiltinProvider {
        id: "ollama",
        name: "Ollama (本地离线)",
        api: ProviderApi::OpenaiCompatible,
        base_url: "http://127.0.0.1:11434/v1",
        env_vars: &[],
        default_model: "qwen2.5-coder:3b",
        default_small_model: "qwen2.5-coder:3b",
        models: &[
            "qwen2.5-coder:3b",
            "qwen2.5-coder:7b",
            "qwen3:4b",
            "llama3.2:3b",
        ],
        keyless_local: true,
    },
    BuiltinProvider {
        id: "lmstudio",
        name: "LM Studio (本地离线)",
        api: ProviderApi::OpenaiCompatible,
        base_url: "http://127.0.0.1:1234/v1",
        env_vars: &[],
        default_model: "local-model",
        default_small_model: "local-model",
        models: &[],
        keyless_local: true,
    },
];

pub fn find_builtin_provider(id: &str) -> Option<&'static BuiltinProvider> {
    let lower = id.trim().to_ascii_lowercase();
    BUILTIN_PROVIDERS.iter().find(|p| p.id == lower)
}

/// Parsed `<provider>/<model>` identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpec {
    pub provider_id: String,
    pub model_id: String,
}

impl ModelSpec {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let Some((prov, model)) = trimmed.split_once('/') else {
            anyhow::bail!(
                "模型格式需为 `provider/model` (例如 `deepseek/deepseek-chat` 或 `anthropic/claude-sonnet-4-5`)，当前值: '{}'",
                trimmed
            );
        };
        let provider_id = prov.trim().to_ascii_lowercase();
        let model_id = model.trim().to_owned();
        if provider_id.is_empty() || model_id.is_empty() {
            anyhow::bail!(
                "模型格式需为 `provider/model`，服务商名与模型名均不能为空: '{}'",
                trimmed
            );
        }
        Ok(Self {
            provider_id,
            model_id,
        })
    }
}

/// Merged runtime provider definition (built-in catalog + optional `[providers.<id>]` overrides).
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderDescriptor {
    pub id: String,
    pub name: String,
    pub api: ProviderApi,
    pub base_url: String,
    pub env_vars: Vec<String>,
    pub default_model: Option<String>,
    pub default_small_model: Option<String>,
    pub static_models: Vec<String>,
    pub extra_headers: BTreeMap<String, String>,
    pub is_builtin: bool,
    pub keyless_local: bool,
}

impl fmt::Debug for ProviderDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderDescriptor")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("api", &self.api)
            .field("base_url", &self.base_url)
            .field("env_vars", &self.env_vars)
            .field("default_model", &self.default_model)
            .field("default_small_model", &self.default_small_model)
            .field("static_models", &self.static_models)
            .field(
                "extra_headers",
                &redact_headers_for_display(&self.extra_headers),
            )
            .field("is_builtin", &self.is_builtin)
            .field("keyless_local", &self.keyless_local)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    AuthFile,
    EnvVar(String),
    LocalKeyless,
    Missing { suggested_env: Option<String> },
}

impl CredentialSource {
    pub fn is_ready(&self) -> bool {
        !matches!(self, Self::Missing { .. })
    }

    pub fn badge(&self) -> String {
        match self {
            Self::AuthFile => "✓ 已连接 (auth.json)".to_owned(),
            Self::EnvVar(var) => format!("✓ 环境变量 (${var})"),
            Self::LocalKeyless => "✓ 本地免密端点".to_owned(),
            Self::Missing {
                suggested_env: Some(env),
            } => format!("未配置 (可运行 `tbrief auth` 或设置 ${env})"),
            Self::Missing {
                suggested_env: None,
            } => "未配置 (请运行 `tbrief auth` 绑定密钥)".to_owned(),
        }
    }
}

pub fn is_local_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("://127.0.0.1") || lower.contains("://localhost") || lower.contains("://[::1]")
}

/// Right-pad a string with spaces to reach `target_cols` terminal display width (CJK = 2 cols).
pub fn pad_display_width(s: &str, target_cols: usize) -> String {
    let w = unicode_width::UnicodeWidthStr::width(s);
    if w >= target_cols {
        s.to_owned()
    } else {
        format!("{s}{}", " ".repeat(target_cols - w))
    }
}

/// Build merged provider descriptors in priority order (built-ins first, then custom providers).
pub fn resolve_all_providers(
    custom_map: &BTreeMap<String, CustomProviderConfig>,
) -> Vec<ProviderDescriptor> {
    let mut out = Vec::with_capacity(BUILTIN_PROVIDERS.len() + custom_map.len());
    let mut matched_custom_keys = HashSet::new();

    for b in BUILTIN_PROVIDERS {
        let custom_opt = custom_map.iter().find_map(|(k, v)| {
            if k.trim().eq_ignore_ascii_case(b.id) {
                matched_custom_keys.insert(k.clone());
                Some(v)
            } else {
                None
            }
        });

        if let Some(c) = custom_opt {
            let mut env_vars: Vec<String> = c
                .env
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            for &ev in b.env_vars {
                if !env_vars.iter().any(|existing| existing == ev) {
                    env_vars.push(ev.to_owned());
                }
            }

            let mut static_models: Vec<String> = Vec::new();
            for m in &c.models {
                let mt = m.trim();
                if !mt.is_empty() && !static_models.iter().any(|x| x == mt) {
                    static_models.push(mt.to_owned());
                }
            }
            for &bm in b.models {
                if !static_models.iter().any(|x| x == bm) {
                    static_models.push(bm.to_owned());
                }
            }

            let base_url = if c.base_url.trim().is_empty() {
                b.base_url.to_owned()
            } else {
                c.base_url.trim().to_owned()
            };
            // Preserve built-in Anthropic protocol unless custom config explicitly overrides a non-default api
            let api = if b.api == ProviderApi::Anthropic && c.api == ProviderApi::OpenaiCompatible {
                // Check if user kept default OpenaiCompatible while overriding e.g. Anthropic proxy URL
                ProviderApi::Anthropic
            } else {
                c.api
            };

            out.push(ProviderDescriptor {
                id: b.id.to_owned(),
                name: c
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(b.name)
                    .to_owned(),
                api,
                keyless_local: b.keyless_local || is_local_url(&base_url),
                base_url,
                env_vars,
                default_model: c
                    .models
                    .first()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .or_else(|| Some(b.default_model.to_owned())),
                default_small_model: c
                    .models
                    .first()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .or_else(|| Some(b.default_small_model.to_owned())),
                static_models,
                extra_headers: c.extra_headers.clone(),
                is_builtin: true,
            });
        } else {
            out.push(ProviderDescriptor {
                id: b.id.to_owned(),
                name: b.name.to_owned(),
                api: b.api,
                base_url: b.base_url.to_owned(),
                env_vars: b.env_vars.iter().map(|&s| s.to_owned()).collect(),
                default_model: Some(b.default_model.to_owned()),
                default_small_model: Some(b.default_small_model.to_owned()),
                static_models: b.models.iter().map(|&s| s.to_owned()).collect(),
                extra_headers: BTreeMap::new(),
                is_builtin: true,
                keyless_local: b.keyless_local,
            });
        }
    }

    for (raw_id, c) in custom_map {
        if matched_custom_keys.contains(raw_id) {
            continue;
        }
        let id = raw_id.trim().to_ascii_lowercase();
        if id.is_empty() {
            continue;
        }
        let name = c
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();
        let base_url = c.base_url.trim().to_owned();
        let static_models: Vec<String> = c
            .models
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let first_model = static_models.first().cloned();
        out.push(ProviderDescriptor {
            id,
            name,
            api: c.api,
            keyless_local: is_local_url(&base_url),
            base_url,
            env_vars: c
                .env
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
            default_model: first_model.clone(),
            default_small_model: first_model,
            static_models,
            extra_headers: c.extra_headers.clone(),
            is_builtin: false,
        });
    }

    out
}

pub fn resolve_provider(
    provider_id: &str,
    custom_map: &BTreeMap<String, CustomProviderConfig>,
) -> Option<ProviderDescriptor> {
    let target = provider_id.trim().to_ascii_lowercase();
    resolve_all_providers(custom_map)
        .into_iter()
        .find(|p| p.id == target)
}

/// Resolve credential strictly for a provider (`auth.json` > provider env vars > local keyless).
pub fn resolve_provider_credential(
    desc: &ProviderDescriptor,
    auth: &AuthStore,
    allow_global_env_fallback: bool,
) -> (Option<String>, CredentialSource) {
    if let Some(key) = auth.get_api_key(&desc.id) {
        return (Some(key.to_owned()), CredentialSource::AuthFile);
    }

    for env_name in &desc.env_vars {
        if let Ok(val) = std::env::var(env_name) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return (
                    Some(trimmed.to_owned()),
                    CredentialSource::EnvVar(env_name.clone()),
                );
            }
        }
    }

    if allow_global_env_fallback {
        if let Ok(val) = std::env::var("TERMBRIEF_API_KEY") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return (
                    Some(trimmed.to_owned()),
                    CredentialSource::EnvVar("TERMBRIEF_API_KEY".to_owned()),
                );
            }
        }
    }

    if desc.keyless_local || is_local_url(&desc.base_url) {
        return (None, CredentialSource::LocalKeyless);
    }

    (
        None,
        CredentialSource::Missing {
            suggested_env: desc.env_vars.first().cloned(),
        },
    )
}

/// Fully resolved endpoint + model + credential ready for an HTTP request.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub provider_id: String,
    pub provider_name: String,
    pub api: ProviderApi,
    pub base_url: String,
    pub model_id: String,
    pub api_key: Option<String>,
    pub credential_source: CredentialSource,
    pub extra_headers: BTreeMap<String, String>,
}

impl fmt::Debug for ResolvedTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let masked_key = self.api_key.as_ref().map(|_| REDACTED_VALUE);
        f.debug_struct("ResolvedTarget")
            .field("provider_id", &self.provider_id)
            .field("provider_name", &self.provider_name)
            .field("api", &self.api)
            .field("base_url", &self.base_url)
            .field("model_id", &self.model_id)
            .field("api_key", &masked_key)
            .field("credential_source", &self.credential_source)
            .field(
                "extra_headers",
                &redact_headers_for_display(&self.extra_headers),
            )
            .finish()
    }
}

impl ResolvedTarget {
    pub fn full_spec(&self) -> String {
        format!("{}/{}", self.provider_id, self.model_id)
    }

    pub fn is_ready(&self) -> bool {
        self.credential_source.is_ready()
    }
}

pub fn resolve_model_spec(
    spec_str: &str,
    custom_map: &BTreeMap<String, CustomProviderConfig>,
    auth: &AuthStore,
) -> Result<ResolvedTarget> {
    let spec = ModelSpec::parse(spec_str)?;
    let Some(desc) = resolve_provider(&spec.provider_id, custom_map) else {
        anyhow::bail!(
            "未知的服务商 '{}'：请使用内置服务商或在 config.toml 的 `[providers.{}]` 中声明",
            spec.provider_id,
            spec.provider_id
        );
    };
    let (api_key, credential_source) = resolve_provider_credential(&desc, auth, true);
    Ok(ResolvedTarget {
        provider_id: desc.id,
        provider_name: desc.name,
        api: desc.api,
        base_url: desc.base_url,
        model_id: spec.model_id,
        api_key,
        credential_source,
        extra_headers: desc.extra_headers,
    })
}

/// Resolve `(summary_target, title_target)` from `LlmConfig` + custom providers + `AuthStore`.
/// When `model` is empty (`""`), automatically selects the first authenticated provider!
pub fn resolve_active_targets(
    configured_model: &str,
    configured_small_model: &str,
    custom_map: &BTreeMap<String, CustomProviderConfig>,
    auth: &AuthStore,
) -> Result<(ResolvedTarget, ResolvedTarget)> {
    let primary_trimmed = configured_model.trim();
    let small_trimmed = configured_small_model.trim();

    if !primary_trimmed.is_empty() {
        let summary = resolve_model_spec(primary_trimmed, custom_map, auth)?;
        let title = if small_trimmed.is_empty() {
            summary.clone()
        } else {
            resolve_model_spec(small_trimmed, custom_map, auth)?
        };
        return Ok((summary, title));
    }

    // Auto-select mode (`llm.model == ""`)
    let all = resolve_all_providers(custom_map);

    // Priority 1: Explicit entry in `auth.json`
    let auto_provider = all
        .iter()
        .find(|p| {
            auth.has_api_key(&p.id) && p.default_model.as_deref().is_some_and(|m| !m.is_empty())
        })
        // Priority 2: Standard provider environment variable set
        .or_else(|| {
            all.iter().find(|p| {
                let (_, src) = resolve_provider_credential(p, auth, false);
                matches!(src, CredentialSource::EnvVar(_))
                    && p.default_model.as_deref().is_some_and(|m| !m.is_empty())
            })
        })
        // Priority 3: Custom keyless local provider explicitly added in `config.providers`
        .or_else(|| {
            all.iter().find(|p| {
                !p.is_builtin
                    && p.keyless_local
                    && p.default_model.as_deref().is_some_and(|m| !m.is_empty())
            })
        });

    let summary = if let Some(p) = auto_provider {
        let def_model = p.default_model.as_deref().unwrap_or("gpt-4o-mini");
        resolve_model_spec(&format!("{}/{def_model}", p.id), custom_map, auth)?
    } else {
        // Unconfigured fresh state: placeholder pointing to openai/gpt-4o-mini (Missing credential)
        resolve_model_spec("openai/gpt-4o-mini", custom_map, auth)?
    };

    let title = if !small_trimmed.is_empty() {
        resolve_model_spec(small_trimmed, custom_map, auth)?
    } else if let Some(p) = auto_provider {
        let def_small = p
            .default_small_model
            .as_deref()
            .or(p.default_model.as_deref())
            .unwrap_or(&summary.model_id);
        resolve_model_spec(&format!("{}/{def_small}", p.id), custom_map, auth)?
    } else {
        summary.clone()
    };

    Ok((summary, title))
}

/// Normalize Anthropic or OpenAI-compatible base URL for `/models` discovery.
pub fn models_endpoint(api: ProviderApi, base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    match api {
        ProviderApi::OpenaiCompatible => format!("{trimmed}/models"),
        ProviderApi::Anthropic => {
            if trimmed.ends_with("/v1") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            }
        }
    }
}

fn is_probably_non_chat_model(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    let skip_prefixes = [
        "text-embedding-",
        "embedding-",
        "whisper-",
        "tts-",
        "dall-e-",
        "omni-moderation-",
        "text-moderation-",
        "babbage-",
        "davinci-",
        "canary-",
    ];
    skip_prefixes.iter().any(|p| lower.starts_with(p)) || lower.contains("embed")
}

/// Parse model IDs from a `GET /models` JSON payload (supports OpenAI, Anthropic, Gemini, Ollama).
pub fn parse_models_response(provider_id: &str, raw_json: &str) -> Result<Vec<String>> {
    let v: Value = serde_json::from_str(raw_json).context("Invalid JSON from /models endpoint")?;
    let arr_opt = v
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| v.get("models").and_then(Value::as_array))
        .or_else(|| v.as_array());

    let Some(arr) = arr_opt else {
        return Ok(Vec::new());
    };

    let is_gemini = provider_id.eq_ignore_ascii_case("gemini");
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    for item in arr {
        let raw_id = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.get("name").and_then(Value::as_str));
        let Some(id_str) = raw_id else {
            continue;
        };
        let cleaned = if is_gemini {
            id_str
                .trim()
                .strip_prefix("models/")
                .unwrap_or(id_str.trim())
        } else {
            id_str.trim()
        };
        if cleaned.is_empty() || is_probably_non_chat_model(cleaned) {
            continue;
        }
        if seen.insert(cleaned.to_owned()) {
            models.push(cleaned.to_owned());
        }
    }

    Ok(models)
}

/// Query live `GET /models` from a provider endpoint.
pub async fn fetch_provider_models(
    desc: &ProviderDescriptor,
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<Vec<String>> {
    let mut headers = HeaderMap::new();
    for (k, v) in &desc.extra_headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            headers.insert(hn, hv);
        }
    }

    match desc.api {
        ProviderApi::OpenaiCompatible => {
            if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
                if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", key.trim())) {
                    headers.insert(AUTHORIZATION, hv);
                }
            }
        }
        ProviderApi::Anthropic => {
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
                if let Ok(hv) = HeaderValue::from_str(key.trim()) {
                    headers.insert("x-api-key", hv);
                }
            }
        }
    }

    let client = reqwest::Client::builder()
        .default_headers(headers)
        .timeout(timeout)
        .build()
        .context("Failed to build HTTP client for model discovery")?;

    let url = models_endpoint(desc.api, &desc.base_url);
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url} failed"))?;

    if !resp.status().is_success() {
        anyhow::bail!("GET {url} returned HTTP {}", resp.status());
    }

    let body = resp.text().await.unwrap_or_default();
    parse_models_response(&desc.id, &body)
}

/// Selectable model entry for `tbrief model` and TUI searchable model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub full_spec: String,
    pub provider_id: String,
    pub provider_name: String,
    pub model_id: String,
    pub connected: bool,
    pub from_live_api: bool,
}

/// Discover and merge curated + live `/models` across providers, placing connected providers first.
pub async fn collect_model_choices(
    custom_map: &BTreeMap<String, CustomProviderConfig>,
    auth: &AuthStore,
    include_unconnected: bool,
    fetch_live: bool,
) -> Vec<ModelChoice> {
    let providers = resolve_all_providers(custom_map);

    let live_lists: Vec<Option<Vec<String>>> = if fetch_live {
        let tasks = providers.iter().map(|p| {
            let p_clone = p.clone();
            let (key_opt, src) = resolve_provider_credential(p, auth, false);
            async move {
                if !src.is_ready() {
                    return None;
                }
                let timeout = if p_clone.keyless_local {
                    Duration::from_millis(450)
                } else {
                    Duration::from_millis(2600)
                };
                fetch_provider_models(&p_clone, key_opt.as_deref(), timeout)
                    .await
                    .ok()
            }
        });
        join_all(tasks).await
    } else {
        vec![None; providers.len()]
    };

    let mut connected_choices = Vec::new();
    let mut unconnected_choices = Vec::new();

    for (prov, live_opt) in providers.into_iter().zip(live_lists) {
        let (_, src) = resolve_provider_credential(&prov, auth, false);
        // Built-in keyless local providers (`ollama`, `lmstudio`) count as "connected" when:
        // - live `/models` succeeded (daemon is actually running locally), OR
        // - user explicitly configured them in `auth.json` / `config.providers`!
        let has_explicit_cfg = auth.has_api_key(&prov.id) || custom_map.contains_key(&prov.id);
        let is_connected = if prov.is_builtin && prov.keyless_local && !has_explicit_cfg {
            live_opt.as_ref().is_some_and(|m| !m.is_empty())
        } else {
            src.is_ready()
        };

        if !is_connected && !include_unconnected {
            continue;
        }

        let mut merged: Vec<(String, bool)> = Vec::new();
        let mut seen = HashSet::new();

        // For local keyless servers (like Ollama/LM Studio) or custom gateways, put live models FIRST!
        // For cloud providers, put curated flagship models FIRST, followed by live `/models` additions!
        if prov.keyless_local || !prov.is_builtin {
            if let Some(live_models) = live_opt {
                for m in live_models {
                    if seen.insert(m.clone()) {
                        merged.push((m, true));
                    }
                }
            }
            for m in &prov.static_models {
                if seen.insert(m.clone()) {
                    merged.push((m.clone(), false));
                }
            }
        } else {
            for m in &prov.static_models {
                if seen.insert(m.clone()) {
                    merged.push((m.clone(), false));
                }
            }
            if let Some(live_models) = live_opt {
                for m in live_models {
                    if seen.insert(m.clone()) {
                        merged.push((m, true));
                    }
                }
            }
        }

        let bucket = if is_connected {
            &mut connected_choices
        } else {
            &mut unconnected_choices
        };

        for (model_id, from_live_api) in merged {
            bucket.push(ModelChoice {
                full_spec: format!("{}/{}", prov.id, model_id),
                provider_id: prov.id.clone(),
                provider_name: prov.name.clone(),
                model_id,
                connected: is_connected,
                from_live_api,
            });
        }
    }

    connected_choices.extend(unconnected_choices);
    connected_choices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_model_spec_parsing_with_nested_slashes() {
        let s1 = ModelSpec::parse("deepseek/deepseek-chat").unwrap();
        assert_eq!(s1.provider_id, "deepseek");
        assert_eq!(s1.model_id, "deepseek-chat");

        let s2 = ModelSpec::parse("OpenRouter/anthropic/claude-sonnet-4").unwrap();
        assert_eq!(s2.provider_id, "openrouter");
        assert_eq!(s2.model_id, "anthropic/claude-sonnet-4");

        assert!(ModelSpec::parse("gpt-4o-mini").is_err());
        assert!(ModelSpec::parse("openai/").is_err());
        assert!(ModelSpec::parse("/gpt-4o").is_err());
    }

    #[test]
    fn test_auto_target_selection_from_auth_store() {
        let mut auth = AuthStore::default();
        auth.set_api_key("anthropic", "sk-ant-test123456");

        let custom = BTreeMap::new();
        let (summary, title) = resolve_active_targets("", "", &custom, &auth).unwrap();
        assert_eq!(summary.provider_id, "anthropic");
        assert_eq!(summary.api, ProviderApi::Anthropic);
        assert_eq!(summary.model_id, "claude-sonnet-4-5");
        assert_eq!(title.model_id, "claude-haiku-4-5");
        assert!(summary.is_ready());
    }

    #[test]
    fn test_explicit_model_and_custom_provider_resolution() {
        let mut custom = BTreeMap::new();
        custom.insert(
            "corp-gw".to_owned(),
            CustomProviderConfig {
                name: Some("内网网关".to_owned()),
                api: ProviderApi::OpenaiCompatible,
                base_url: "https://llm.corp.internal/v1".to_owned(),
                env: Vec::new(),
                models: vec!["qwen3-32b".to_owned()],
                extra_headers: BTreeMap::new(),
            },
        );
        let mut auth = AuthStore::default();
        auth.set_api_key("corp-gw", "sk-corp-secret");

        let (summary, title) =
            resolve_active_targets("corp-gw/qwen3-32b", "", &custom, &auth).unwrap();
        assert_eq!(summary.full_spec(), "corp-gw/qwen3-32b");
        assert_eq!(title.full_spec(), "corp-gw/qwen3-32b");
        assert_eq!(summary.api_key.as_deref(), Some("sk-corp-secret"));
    }

    #[test]
    fn test_parse_models_response_strips_gemini_prefix_and_embeddings() {
        let raw = r#"{
            "data": [
                {"id": "models/gemini-2.5-flash"},
                {"id": "models/text-embedding-004"},
                {"id": "models/gemini-2.5-pro"}
            ]
        }"#;
        let parsed = parse_models_response("gemini", raw).unwrap();
        assert_eq!(parsed, vec!["gemini-2.5-flash", "gemini-2.5-pro"]);
    }

    #[test]
    fn test_resolved_target_debug_redacts_key_and_sensitive_headers() {
        let mut custom = BTreeMap::new();
        let mut hdrs = BTreeMap::new();
        hdrs.insert(
            "Authorization".to_owned(),
            "Bearer secret-gateway-token".to_owned(),
        );
        hdrs.insert("X-Title".to_owned(), "termbrief".to_owned());
        custom.insert(
            "gw".to_owned(),
            CustomProviderConfig {
                name: Some("GW".to_owned()),
                api: ProviderApi::OpenaiCompatible,
                base_url: "https://gw.example.com/v1".to_owned(),
                env: Vec::new(),
                models: vec!["m1".to_owned()],
                extra_headers: hdrs,
            },
        );
        let mut auth = AuthStore::default();
        auth.set_api_key("gw", "sk-raw-secret-key-999");

        let (summary, _) = resolve_active_targets("gw/m1", "", &custom, &auth).unwrap();
        let dbg_str = format!("{summary:?}");
        assert!(dbg_str.contains(REDACTED_VALUE));
        assert!(dbg_str.contains("termbrief"));
        assert!(!dbg_str.contains("sk-raw-secret-key-999"));
        assert!(!dbg_str.contains("secret-gateway-token"));
    }
}
