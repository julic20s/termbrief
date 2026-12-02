pub mod providers;

use crate::auth::AuthStore;
use crate::config::{Config, LlmConfig};
use crate::llm::providers::{
    resolve_active_targets, CustomProviderConfig, ProviderApi, ResolvedTarget,
};
use crate::memory::{CommandEvent, SessionRecord, SessionSnapshot, SessionStatus, WorkingMemory};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use tracing::debug;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct L1TransitionResponse {
    pub window_title: String,
    pub current_goal: String,
    pub workspace: String,
    pub status: SessionStatus,
    pub key_context: Vec<String>,
    pub open_errors: Vec<String>,
    pub topic_shifted: bool,
    pub archived_episode: Option<String>,
}

impl Default for L1TransitionResponse {
    fn default() -> Self {
        Self {
            window_title: String::new(),
            current_goal: String::new(),
            workspace: String::new(),
            status: SessionStatus::Active,
            key_context: Vec::new(),
            open_errors: Vec::new(),
            topic_shifted: false,
            archived_episode: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    pub role: &'static str,
    pub content: String,
}

pub struct LlmClient {
    cfg: LlmConfig,
    summary_target: ResolvedTarget,
    title_target: ResolvedTarget,
    http: reqwest::Client,
    thinking_param_unsupported: AtomicBool,
}

impl LlmClient {
    pub fn new(
        cfg: LlmConfig,
        custom_providers: &BTreeMap<String, CustomProviderConfig>,
        auth: &AuthStore,
    ) -> Result<Self> {
        let (summary_target, title_target) =
            resolve_active_targets(&cfg.model, &cfg.small_model, custom_providers, auth)?;

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs.max(5)))
            .build()
            .context("Failed to initialize HTTP client")?;

        Ok(Self {
            cfg,
            summary_target,
            title_target,
            http,
            thinking_param_unsupported: AtomicBool::new(false),
        })
    }

    pub fn from_config(cfg: &Config, auth: &AuthStore) -> Result<Self> {
        Self::new(cfg.llm.clone(), &cfg.providers, auth)
    }

    pub fn summary_target(&self) -> &ResolvedTarget {
        &self.summary_target
    }

    pub fn title_target(&self) -> &ResolvedTarget {
        &self.title_target
    }

    pub fn is_configured(&self) -> bool {
        self.summary_target.is_ready() || self.title_target.is_ready()
    }

    pub fn is_title_configured(&self) -> bool {
        self.title_target.is_ready()
    }

    pub fn is_summary_configured(&self) -> bool {
        self.summary_target.is_ready()
    }

    /// Send a lightweight probe request to verify endpoint, auth, and model availability.
    /// Returns `(round_trip_ms, verified_model_description)`.
    pub async fn probe_connection(&self) -> Result<(u64, String)> {
        let start = std::time::Instant::now();
        let msgs = vec![ChatMessage {
            role: "user",
            content: "ping".to_string(),
        }];
        let _ = self
            .chat_complete(&self.summary_target, &msgs, 8, true)
            .await?;

        if self.title_target.full_spec() != self.summary_target.full_spec() {
            let _ = self
                .chat_complete(&self.title_target, &msgs, 8, true)
                .await?;
            let ms = start.elapsed().as_millis() as u64;
            Ok((
                ms,
                format!(
                    "{} + {}",
                    self.summary_target.full_spec(),
                    self.title_target.full_spec()
                ),
            ))
        } else {
            let ms = start.elapsed().as_millis() as u64;
            Ok((ms, self.summary_target.full_spec()))
        }
    }

