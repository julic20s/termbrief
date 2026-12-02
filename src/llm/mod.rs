use crate::config::LlmConfig;
use crate::memory::{CommandEvent, SessionRecord, SessionSnapshot, SessionStatus, WorkingMemory};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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

#[derive(Debug, Serialize)]
struct ChatMessage {
    role: &'static str,
    content: String,
}

pub struct LlmClient {
    cfg: LlmConfig,
    http: reqwest::Client,
    thinking_param_unsupported: AtomicBool,
}

impl LlmClient {
    pub fn new(cfg: LlmConfig) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (k, v) in &cfg.extra_headers {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(hn, hv);
            }
        }

        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(cfg.timeout_secs.max(5)))
            .build()
            .context("Failed to initialize HTTP client")?;

        Ok(Self {
            cfg,
            http,
            thinking_param_unsupported: AtomicBool::new(false),
        })
    }

    pub fn is_configured(&self) -> bool {
        if self.cfg.resolve_api_key().is_some() {
            return true;
        }
        let lower = self.cfg.base_url.to_ascii_lowercase();
        lower.contains("localhost") || lower.contains("127.0.0.1")
    }

    /// Send a lightweight probe request to verify endpoint, auth, and model availability.
    /// Returns round-trip latency in milliseconds.
    pub async fn probe_connection(&self) -> Result<u64> {
        let start = std::time::Instant::now();
        let msgs = vec![ChatMessage {
            role: "user",
            content: "ping".to_string(),
        }];
        let _ = self.chat_complete(&self.cfg.title_model, &msgs, 8).await?;
        Ok(start.elapsed().as_millis() as u64)
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/chat/completions",
            self.cfg.base_url.trim_end_matches('/')
        )
    }

    fn auth_header(&self) -> Option<HeaderValue> {
        let key = self.cfg.resolve_api_key()?;
        HeaderValue::from_str(&format!("Bearer {}", key)).ok()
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
            .chat_complete(&self.cfg.title_model, &messages, max_tokens)
            .await?;
        let parsed = parse_l1_json(&raw_reply)
            .with_context(|| format!("Failed to parse L1 JSON from model output: {}", raw_reply))?;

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
            .chat_complete(&self.cfg.title_model, &messages, 60)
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
            .chat_stream(
                self.cfg.effective_summary_model(),
                &messages,
                1200,
                &mut on_chunk,
            )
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
        self.chat_stream(
            self.cfg.effective_summary_model(),
            &messages,
            1000,
            &mut on_chunk,
        )
        .await
    }

    /// Determine provider-specific non-thinking parameter for lightweight title / L1 JSON requests.
    /// Prevents hybrid reasoning models (such as `deepseek-flash`, `deepseek-v4-pro`, `qwen3`, `glm-4.5`)
    /// from burning hundreds of CoT tokens or exhausting `max_tokens` before emitting JSON.
    fn non_thinking_param(&self, model: &str) -> Option<(&'static str, Value)> {
        if !self.cfg.disable_title_thinking
            || self.thinking_param_unsupported.load(Ordering::Relaxed)
        {
            return None;
        }

        let url = self.cfg.base_url.to_ascii_lowercase();
        let m = model.trim().to_ascii_lowercase();

        // Dedicated reasoning-only models cannot disable thinking
        if m.contains("deepseek-reasoner") || m == "r1" || m.contains("-r1") || m.contains("/r1") {
            return None;
        }

        if url.contains("deepseek.com") || m.starts_with("deepseek-") {
            return Some(("thinking", json!({ "type": "disabled" })));
        }

        if url.contains("dashscope.aliyuncs.com")
            || url.contains("siliconflow.cn")
            || m.starts_with("qwen3")
            || m.contains("/qwen3")
        {
            return Some(("enable_thinking", json!(false)));
        }

        if url.contains("bigmodel.cn") || m.starts_with("glm-4.5") || m.starts_with("glm-5") {
            return Some(("thinking", json!({ "type": "disabled" })));
        }

        if url.contains("openrouter.ai") {
            return Some(("reasoning", json!({ "enabled": false })));
        }

        None
    }

    async fn send_chat_body(&self, body: &Value) -> Result<(reqwest::StatusCode, String)> {
        let mut req = self.http.post(self.endpoint()).json(body);
        if let Some(auth) = self.auth_header() {
            req = req.header(AUTHORIZATION, auth);
        }
        let resp = req.send().await.context("LLM HTTP request failed")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Ok((status, text))
    }

    async fn chat_complete(
        &self,
        model: &str,
        messages: &[ChatMessage],
        max_tokens: u32,
    ) -> Result<String> {
        if !self.is_configured() {
            anyhow::bail!(
                "LLM API key not configured (set ${} or run `tbrief config set llm.api_key ...`)",
                self.cfg.api_key_env
            );
        }

        let base_body = json!({
            "model": model,
            "messages": messages,
            "temperature": self.cfg.temperature,
            "max_tokens": max_tokens,
            "stream": false,
        });

        let mut body = base_body.clone();
        let injected_key = if let Some((k, v)) = self.non_thinking_param(model) {
            if let Some(obj) = body.as_object_mut() {
                obj.insert(k.to_string(), v);
            }
            Some(k)
        } else {
            None
        };

        let (mut status, mut text) = self.send_chat_body(&body).await?;

        // Automatic fallback if a strict OpenAI-compatible proxy rejects vendor thinking parameters
        if status == reqwest::StatusCode::BAD_REQUEST && injected_key.is_some() {
            debug!(
                "LLM endpoint returned HTTP 400 with {:?}; retrying standard OpenAI payload",
                injected_key
            );
            self.thinking_param_unsupported
                .store(true, Ordering::Relaxed);
            let retry = self.send_chat_body(&base_body).await?;
            status = retry.0;
            text = retry.1;
        }

        if !status.is_success() {
            anyhow::bail!("LLM API HTTP {}: {}", status, text);
        }

        let v: Value = serde_json::from_str(&text)
            .with_context(|| format!("Invalid JSON from LLM endpoint: {}", text))?;
        let content = v["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string();
        Ok(content)
    }

    async fn chat_stream<F>(
        &self,
        model: &str,
        messages: &[ChatMessage],
        max_tokens: u32,
        on_chunk: &mut F,
    ) -> Result<String>
    where
        F: FnMut(&str),
    {
        if !self.is_configured() {
            anyhow::bail!(
                "LLM API key not configured (set ${} or run `tbrief config set llm.api_key ...`)",
                self.cfg.api_key_env
            );
        }

        let body = json!({
            "model": model,
            "messages": messages,
            "temperature": self.cfg.temperature,
            "max_tokens": max_tokens,
            "stream": true,
        });

        let mut req = self.http.post(self.endpoint()).json(&body);
        if let Some(auth) = self.auth_header() {
            req = req.header(AUTHORIZATION, auth);
        }

        let resp = req.send().await.context("LLM stream request failed")?;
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

        // Non-SSE JSON fallback if an OpenAI-compatible proxy ignores `stream: true`
        if !content_type.contains("event-stream") && content_type.contains("json") {
            let text = resp.text().await?;
            let v: Value = serde_json::from_str(&text)?;
            let full = v["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string();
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

                if line.is_empty() || line.starts_with(':') {
                    continue;
                }
                if let Some(data) = line.strip_prefix("data:") {
                    let payload = data.trim();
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
            }
        }

        Ok(full_output)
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
            .map(|b| format!(" [git:{}]", b))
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
                .map(|c| format!("exit={}", c))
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
        window_title: format!("{}: {}", proj, first_word),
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
    fn test_non_thinking_param_for_deepseek_flash_and_providers() {
        let mut cfg = LlmConfig {
            base_url: "https://api.deepseek.com/v1".into(),
            title_model: "deepseek-flash".into(),
            disable_title_thinking: true,
            ..LlmConfig::default()
        };
        let client = LlmClient::new(cfg.clone()).unwrap();
        assert_eq!(
            client.non_thinking_param("deepseek-flash"),
            Some(("thinking", json!({ "type": "disabled" })))
        );
        // Dedicated reasoner should not inject disabled thinking
        assert_eq!(client.non_thinking_param("deepseek-reasoner"), None);

        // DashScope Qwen hybrid thinking
        cfg.base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1".into();
        let qwen_client = LlmClient::new(cfg.clone()).unwrap();
        assert_eq!(
            qwen_client.non_thinking_param("qwen3-8b"),
            Some(("enable_thinking", json!(false)))
        );

        // Standard OpenAI gpt-4o-mini should stay clean
        cfg.base_url = "https://api.openai.com/v1".into();
        let oai_client = LlmClient::new(cfg.clone()).unwrap();
        assert_eq!(oai_client.non_thinking_param("gpt-4o-mini"), None);

        // Explicitly opting out disables injection
        cfg.base_url = "https://api.deepseek.com".into();
        cfg.disable_title_thinking = false;
        let disabled_client = LlmClient::new(cfg).unwrap();
        assert_eq!(disabled_client.non_thinking_param("deepseek-flash"), None);
    }
}