    /// Perform O(1) incremental memory transition: `Prev L1 + Unsummarized L0 -> New L1 + Title + Optional L2 Archive`.
    pub async fn update_incremental_memory(
        &self,
        prev_l1: &WorkingMemory,
        l0_events: &[CommandEvent],
    ) -> Result<(L1TransitionResponse, String)> {
        let lang = if self.cfg.language.trim().is_empty() {
            "zh-CN"
        } else {
            self.cfg.language.trim()
        };

        let system_prompt = format!(
            "你是终端会话增量记忆状态机。请根据【旧L1工作记忆】与【最新L0命令增量】，更新当前窗口的工作记忆并生成简短精准的窗口标题。\n\
             输出语言：{lang}。\n\
             严格只输出一个合法 JSON 对象，不要包含 Markdown 代码块或任何额外解释，字段定义如下：\n\
             {{\n\
               \"window_title\": \"简短窗口标题(不含emoji，不超过12个汉字或22个英文字符，体现正在做的核心任务而非单纯罗列ls/cd)\",\n\
               \"current_goal\": \"一句话描述当前窗口正在进行的具体任务\",\n\
               \"workspace\": \"当前主要工作目录或项目名\",\n\
               \"status\": \"active | running | debugging | succeeded | idle 之一\",\n\
               \"key_context\": [\"最多6个关键文件名、命令、服务名或技术实体\"],\n\
               \"open_errors\": [\"当前尚未解决的关键报错摘要，若已解决则置空数组\"],\n\
               \"topic_shifted\": false,\n\
               \"archived_episode\": null\n\
             }}\n\
             规则：\n\
             1. 标题防抖惯性：若新命令只是辅助操作且核心目标未变，保持旧 window_title 或仅微调状态。\n\
             2. 主题迁移归档：只有当用户明显切换到完全不同的项目或全新阶段且旧L1已有明确目标时，才将 topic_shifted 设为 true，并在 archived_episode 中用一句话总结刚刚完成的旧阶段成果。"
        );

        let user_payload = build_incremental_user_payload(prev_l1, l0_events);

        let messages = vec![
            ChatMessage {
                role: "system",
                content: system_prompt,
            },
            ChatMessage {
                role: "user",
                content: user_payload.clone(),
            },
        ];

        let max_tokens = if self.cfg.disable_title_thinking {
            450
        } else {
            2048
        };
        let raw_reply = self
            .chat_complete(&self.title_target, &messages, max_tokens, true)
            .await?;
        let parsed = parse_l1_json(&raw_reply)
            .with_context(|| format!("Failed to parse L1 JSON from model output: {raw_reply}"))?;

        Ok((parsed, user_payload))
    }

    /// Synthesize a single window title from multiple sibling panes (e.g. tmux split panes).
    pub async fn merge_pane_titles(&self, panes: &[WorkingMemory]) -> Result<String> {
        let items: Vec<String> = panes
            .iter()
            .filter(|p| !p.window_title.is_empty() || !p.current_goal.is_empty())
            .map(|p| {
                format!(
                    "- [{}] {} ({})",
                    p.status.as_str(),
                    p.window_title,
                    p.current_goal
                )
            })
            .collect();
        if items.is_empty() {
            return Ok(String::new());
        }

        let messages = vec![
            ChatMessage {
                role: "system",
                content: format!(
                    "请将同一终端窗口下多个分屏(Pane)的当前状态概括为一个不超过12个字的窗口总标题(不含emoji)，语言：{}。只输出标题纯文本。",
                    self.cfg.language
                ),
            },
            ChatMessage {
                role: "user",
                content: items.join("\n"),
            },
        ];

        let reply = self
            .chat_complete(&self.title_target, &messages, 60, true)
            .await?;
        Ok(strip_think_blocks(&reply)
            .trim()
            .trim_matches('"')
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string())
    }

    /// Stream comprehensive window summary (`L2 + L1 + L0 + live_screen`) for `tbrief sum`.
    pub async fn stream_window_summary<F>(
        &self,
        snapshot: &SessionSnapshot,
        live_screen: Option<&str>,
        question: Option<&str>,
        mut on_chunk: F,
    ) -> Result<(String, String)>
    where
        F: FnMut(&str),
    {
        let lang = if self.cfg.language.trim().is_empty() {
            "zh-CN"
        } else {
            self.cfg.language.trim()
        };

        let system_prompt = if question.is_some() {
            format!(
                "你是命令行终端智能助手。下面提供了当前终端窗口的已脱敏三层增量记忆（L2阶段时间线、L1当前工作记忆、L0近期命令及当前屏幕快照）。\
                 请用 {lang} 简洁、准确地回答用户关于当前窗口的问题，使用清晰的终端友好 Markdown 格式。"
            )
        } else {
            format!(
                "你是命令行终端智能复盘助手。下面提供了当前终端窗口的已脱敏三层增量记忆（L2阶段时间线、L1当前工作记忆、L0近期命令与输出、实时屏幕快照）。\n\
                 请用 {lang} 输出结构紧凑、重点突出的 Markdown 总结，包含以下四个小节：\n\
                 1. **当前焦点与状态**：一句话概括正在做什么及当前进展\n\
                 2. **操作脉络 (Timeline)**：按时间顺序提炼已完成的关键阶段与核心命令\n\
                 3. **关键发现 / 阻塞问题**：重要输出结论或未解决报错（若无报错可简写）\n\
                 4. **建议下一步**：1~3 条具体可执行的后续命令或排查建议"
            )
        };

        let user_payload = build_full_summary_payload(snapshot, live_screen, question);

        let messages = vec![
            ChatMessage {
                role: "system",
                content: system_prompt,
            },
            ChatMessage {
                role: "user",
                content: user_payload.clone(),
            },
        ];

        let full_text = self
            .chat_stream(&self.summary_target, &messages, 1200, &mut on_chunk)
            .await?;
        Ok((full_text, user_payload))
    }

    /// Summarize all active terminal windows across the machine (`tbrief sum --all`).
    pub async fn summarize_all_sessions<F>(
        &self,
        sessions: &[SessionRecord],
        mut on_chunk: F,
    ) -> Result<String>
    where
        F: FnMut(&str),
    {
        let mut lines = Vec::new();
        for (idx, s) in sessions.iter().enumerate() {
            lines.push(format!(
                "{}. Session `{}` (term={}, tty={}, cwd={}): title=\"{}\", status={}, goal=\"{}\", errors={:?}",
                idx + 1,
                s.session_id,
                s.term_program.as_deref().unwrap_or("generic"),
                s.tty.as_deref().unwrap_or("-"),
                s.cwd,
                s.l1.window_title,
                s.l1.status.as_str(),
                s.l1.current_goal,
                s.l1.open_errors
            ));
        }
        let user_payload = lines.join("\n");
        let messages = vec![
            ChatMessage {
                role: "system",
                content: format!(
                    "你是多终端全局工作台助手。请用 {} 汇总当前所有活跃终端窗口各自正在进行的任务，按优先级标出处于报错阻塞或运行中的窗口。",
                    self.cfg.language
                ),
            },
            ChatMessage {
                role: "user",
                content: user_payload,
            },
        ];
        self.chat_stream(&self.summary_target, &messages, 1000, &mut on_chunk)
            .await
    }

    /// Determine provider-specific non-thinking parameter for lightweight title / L1 JSON requests.
    fn non_thinking_param(&self, target: &ResolvedTarget) -> Option<(&'static str, Value)> {
        if !self.cfg.disable_title_thinking
            || target.api != ProviderApi::OpenaiCompatible
            || self.thinking_param_unsupported.load(Ordering::Relaxed)
        {
            return None;
        }

        let url = target.base_url.to_ascii_lowercase();
        let pid = target.provider_id.to_ascii_lowercase();
        let m = target.model_id.trim().to_ascii_lowercase();

        // Dedicated reasoning-only models cannot disable thinking
        if m.contains("deepseek-reasoner")
            || m == "r1"
            || m.contains("-r1")
            || m.contains("/r1")
            || m.starts_with("qwq")
            || m.starts_with("o1")
            || m.starts_with("o3")
            || m.starts_with("o4")
        {
            return None;
        }

        if pid == "deepseek" || url.contains("deepseek.com") || m.starts_with("deepseek-") {
            return Some(("thinking", json!({ "type": "disabled" })));
        }

        if pid == "dashscope"
            || pid == "siliconflow"
            || url.contains("dashscope.aliyuncs.com")
            || url.contains("siliconflow.cn")
            || m.starts_with("qwen3")
            || m.contains("/qwen3")
        {
            return Some(("enable_thinking", json!(false)));
        }

        if pid == "zhipu"
            || url.contains("bigmodel.cn")
            || m.starts_with("glm-4.5")
            || m.starts_with("glm-5")
        {
            return Some(("thinking", json!({ "type": "disabled" })));
        }

        if pid == "openrouter" || url.contains("openrouter.ai") {
            return Some(("reasoning", json!({ "enabled": false })));
        }

        None
    }

    fn build_headers(&self, target: &ResolvedTarget) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (k, v) in &target.extra_headers {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(hn, hv);
            }
        }
        match target.api {
            ProviderApi::OpenaiCompatible => {
                if let Some(ref key) = target.api_key {
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", key.trim())) {
                        headers.insert(AUTHORIZATION, hv);
                    }
                }
            }
            ProviderApi::Anthropic => {
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
                if let Some(ref key) = target.api_key {
                    if let Ok(hv) = HeaderValue::from_str(key.trim()) {
                        headers.insert("x-api-key", hv);
                    }
                }
            }
        }
        headers
    }

    fn target_endpoint(target: &ResolvedTarget) -> String {
        let base = target.base_url.trim().trim_end_matches('/');
        match target.api {
            ProviderApi::OpenaiCompatible => format!("{base}/chat/completions"),
            ProviderApi::Anthropic => anthropic_messages_endpoint(base),
        }
    }

    async fn send_json_body(
        &self,
        target: &ResolvedTarget,
        body: &Value,
    ) -> Result<(reqwest::StatusCode, String)> {
        let url = Self::target_endpoint(target);
        let headers = self.build_headers(target);
        let resp = self
            .http
            .post(&url)
            .headers(headers)
            .json(body)
            .send()
            .await
            .with_context(|| format!("LLM HTTP request to {url} failed"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Ok((status, text))
    }

    async fn chat_complete(
        &self,
        target: &ResolvedTarget,
        messages: &[ChatMessage],
        max_tokens: u32,
        is_title_task: bool,
    ) -> Result<String> {
        if !target.is_ready() {
            anyhow::bail!(
                "服务商 '{}' 尚未配置凭证 ({})",
                target.provider_name,
                target.credential_source.badge()
            );
        }

        match target.api {
            ProviderApi::OpenaiCompatible => {
                let base_body = json!({
                    "model": target.model_id,
                    "messages": messages,
                    "temperature": self.cfg.temperature,
                    "max_tokens": max_tokens,
                    "stream": false,
                });

                let mut body = base_body.clone();
                let injected_key = if is_title_task {
                    if let Some((k, v)) = self.non_thinking_param(target) {
                        if let Some(obj) = body.as_object_mut() {
                            obj.insert(k.to_string(), v);
                        }
                        Some(k)
                    } else {
                        None
                    }
                } else {
                    None
                };

                let (mut status, mut text) = self.send_json_body(target, &body).await?;

                // Automatic fallback if a strict OpenAI-compatible proxy rejects vendor thinking parameters
                if status == reqwest::StatusCode::BAD_REQUEST && injected_key.is_some() {
                    debug!(
                        "LLM endpoint returned HTTP 400 with {:?}; retrying standard OpenAI payload",
                        injected_key
                    );
                    self.thinking_param_unsupported
                        .store(true, Ordering::Relaxed);
                    let retry = self.send_json_body(target, &base_body).await?;
                    status = retry.0;
                    text = retry.1;
                }

                if !status.is_success() {
                    anyhow::bail!("LLM API HTTP {}: {}", status, text);
                }

                let v: Value = serde_json::from_str(&text)
                    .with_context(|| format!("Invalid JSON from LLM endpoint: {text}"))?;
                let content = v["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(content)
            }
            ProviderApi::Anthropic => {
                let body = build_anthropic_body(
                    &target.model_id,
                    messages,
                    self.cfg.temperature,
                    max_tokens,
                    false,
                );
                let (status, text) = self.send_json_body(target, &body).await?;
                if !status.is_success() {
                    anyhow::bail!("Anthropic API HTTP {}: {}", status, text);
                }
                parse_anthropic_complete_response(&text)
            }
        }
    }

    async fn chat_stream<F>(
        &self,
        target: &ResolvedTarget,
        messages: &[ChatMessage],
        max_tokens: u32,
        on_chunk: &mut F,
    ) -> Result<String>
    where
        F: FnMut(&str),
    {
        if !target.is_ready() {
            anyhow::bail!(
                "服务商 '{}' 尚未配置凭证 ({})",
                target.provider_name,
                target.credential_source.badge()
            );
        }

        let body = match target.api {
            ProviderApi::OpenaiCompatible => json!({
                "model": target.model_id,
                "messages": messages,
                "temperature": self.cfg.temperature,
                "max_tokens": max_tokens,
                "stream": true,
            }),
            ProviderApi::Anthropic => build_anthropic_body(
                &target.model_id,
                messages,
                self.cfg.temperature,
                max_tokens,
                true,
            ),
        };

        let url = Self::target_endpoint(target);
        let headers = self.build_headers(target);
        let resp = self
            .http
            .post(&url)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("LLM stream request to {url} failed"))?;

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            anyhow::bail!("LLM API HTTP {}: {}", status, err_body);
        }

        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        // Non-SSE JSON fallback if a reverse proxy ignores `stream: true`
        if !content_type.contains("event-stream") && content_type.contains("json") {
            let text = resp.text().await?;
            let full = match target.api {
                ProviderApi::OpenaiCompatible => {
                    let v: Value = serde_json::from_str(&text)?;
                    v["choices"][0]["message"]["content"]
                        .as_str()
                        .unwrap_or("")
                        .to_string()
                }
                ProviderApi::Anthropic => parse_anthropic_complete_response(&text)?,
            };
            on_chunk(&full);
            return Ok(full);
        }

        let mut stream = resp.bytes_stream();
        let mut buffer = String::new();
        let mut full_output = String::new();

        while let Some(item) = stream.next().await {
            let bytes = item.context("Error reading SSE stream chunk")?;
            buffer.push_str(&String::from_utf8_lossy(&bytes));

            while let Some(newline_pos) = buffer.find('\n') {
                let line = buffer[..newline_pos].trim().to_string();
                buffer.drain(..=newline_pos);

                if line.is_empty() || line.starts_with(':') || line.starts_with("event:") {
                    continue;
                }
                if let Some(data) = line.strip_prefix("data:") {
                    let payload = data.trim();
                    match target.api {
                        ProviderApi::OpenaiCompatible => {
                            if payload == "[DONE]" {
                                return Ok(full_output);
                            }
                            if let Ok(v) = serde_json::from_str::<Value>(payload) {
                                if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
                                    if !delta.is_empty() {
                                        on_chunk(delta);
                                        full_output.push_str(delta);
                                    }
                                }
                            }
                        }
                        ProviderApi::Anthropic => {
                            if let Some(done) =
                                parse_anthropic_sse_data(payload, on_chunk, &mut full_output)?
                            {
                                if done {
                                    return Ok(full_output);
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(full_output)
    }
}

pub fn anthropic_messages_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/messages") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

pub fn build_anthropic_body(
    model_id: &str,
    messages: &[ChatMessage],
    temperature: f32,
    max_tokens: u32,
    stream: bool,
) -> Value {
    let mut system_parts = Vec::new();
    let mut user_msgs = Vec::new();

    for m in messages {
        if m.role == "system" {
            if !m.content.trim().is_empty() {
                system_parts.push(m.content.as_str());
            }
        } else {
            user_msgs.push(json!({
                "role": m.role,
                "content": m.content,
            }));
        }
    }

    let clamped_temp = ((temperature.clamp(0.0, 1.0) as f64) * 100.0).round() / 100.0;
    let mut body = json!({
        "model": model_id,
        "messages": user_msgs,
        "max_tokens": max_tokens,
        "temperature": clamped_temp,
        "stream": stream,
    });

    if !system_parts.is_empty() {
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "system".to_owned(),
                Value::String(system_parts.join("\n\n")),
            );
        }
    }

    body
}

pub fn parse_anthropic_complete_response(raw: &str) -> Result<String> {
    let v: Value = serde_json::from_str(raw)
        .with_context(|| format!("Invalid JSON from Anthropic endpoint: {raw}"))?;
    let mut out = String::new();
    if let Some(blocks) = v.get("content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    out.push_str(t);
                }
            }
        }
    }
    Ok(out)
}

/// Process a single `data:` line from Anthropic Messages SSE.
/// Returns `Ok(Some(true))` when `message_stop` is reached.
pub fn parse_anthropic_sse_data<F>(
    payload: &str,
    on_chunk: &mut F,
    full_output: &mut String,
) -> Result<Option<bool>>
where
    F: FnMut(&str),
{
    if payload == "[DONE]" {
        return Ok(Some(true));
    }
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        return Ok(None);
    };
    match v.get("type").and_then(Value::as_str) {
        Some("content_block_delta") => {
            if let Some(delta_text) = v
                .get("delta")
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
            {
                if !delta_text.is_empty() {
                    on_chunk(delta_text);
                    full_output.push_str(delta_text);
                }
            }
            Ok(Some(false))
        }
        Some("message_stop") => Ok(Some(true)),
        Some("error") => {
            let msg = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or(payload);
            anyhow::bail!("Anthropic stream error: {msg}");
        }
        _ => Ok(Some(false)),
    }
}

pub fn build_incremental_user_payload(
    prev_l1: &WorkingMemory,
    l0_events: &[CommandEvent],
) -> String {
    let mut out = String::new();
    out.push_str("=== 旧 L1 工作记忆 ===\n");
    out.push_str(&serde_json::to_string_pretty(prev_l1).unwrap_or_else(|_| "{}".into()));
    out.push_str("\n\n=== 新增 L0 命令与输出增量 ===\n");

    for (idx, ev) in l0_events.iter().enumerate() {
        let status_str = match ev.exit_code {
            Some(code) => format!("exit={} ({}ms)", code, ev.duration_ms.unwrap_or(0)),
            None => "RUNNING (仍在执行中)".to_string(),
        };
        let branch_str = ev
            .git_branch
            .as_deref()
            .filter(|b| !b.is_empty())
            .map(|b| format!(" [git:{b}]"))
            .unwrap_or_default();

        out.push_str(&format!(
            "[#{}] cwd={}{} | {}\n$ {}\n",
            idx + 1,
            ev.cwd,
            branch_str,
            status_str,
            ev.command
        ));
        if !ev.output_snippet.trim().is_empty() {
            out.push_str("--- output ---\n");
            out.push_str(ev.output_snippet.trim());
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

pub fn build_full_summary_payload(
    snapshot: &SessionSnapshot,
    live_screen: Option<&str>,
    question: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str("=== L2 阶段历史时间线 (已完成里程碑) ===\n");
    if snapshot.l2_episodes.is_empty() {
        out.push_str("(暂无历史阶段切换)\n");
    } else {
        for ep in &snapshot.l2_episodes {
            out.push_str(&format!("- {} {}\n", ep.format_time_range(), ep.summary));
        }
    }

    out.push_str("\n=== L1 当前滚动工作记忆 ===\n");
    out.push_str(
        &serde_json::to_string_pretty(&snapshot.session.l1).unwrap_or_else(|_| "{}".into()),
    );

    out.push_str("\n\n=== L0 最近命令与关键输出 ===\n");
    if snapshot.recent_l0.is_empty() {
        out.push_str("(暂无记录的命令)\n");
    } else {
        for ev in &snapshot.recent_l0 {
            let code_str = ev
                .exit_code
                .map(|c| format!("exit={c}"))
                .unwrap_or_else(|| "RUNNING".into());
            out.push_str(&format!(
                "[cwd={}] ({}) $ {}\n",
                ev.cwd, code_str, ev.command
            ));
            if !ev.output_snippet.trim().is_empty() {
                out.push_str(ev.output_snippet.trim());
                out.push('\n');
            }
            out.push('\n');
        }
    }

    if let Some(screen) = live_screen.filter(|s| !s.trim().is_empty()) {
        out.push_str("=== 当前实时屏幕可见内容快照 ===\n");
        out.push_str(screen.trim());
        out.push('\n');
    }

    if let Some(q) = question.filter(|q| !q.trim().is_empty()) {
        out.push_str("\n=== 用户提问 ===\n");
        out.push_str(q.trim());
        out.push('\n');
    }

    out
}

fn strip_think_blocks(raw: &str) -> String {
    static THINK_RE: OnceLock<Regex> = OnceLock::new();
    let re = THINK_RE.get_or_init(|| {
        Regex::new(r"(?s)<think>.*?</think>").expect("valid static THINK_RE regex")
    });
    re.replace_all(raw, "").into_owned()
}

pub fn parse_l1_json(raw: &str) -> Result<L1TransitionResponse> {
    let cleaned = strip_think_blocks(raw);
    let trimmed = cleaned.trim();

    if let Ok(parsed) = serde_json::from_str::<L1TransitionResponse>(trimmed) {
        return Ok(parsed);
    }

    let start = trimmed
        .find('{')
        .context("No '{' found in LLM JSON response")?;
    let end = trimmed
        .rfind('}')
        .context("No '}' found in LLM JSON response")?;
    if end < start {
        anyhow::bail!("Malformed JSON braces in LLM response");
    }
    let slice = &trimmed[start..=end];
    let parsed = serde_json::from_str::<L1TransitionResponse>(slice)?;
    Ok(parsed)
}

/// Deterministic local heuristic fallback when no LLM API key is configured yet.
pub fn heuristic_fallback_l1(
    prev_l1: &WorkingMemory,
    l0_events: &[CommandEvent],
) -> L1TransitionResponse {
    let Some(last) = l0_events.last() else {
        return L1TransitionResponse {
            window_title: prev_l1.window_title.clone(),
            current_goal: prev_l1.current_goal.clone(),
            workspace: prev_l1.workspace.clone(),
            status: prev_l1.status,
            key_context: prev_l1.key_context.clone(),
            open_errors: prev_l1.open_errors.clone(),
            topic_shifted: false,
            archived_episode: None,
        };
    };

    let proj = last
        .cwd
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or(&last.cwd);
    let first_word = last
        .command
        .split_whitespace()
        .find(|w| !w.contains('=') && *w != "sudo")
        .unwrap_or("shell");

    let status = match last.exit_code {
        None => SessionStatus::Running,
        Some(0) => SessionStatus::Active,
        Some(_) => SessionStatus::Debugging,
    };

    L1TransitionResponse {
        window_title: format!("{proj}: {first_word}"),
        current_goal: format!("在 {} 执行 `{}`", last.cwd, last.command),
        workspace: last.cwd.clone(),
        status,
        key_context: vec![first_word.to_string(), proj.to_string()],
        open_errors: if matches!(last.exit_code, Some(c) if c != 0) {
            vec![format!(
                "`{}` exited with {}",
                first_word,
                last.exit_code.unwrap_or(1)
            )]
        } else {
            Vec::new()
        },
        topic_shifted: false,
        archived_episode: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_l1_json_with_think_and_fences() {
        let raw = r#"<think>Let me analyze the command delta...</think>
```json
{
  "window_title": "修复 Redis 连接超时",
  "current_goal": "定位缓存池连接耗尽问题",
  "workspace": "~/backend",
  "status": "debugging",
  "key_context": ["redis.rs", "cargo test"],
  "open_errors": ["PoolTimedOut"],
  "topic_shifted": true,
  "archived_episode": "完成基础日志模块重构"
}
```"#;
        let res = parse_l1_json(raw).unwrap();
        assert_eq!(res.window_title, "修复 Redis 连接超时");
        assert_eq!(res.status, SessionStatus::Debugging);
        assert!(res.topic_shifted);
        assert_eq!(
            res.archived_episode.as_deref(),
            Some("完成基础日志模块重构")
        );
    }

    #[test]
    fn test_non_thinking_param_across_providers() {
        let auth = AuthStore::default();
        let custom = BTreeMap::new();

        let cfg = LlmConfig {
            model: "deepseek/deepseek-chat".into(),
            disable_title_thinking: true,
            ..LlmConfig::default()
        };
        let client = LlmClient::new(cfg, &custom, &auth).unwrap();
        assert_eq!(
            client.non_thinking_param(client.title_target()),
            Some(("thinking", json!({ "type": "disabled" })))
        );

        let reasoner_cfg = LlmConfig {
            model: "deepseek/deepseek-reasoner".into(),
            disable_title_thinking: true,
            ..LlmConfig::default()
        };
        let r_client = LlmClient::new(reasoner_cfg, &custom, &auth).unwrap();
        assert_eq!(r_client.non_thinking_param(r_client.title_target()), None);

        let qwen_cfg = LlmConfig {
            model: "dashscope/qwen3-8b".into(),
            disable_title_thinking: true,
            ..LlmConfig::default()
        };
        let q_client = LlmClient::new(qwen_cfg, &custom, &auth).unwrap();
        assert_eq!(
            q_client.non_thinking_param(q_client.title_target()),
            Some(("enable_thinking", json!(false)))
        );

        let anth_cfg = LlmConfig {
            model: "anthropic/claude-haiku-4-5".into(),
            disable_title_thinking: true,
            ..LlmConfig::default()
        };
        let a_client = LlmClient::new(anth_cfg, &custom, &auth).unwrap();
        assert_eq!(a_client.non_thinking_param(a_client.title_target()), None);
    }

    #[test]
    fn test_anthropic_payload_and_sse_parsing() {
        assert_eq!(
            anthropic_messages_endpoint("https://api.anthropic.com/v1/"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );

        let msgs = vec![
            ChatMessage {
                role: "system",
                content: "You are concise.".into(),
            },
            ChatMessage {
                role: "user",
                content: "Summarize terminal.".into(),
            },
        ];
        let body = build_anthropic_body("claude-sonnet-4-5", &msgs, 1.5, 512, true);
        assert_eq!(body["system"], "You are concise.");
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["temperature"], 1.0);
        assert_eq!(body["stream"], true);

        let complete_raw = r#"{
            "id": "msg_01",
            "type": "message",
            "content": [
                {"type": "thinking", "thinking": "..."},
                {"type": "text", "text": "窗口总结结果"}
            ]
        }"#;
        assert_eq!(
            parse_anthropic_complete_response(complete_raw).unwrap(),
            "窗口总结结果"
        );

        let mut chunks = Vec::new();
        let mut full = String::new();
        let step1 = parse_anthropic_sse_data(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你好"}}"#,
            &mut |c| chunks.push(c.to_owned()),
            &mut full,
        )
        .unwrap();
        assert_eq!(step1, Some(false));
        let step2 = parse_anthropic_sse_data(
            r#"{"type":"message_stop"}"#,
            &mut |c| chunks.push(c.to_owned()),
            &mut full,
        )
        .unwrap();
        assert_eq!(step2, Some(true));
        assert_eq!(full, "你好");
        assert_eq!(chunks, vec!["你好"]);
    }
}
