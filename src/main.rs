mod auth;
mod config;
mod daemon;
mod ipc;
mod llm;
mod logging;
mod memory;
mod redactor;
mod terminal;
mod tui;

use crate::auth::{write_atomic_0600, AuthStore};
use crate::config::{AppPaths, CaptureMode, Config};
use crate::ipc::{
    notify_session_exit_fast, send_hook_std, send_request, spawn_daemon_detached, IpcRequest,
    IpcResponse,
};
use crate::llm::providers::{
    collect_model_choices, pad_display_width, resolve_all_providers, resolve_provider,
    resolve_provider_credential, CredentialSource, CustomProviderConfig, ProviderApi,
};
use crate::llm::LlmClient;
use crate::memory::SessionSnapshot;
use crate::redactor::RedactorEngine;
use crate::terminal::{cached_title_file, detect_current_terminal};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

const ZSH_INIT_SCRIPT: &str = include_str!("../shell/zsh.zsh");
const BASH_INIT_SCRIPT: &str = include_str!("../shell/bash.bash");
const FISH_INIT_SCRIPT: &str = include_str!("../shell/fish.fish");

#[derive(Parser, Debug)]
#[command(
    name = "tbrief",
    version,
    about = "termbrief: Multi-terminal intelligent session summarizer & auto-title manager"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// 总结当前命令行窗口内容（默认子命令，支持流式输出、跨窗口汇总与提问）
    #[command(visible_alias = "summary")]
    Sum {
        /// 汇总当前机器上所有活跃终端窗口的工作状态
        #[arg(short, long)]
        all: bool,
        /// 基于当前窗口增量记忆进行针对性提问
        #[arg(short = 'q', long = "ask")]
        ask: Option<String>,
        /// 指定目标终端会话 ID（默认读取当前窗口 $TERMBRIEF_SESSION_ID）
        #[arg(short, long)]
        session: Option<String>,
        /// 将总结导出为 Markdown 文件
        #[arg(short, long)]
        export: Option<PathBuf>,
        /// 仅输出本地 L2/L1/L0 结构化记忆，不请求外部大模型 API
        #[arg(long)]
        local: bool,
    },
    /// 输出指定 Shell 的集成初始化脚本 (zsh | bash | fish)
    Init {
        #[arg(default_value = "zsh")]
        shell: String,
    },
    /// 在内置透明 VT100 PTY 包装器中启动交互式 Shell（用于裸终端完整捕获 stdout/stderr）
    Wrap {
        #[arg(long)]
        shell: Option<String>,
    },
    /// 查看守护进程、采集模式与所有活跃终端会话状态
    Status,
    /// 锁定当前窗口标题，暂停自动覆盖
    Pin {
        /// 要锁定的标题文本
        title: String,
    },
    /// 解除当前窗口标题锁定，恢复智能标题更新
    Unpin,
    /// 立即触发刷新当前窗口标题
    Refresh,
    /// 暂停当前窗口的内容采集与自动总结
    Pause,
    /// 恢复当前窗口的内容采集与自动总结
    Resume,
    /// 审查当前窗口最近一次发送（或待发送）给大模型的脱敏后 Payload
    Inspect {
        #[arg(short, long)]
        session: Option<String>,
    },
    /// 使用当前脱敏配置实时测试文本或标准输入脱敏效果
    Redact {
        /// 待测试文本（留空则从标准输入读取）
        text: Option<String>,
    },
    /// 绑定或管理模型服务商凭证 (~/.local/share/termbrief/auth.json)
    #[command(visible_alias = "connect")]
    Auth {
        #[command(subcommand)]
        action: Option<AuthAction>,
    },
    /// 交互式搜索切换模型，或直接指定 `provider/model`
    #[command(visible_alias = "models")]
    Model {
        /// 直接设置目标模型 (格式: `provider/model`，留空打开交互式模糊搜索选择器)
        spec: Option<String>,
        /// 将指定模型设为轻量标题模型 (`llm.small_model`)
        #[arg(long)]
        small: bool,
        /// 清空独立标题模型设置，恢复自动跟随主模型
        #[arg(long)]
        clear_small: bool,
        /// 列出当前已就绪服务商与可用模型列表 (自动合并在线 `/models` 探测结果)
        #[arg(short, long)]
        list: bool,
    },
    /// 打开全屏交互式配置中心 TUI（支持服务商连接、模型选择、标题预览与实时脱敏沙盒）
    #[command(visible_alias = "ui")]
    Tui,
    /// 管理配置文件（无参数直接打开交互式 TUI；子命令支持 init | path | show | set）
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// 查看、实时追踪或管理后台守护进程日志 (~/.local/share/termbrief/daemon.log)
    #[command(visible_alias = "log")]
    Logs {
        /// 实时持续输出新增日志 (类似 tail -f，按 Ctrl+C 停止)
        #[arg(short, long)]
        follow: bool,
        /// 显示末尾多少行日志
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
        /// 仅打印日志文件路径
        #[arg(long)]
        path: bool,
        /// 清空当前日志文件与轮转备份
        #[arg(long)]
        clear: bool,
        /// 快速修改守护进程日志级别并立即热生效 (error | warn | info | debug | trace)
        #[arg(long)]
        level: Option<String>,
    },
    /// 启动或控制后台守护进程 tbriefd
    Daemon {
        /// 停止正在运行的后台守护进程
        #[arg(long)]
        stop: bool,
        /// 重启后台守护进程（升级二进制后使用）
        #[arg(long)]
        restart: bool,
        /// 热重载守护进程配置
        #[arg(long)]
        reload: bool,
    },
    /// \[内部高速通道\] Shell 钩子事件上报
    #[command(hide = true)]
    Hook {
        #[command(subcommand)]
        event: HookEvent,
    },
    /// \[内部高速通道\] 检查当前环境是否启用自动 PTY 包装
    #[command(hide = true)]
    CheckAutoPty,
    /// \[内部高速通道\] 输出指定会话的本地标题缓存文件路径
    #[command(hide = true)]
    TitleCachePath { session_id: String },
}

#[derive(Subcommand, Debug)]
enum AuthAction {
    /// 绑定服务商 API Key（不带密钥参数时打开交互式向导；已保存密钥单向锁定不可回看）
    Login {
        /// 服务商 ID（如 deepseek / openai / anthropic / dashscope / openrouter，或自定义 ID）
        provider: Option<String>,
        /// 从标准输入安全读取 API Key（推荐用于脚本或密码管理器管道，避免留在 Shell 历史记录中）
        #[arg(long, conflicts_with = "key")]
        key_stdin: bool,
        /// 直接传入 API Key（注意：交互式 Shell 推荐使用 `tbrief auth` 向导或 `--key-stdin` 以防写入历史记录）
        #[arg(short, long)]
        key: Option<String>,
        /// 新增或覆盖自定义服务商的 Base URL（可选）
        #[arg(long)]
        base_url: Option<String>,
        /// 自定义服务商接口协议: openai-compatible | anthropic
        #[arg(long, default_value = "openai-compatible")]
        api: String,
    },
    /// 查看所有内置与自定义服务商的凭证就绪状态
    #[command(visible_alias = "ls")]
    List,
    /// 移除 auth.json 中已保存的服务商密钥
    #[command(visible_alias = "rm")]
    Logout {
        /// 要移除凭证的服务商 ID
        provider: String,
    },
}

#[derive(Subcommand, Debug)]
enum ConfigAction {
    /// 生成带完整中文注释的默认配置文件 (~/.config/termbrief/config.toml)
    Init {
        #[arg(long)]
        force: bool,
    },
    /// 打印当前配置文件路径
    Path,
    /// 显示当前生效的完整配置
    Show,
    /// 快速修改配置项并通知守护进程热加载 (例如: tbrief config set capture.mode pty)
    Set { key: String, value: String },
}

#[derive(Subcommand, Debug)]
enum HookEvent {
    Preexec {
        #[arg(long)]
        session: String,
        #[arg(long, default_value = "zsh")]
        shell: String,
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long)]
        cwd: String,
        #[arg(long)]
        cmd: String,
    },
    Precmd {
        #[arg(long)]
        session: String,
        #[arg(long)]
        exit_code: i32,
        #[arg(long, default_value_t = 0)]
        duration_ms: u64,
        #[arg(long)]
        cwd: String,
    },
    Exit {
        #[arg(long)]
        session: String,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = AppPaths::resolve();

    // Zero-Tokio synchronous fast path for sub-millisecond shell hooks & shell init
    match cli.command {
        Some(Commands::Init { shell }) => {
            match shell.to_ascii_lowercase().as_str() {
                "zsh" => print!("{}", ZSH_INIT_SCRIPT),
                "bash" => print!("{}", BASH_INIT_SCRIPT),
                "fish" => print!("{}", FISH_INIT_SCRIPT),
                other => anyhow::bail!(
                    "Unsupported shell '{}'. Supported shells: zsh, bash, fish",
                    other
                ),
            }
            Ok(())
        }
        Some(Commands::TitleCachePath { session_id }) => {
            println!("{}", cached_title_file(&paths, &session_id).display());
            Ok(())
        }
        Some(Commands::CheckAutoPty) => {
            let cfg = Config::load(&paths.config_file).unwrap_or_default();
            let det = detect_current_terminal();
            if cfg.capture.mode == CaptureMode::Pty && !det.kind.has_native_capture() {
                std::process::exit(0);
            } else {
                std::process::exit(1);
            }
        }
        Some(Commands::Wrap { shell }) => {
            let cfg = Config::load(&paths.config_file).unwrap_or_default();
            let code = terminal::pty_wrap::run_pty_wrapper(&paths, &cfg, shell.as_deref())?;
            std::process::exit(code);
        }
        Some(Commands::Hook { event }) => {
            let _ = handle_hook_fast(&paths, event);
            Ok(())
        }
        Some(Commands::Redact { text }) => {
            let cfg = Config::load(&paths.config_file)?;
            let engine = RedactorEngine::new(cfg.redaction)?;
            let mut vault = engine.new_vault();
            let input = match text {
                Some(t) => t,
                None => {
                    let mut buf = String::new();
                    io::stdin().read_to_string(&mut buf)?;
                    buf
                }
            };
            print!("{}", engine.redact(&input, &mut vault));
            if !input.ends_with('\n') {
                println!();
            }
            Ok(())
        }
        other => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("Failed to start Tokio runtime")?;
            rt.block_on(run_async_cli(paths, other))
        }
    }
}

/// Ultra-fast stdlib Unix socket hook sender (< 1ms, no async runtime overhead).
fn handle_hook_fast(paths: &AppPaths, event: HookEvent) -> Result<()> {
    let req = match event {
        HookEvent::Preexec {
            session,
            shell,
            pid,
            cwd,
            cmd,
        } => {
            let det = detect_current_terminal();
            IpcRequest::Preexec {
                session_id: session,
                shell,
                pid,
                command: cmd,
                cwd,
                git_root: None,
                git_branch: None,
                tty: det.tty,
                term_program: Some(det.term_program),
                pane_id: det.pane_id,
            }
        }
        HookEvent::Precmd {
            session,
            exit_code,
            duration_ms,
            cwd,
        } => IpcRequest::Precmd {
            session_id: session,
            exit_code,
            duration_ms,
            cwd,
            git_root: None,
            git_branch: None,
        },
        HookEvent::Exit { session } => {
            notify_session_exit_fast(paths, &session);
            return Ok(());
        }
    };

    if send_hook_std(&paths.socket_file, &req).is_ok() {
        return Ok(());
    }

    // Cold start: launch daemon in background and retry briefly
    let _ = spawn_daemon_detached(paths);
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(12));
        if send_hook_std(&paths.socket_file, &req).is_ok() {
            break;
        }
    }
    Ok(())
}

async fn run_async_cli(paths: AppPaths, command: Option<Commands>) -> Result<()> {
    let cmd = command.unwrap_or(Commands::Sum {
        all: false,
        ask: None,
        session: None,
        export: None,
        local: false,
    });

    match cmd {
        Commands::Logs {
            follow,
            lines,
            path,
            clear,
            level,
        } => handle_logs_cmd(&paths, follow, lines, path, clear, level).await,
        Commands::Daemon {
            stop,
            restart,
            reload,
        } => {
            if stop || restart {
                if paths.socket_file.exists() {
                    let _ = send_request(&paths, &IpcRequest::Shutdown, false).await;
                    for _ in 0..20 {
                        if !paths.socket_file.exists() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    let _ = fs::remove_file(&paths.socket_file);
                    if !restart {
                        println!("已停止 tbriefd 后台守护进程。");
                        return Ok(());
                    }
                } else if !restart {
                    println!("tbriefd 当前未运行。");
                    return Ok(());
                }

                if restart {
                    spawn_daemon_detached(&paths)?;
                    let resp = send_request(&paths, &IpcRequest::Ping, true).await?;
                    if let IpcResponse::Pong { pid, version, .. } = resp {
                        println!("已重启 tbriefd 后台守护进程 (PID {}, v{})。", pid, version);
                    }
                    return Ok(());
                }
            }
            if reload {
                let _ = send_request(&paths, &IpcRequest::ReloadConfig, true).await?;
                println!("已热重载 tbriefd 配置。");
                return Ok(());
            }

            paths.ensure_dirs()?;
            let cfg = Config::load(&paths.config_file)?;
            logging::init_daemon_logging(&paths, &cfg.daemon);
            daemon::run_daemon_server(paths, cfg).await
        }
        Commands::Auth { action } => handle_auth_cmd(&paths, action).await,
        Commands::Model {
            spec,
            small,
            clear_small,
            list,
        } => handle_model_cmd(&paths, spec, small, clear_small, list).await,
        Commands::Tui => tui::run_config_tui(&paths).await,
        Commands::Config { action } => match action {
            Some(act) => handle_config_cmd(&paths, act).await,
            None => tui::run_config_tui(&paths).await,
        },
        Commands::Sum {
            all,
            ask,
            session,
            export,
            local,
        } => handle_sum_cmd(&paths, all, ask, session, export, local).await,
        Commands::Status => handle_status_cmd(&paths).await,
        Commands::Pin { title } => {
            let sid = require_session_id(None)?;
            send_request(
                &paths,
                &IpcRequest::SetPinned {
                    session_id: sid,
                    title: Some(title.clone()),
                },
                true,
            )
            .await?;
            println!("已锁定当前窗口标题为: {}", title);
            Ok(())
        }
        Commands::Unpin => {
            let sid = require_session_id(None)?;
            send_request(
                &paths,
                &IpcRequest::SetPinned {
                    session_id: sid.clone(),
                    title: None,
                },
                true,
            )
            .await?;
            let _ = send_request(&paths, &IpcRequest::RefreshTitle { session_id: sid }, true).await;
            println!("已解除标题锁定，恢复智能标题更新。");
            Ok(())
        }
        Commands::Refresh => {
            let sid = require_session_id(None)?;
            send_request(&paths, &IpcRequest::RefreshTitle { session_id: sid }, true).await?;
            println!("已触发后台刷新当前窗口标题。");
            Ok(())
        }
        Commands::Pause => {
            let sid = require_session_id(None)?;
            send_request(
                &paths,
                &IpcRequest::SetPaused {
                    session_id: sid,
                    paused: true,
                },
                true,
            )
            .await?;
            println!("已暂停当前窗口的内容采集与自动总结。");
            Ok(())
        }
        Commands::Resume => {
            let sid = require_session_id(None)?;
            send_request(
                &paths,
                &IpcRequest::SetPaused {
                    session_id: sid,
                    paused: false,
                },
                true,
            )
            .await?;
            println!("已恢复当前窗口的内容采集与自动总结。");
            Ok(())
        }
        Commands::Inspect { session } => {
            let sid = require_session_id(session)?;
            let resp =
                send_request(&paths, &IpcRequest::GetSnapshot { session_id: sid }, true).await?;
            if let IpcResponse::Snapshot {
                snapshot: Some(snap),
                live_screen,
            } = resp
            {
                if let Some(ref last) = snap.session.last_payload {
                    println!(
                        "=== 最近一次发送给 LLM 的增量记忆 Payload (已本地脱敏) ===\n{}",
                        last
                    );
                } else {
                    let preview =
                        llm::build_full_summary_payload(&snap, live_screen.as_deref(), None);
                    println!(
                        "=== 当前待发送的窗口摘要 Payload 预览 (已本地脱敏) ===\n{}",
                        preview
                    );
                }
            } else {
                println!("当前窗口暂无已记录的会话数据。");
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

async fn handle_auth_cmd(paths: &AppPaths, action: Option<AuthAction>) -> Result<()> {
    match action {
        None => tui::picker::run_auth_wizard(paths, None).await,
        Some(AuthAction::Login {
            provider,
            key_stdin,
            key,
            base_url,
            api,
        }) => {
            if !key_stdin && key.is_none() && base_url.is_none() {
                return tui::picker::run_auth_wizard(paths, provider.as_deref()).await;
            }
            let Some(raw_prov) = provider else {
                anyhow::bail!(
                    "使用 --key-stdin、--key 或 --base-url 时需指定服务商 ID，例如 `pass show llm/deepseek | tbrief auth login deepseek --key-stdin`"
                );
            };
            let resolved_key = if key_stdin {
                let mut stdin_buf = String::new();
                io::stdin()
                    .read_to_string(&mut stdin_buf)
                    .context("从标准输入读取 API Key 失败")?;
                let trimmed = stdin_buf.trim().to_owned();
                stdin_buf.clear();
                if trimmed.is_empty() {
                    anyhow::bail!("标准输入中的 API Key 不能为空");
                }
                Some(trimmed)
            } else {
                key
            };

            let prov_id = raw_prov.trim().to_ascii_lowercase();
            let mut cfg = Config::load_file_only(&paths.config_file)?;
            let mut auth = AuthStore::load(&paths.auth_file)?;

            if let Some(url) = base_url {
                let parsed_api = match api.trim().to_ascii_lowercase().as_str() {
                    "anthropic" | "anthropic-messages" => ProviderApi::Anthropic,
                    "openai" | "openai-compatible" => ProviderApi::OpenaiCompatible,
                    other => anyhow::bail!(
                        "不支持的协议 '{}'：支持 openai-compatible | anthropic",
                        other
                    ),
                };
                let entry =
                    cfg.providers
                        .entry(prov_id.clone())
                        .or_insert_with(|| CustomProviderConfig {
                            api: parsed_api,
                            ..CustomProviderConfig::default()
                        });
                entry.api = parsed_api;
                entry.base_url = url.trim().to_owned();
                cfg.save(&paths.config_file)?;
            }

            let Some(desc) = resolve_provider(&prov_id, &cfg.providers) else {
                anyhow::bail!(
                    "未知服务商 '{}'：内置服务商无需额外参数，自定义服务商请附带 `--base-url https://...`",
                    prov_id
                );
            };

            if let Some(mut k) = resolved_key {
                let trimmed = k.trim();
                if trimmed.is_empty() {
                    k.clear();
                    anyhow::bail!("API Key 不能为空");
                }
                auth.set_api_key(&desc.id, trimmed);
                k.clear();
                auth.save(&paths.auth_file)?;
                println!(
                    "✓ 已保存 {} ({}) 凭证至 {}",
                    desc.name,
                    desc.id,
                    paths.auth_file.display()
                );
            }

            // If explicit `cfg.llm.model` had missing credentials, switch to the newly connected provider
            if !cfg.llm.model.trim().is_empty() {
                if let Ok(client) = LlmClient::from_config(&cfg, &auth) {
                    if !client.is_summary_configured() {
                        if let Some(ref def_m) = desc.default_model {
                            cfg.llm.model = format!("{}/{def_m}", desc.id);
                            cfg.save(&paths.config_file)?;
                        }
                    }
                }
            }

            if paths.socket_file.exists() {
                let _ = send_request(paths, &IpcRequest::ReloadConfig, false).await;
            }
            if let Ok(client) = LlmClient::from_config(&cfg, &auth) {
                println!(
                    "  当前生效模型: 主模型 `{}` │ 标题模型 `{}`",
                    client.summary_target().full_spec(),
                    client.title_target().full_spec()
                );
            }
            Ok(())
        }
        Some(AuthAction::List) => {
            let cfg = Config::load(&paths.config_file)?;
            let auth = AuthStore::load(&paths.auth_file)?;
            let providers = resolve_all_providers(&cfg.providers);
            println!("凭证存储文件: {}", paths.auth_file.display());
            println!("\n服务商状态一览:");
            for p in providers {
                let (_, src) = resolve_provider_credential(&p, &auth, false);
                let status_str = match src {
                    CredentialSource::AuthFile => "✓ auth.json (已配置)".to_owned(),
                    CredentialSource::EnvVar(v) => format!("✓ 环境变量 (${v})"),
                    CredentialSource::LocalKeyless => format!("⚡ 本地免密 ({})", p.base_url),
                    CredentialSource::Missing {
                        suggested_env: Some(ev),
                    } => format!("○ 未配置 (支持 ${ev} 或 `tbrief auth login {}`)", p.id),
                    CredentialSource::Missing {
                        suggested_env: None,
                    } => format!("○ 未配置 (`tbrief auth login {}`)", p.id),
                };
                println!(
                    "  {:<14} {} {}",
                    p.id,
                    pad_display_width(&p.name, 24),
                    status_str
                );
            }
            Ok(())
        }
        Some(AuthAction::Logout { provider }) => {
            let mut auth = AuthStore::load(&paths.auth_file)?;
            if auth.remove(&provider) {
                auth.save(&paths.auth_file)?;
                if paths.socket_file.exists() {
                    let _ = send_request(paths, &IpcRequest::ReloadConfig, false).await;
                }
                println!("✓ 已移除服务商 '{}' 在 auth.json 中的密钥。", provider);
            } else {
                println!("服务商 '{}' 在 auth.json 中没有已保存的密钥。", provider);
            }
            Ok(())
        }
    }
}

async fn handle_model_cmd(
    paths: &AppPaths,
    spec: Option<String>,
    small: bool,
    clear_small: bool,
    list: bool,
) -> Result<()> {
    if clear_small {
        let mut cfg = Config::load_file_only(&paths.config_file)?;
        cfg.llm.small_model.clear();
        cfg.save(&paths.config_file)?;
        if paths.socket_file.exists() {
            let _ = send_request(paths, &IpcRequest::ReloadConfig, false).await;
        }
        println!("✓ 已清空独立轻量模型设置，窗口标题将自动跟随主模型。");
        if spec.is_none() && !list {
            return Ok(());
        }
    }

    if let Some(raw_spec) = spec {
        let mut cfg = Config::load_file_only(&paths.config_file)?;
        let auth = AuthStore::load(&paths.auth_file)?;
        let trimmed = raw_spec.trim().to_owned();
        if small {
            cfg.llm.small_model = trimmed.clone();
        } else {
            cfg.llm.model = trimmed.clone();
        }
        cfg.save(&paths.config_file)?;
        if paths.socket_file.exists() {
            let _ = send_request(paths, &IpcRequest::ReloadConfig, false).await;
        }
        let client = LlmClient::from_config(&cfg, &auth)?;
        let target = if small {
            client.title_target()
        } else {
            client.summary_target()
        };
        println!(
            "✓ 已更新{}为: {} (守护进程已同步生效)",
            if small {
                "轻量标题模型"
            } else {
                "主模型"
            },
            target.full_spec()
        );
        if !target.is_ready() {
            println!(
                "  ⚠ 提示: 服务商 '{}' 尚未配置凭证，可运行 `tbrief auth login {}` 绑定密钥。",
                target.provider_name, target.provider_id
            );
        }
        return Ok(());
    }

    // SAFETY: `STDOUT_FILENO` is a valid standard descriptor; `isatty` has no preconditions.
    let is_tty = unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1;
    if list || !is_tty {
        let cfg = Config::load(&paths.config_file)?;
        let auth = AuthStore::load(&paths.auth_file)?;
        let client = LlmClient::from_config(&cfg, &auth)?;
        let active_sum = client.summary_target().full_spec();
        let active_title = client.title_target().full_spec();

        println!(
            "当前生效模型: 主模型 `{}` ({}) │ 标题模型 `{}`",
            active_sum,
            client.summary_target().credential_source.badge(),
            active_title
        );

        let choices = collect_model_choices(&cfg.providers, &auth, true, true).await;
        println!("\n可选模型列表 (● 已就绪服务商):");
        for c in choices {
            let dot = if c.connected { "●" } else { "○" };
            let mut marks = Vec::new();
            if c.full_spec == active_sum {
                marks.push("主模型");
            }
            if c.full_spec == active_title && !cfg.llm.small_model.trim().is_empty() {
                marks.push("标题模型");
            }
            if c.from_live_api {
                marks.push("在线探测");
            }
            let suffix = if marks.is_empty() {
                String::new()
            } else {
                format!("  [{}]", marks.join(", "))
            };
            println!(
                "  {dot} {:<38} {}{suffix}",
                c.full_spec,
                pad_display_width(&c.provider_name, 22)
            );
        }
        return Ok(());
    }

    tui::picker::run_model_picker(paths, None).await
}

async fn handle_config_cmd(paths: &AppPaths, action: ConfigAction) -> Result<()> {
    match action {
        ConfigAction::Init { force } => {
            if paths.config_file.exists() && !force {
                println!(
                    "配置文件已存在: {} (使用 --force 可覆盖重置)",
                    paths.config_file.display()
                );
                return Ok(());
            }
            write_atomic_0600(
                &paths.config_file,
                Config::default_commented_toml().as_bytes(),
            )?;
            println!("已初始化配置文件: {}", paths.config_file.display());
            Ok(())
        }
        ConfigAction::Path => {
            println!("{}", paths.config_file.display());
            Ok(())
        }
        ConfigAction::Show => {
            let cfg = Config::load(&paths.config_file)?;
            let safe_cfg = cfg.redacted_for_display();
            println!("{}", toml::to_string_pretty(&safe_cfg)?);
            Ok(())
        }
        ConfigAction::Set { key, value } => {
            let mut cfg = Config::load(&paths.config_file)?;
            cfg.set_key(&key, &value)?;
            cfg.save(&paths.config_file)?;
            if paths.socket_file.exists() {
                let _ = send_request(paths, &IpcRequest::ReloadConfig, false).await;
            }
            println!("已更新配置 {} = {} (守护进程已同步生效)", key, value);
            Ok(())
        }
    }
}

async fn handle_status_cmd(paths: &AppPaths) -> Result<()> {
    let pong = send_request(paths, &IpcRequest::Ping, true).await?;
    if let IpcResponse::Pong {
        pid,
        version,
        capture_mode,
        llm_configured,
        config_generation,
        last_config_error,
    } = pong
    {
        let det = detect_current_terminal();
        let wrapped = std::env::var("TERMBRIEF_WRAPPED").as_deref() == Ok("1");
        let cfg = Config::load(&paths.config_file).unwrap_or_default();
        let auth = AuthStore::load(&paths.auth_file).unwrap_or_default();
        let llm_detail = match LlmClient::from_config(&cfg, &auth) {
            Ok(c) if llm_configured => format!(
                "已就绪 — 主模型 `{}` │ 标题 `{}` ({})",
                c.summary_target().full_spec(),
                c.title_target().full_spec(),
                c.summary_target().credential_source.badge()
            ),
            Ok(c) => format!(
                "未配置凭证 ({}) — 运行 `tbrief auth` 一键绑定",
                c.summary_target().provider_name
            ),
            Err(_) => "配置待修正 — 运行 `tbrief model` 选择模型".to_owned(),
        };
        println!(
            "tbriefd 守护进程 : 运行中 (PID {}, v{}, 配置热更 Gen #{})",
            pid, version, config_generation
        );
        println!(
            "采集模式         : {} (当前终端={}, 内置PTY包装={})",
            capture_mode, det.term_program, wrapped
        );
        println!("LLM 接口状态     : {llm_detail}");
        if let Some(err) = last_config_error {
            println!("最近配置告警     : ⚠ {} (已保留上一份有效配置)", err);
        }
        println!(
            "当前会话 ID      : {}",
            std::env::var("TERMBRIEF_SESSION_ID").unwrap_or_else(|_| "(未在集成 Shell 中)".into())
        );
        println!(
            "运行日志文件     : {} (使用 `tbrief logs -f` 实时查看)",
            paths.log_file.display()
        );
    }

    let list_resp = send_request(
        paths,
        &IpcRequest::ListSessions {
            max_age_secs: 86400,
        },
        true,
    )
    .await?;

    if let IpcResponse::Sessions { sessions } = list_resp {
        println!("\n活跃终端窗口 ({}):", sessions.len());
        for s in sessions {
            let flags = match (s.paused, &s.pinned_title) {
                (true, _) => " [已暂停]",
                (false, Some(p)) => &format!(" [已锁定: {}]", p),
                _ => "",
            };
            println!(
                "  {} {:<22} | {:<14} | {} | {}{}",
                s.l1.status.icon(),
                if s.l1.window_title.is_empty() {
                    "(等待生成标题)"
                } else {
                    &s.l1.window_title
                },
                s.session_id,
                s.cwd,
                s.l1.current_goal,
                flags
            );
        }
    }
    Ok(())
}

async fn handle_sum_cmd(
    paths: &AppPaths,
    all: bool,
    ask: Option<String>,
    session_override: Option<String>,
    export_path: Option<PathBuf>,
    force_local: bool,
) -> Result<()> {
    let cfg = Config::load(&paths.config_file)?;
    let auth = AuthStore::load(&paths.auth_file)?;
    let llm = LlmClient::from_config(&cfg, &auth)?;

    if all {
        let resp = send_request(
            paths,
            &IpcRequest::ListSessions {
                max_age_secs: 43200,
            },
            true,
        )
        .await?;
        let IpcResponse::Sessions { sessions } = resp else {
            anyhow::bail!("Unexpected daemon response");
        };
        if sessions.is_empty() {
            println!("当前暂无活跃的已记录终端窗口。");
            return Ok(());
        }

        if force_local || !llm.is_summary_configured() {
            let rendered = format_local_all_sessions(&sessions, !llm.is_summary_configured());
            print!("{}", rendered);
            if let Some(p) = export_path {
                fs::write(&p, &rendered)?;
                println!("\n已导出至 {}", p.display());
            }
            return Ok(());
        }

        let mut stdout = io::stdout();
        let full = llm
            .summarize_all_sessions(&sessions, |chunk| {
                let _ = stdout.write_all(chunk.as_bytes());
                let _ = stdout.flush();
            })
            .await?;
        println!();
        if let Some(p) = export_path {
            fs::write(&p, &full)?;
            println!("\n已导出至 {}", p.display());
        }
        return Ok(());
    }

    let sid = require_session_id(session_override)?;
    let resp = send_request(
        paths,
        &IpcRequest::GetSnapshot {
            session_id: sid.clone(),
        },
        true,
    )
    .await?;

    let IpcResponse::Snapshot {
        snapshot,
        live_screen,
    } = resp
    else {
        anyhow::bail!("Unexpected response fetching session snapshot");
    };

    let Some(snap) = snapshot else {
        println!(
            "当前窗口 ({}) 尚无记录的命令历史，先执行几条命令后再试吧。",
            sid
        );
        return Ok(());
    };

    if force_local || !llm.is_summary_configured() {
        let rendered =
            format_local_snapshot(&snap, live_screen.as_deref(), !llm.is_summary_configured());
        print!("{}", rendered);
        if let Some(p) = export_path {
            fs::write(&p, &rendered)?;
            println!("\n已导出至 {}", p.display());
        }
        return Ok(());
    }

    let mut stdout = io::stdout();
    let (full, _) = llm
        .stream_window_summary(&snap, live_screen.as_deref(), ask.as_deref(), |chunk| {
            let _ = stdout.write_all(chunk.as_bytes());
            let _ = stdout.flush();
        })
        .await?;
    println!();

    if let Some(p) = export_path {
        fs::write(&p, &full)?;
        println!("\n已导出脱敏总结至: {}", p.display());
    }

    Ok(())
}

fn format_local_snapshot(
    snap: &SessionSnapshot,
    live_screen: Option<&str>,
    missing_key: bool,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "## {} 当前窗口摘要: {}\n",
        snap.session.l1.status.icon(),
        if snap.session.l1.window_title.is_empty() {
            &snap.session.cwd
        } else {
            &snap.session.l1.window_title
        }
    ));
    if !snap.session.l1.current_goal.is_empty() {
        out.push_str(&format!(
            "- **当前目标**: {}\n",
            snap.session.l1.current_goal
        ));
    }
    out.push_str(&format!("- **工作目录**: `{}`\n", snap.session.cwd));
    if !snap.session.l1.open_errors.is_empty() {
        out.push_str(&format!(
            "- **待解决错误**: {}\n",
            snap.session.l1.open_errors.join("; ")
        ));
    }

    if !snap.l2_episodes.is_empty() {
        out.push_str("\n### 阶段时间线 (L2)\n");
        for ep in &snap.l2_episodes {
            out.push_str(&format!("- {} {}\n", ep.format_time_range(), ep.summary));
        }
    }

    if !snap.recent_l0.is_empty() {
        out.push_str("\n### 近期命令记录 (L0)\n");
        for ev in &snap.recent_l0 {
            let st = match ev.exit_code {
                Some(0) => "✓".to_string(),
                Some(c) => format!("✗({})", c),
                None => "⏳".to_string(),
            };
            out.push_str(&format!("- `{}` [{}]\n", ev.command, st));
        }
    }

    if live_screen.is_some_and(|s| !s.trim().is_empty()) {
        out.push_str("\n*(已捕获实时屏幕上下文)*\n");
    }

    if missing_key {
        out.push_str(
            "\n> 提示: 当前未配置大模型凭证，以上为本地增量记忆视图。运行 `tbrief auth` 绑定服务商后即可启用深度总结。\n",
        );
    }
    out
}

fn format_local_all_sessions(sessions: &[memory::SessionRecord], missing_key: bool) -> String {
    let mut out = String::from("## 活跃终端窗口总览\n");
    for s in sessions {
        out.push_str(&format!(
            "- {} **{}** (`{}` @ `{}`): {}\n",
            s.l1.status.icon(),
            if s.l1.window_title.is_empty() {
                "未命名窗口"
            } else {
                &s.l1.window_title
            },
            s.session_id,
            s.cwd,
            if s.l1.current_goal.is_empty() {
                "空闲"
            } else {
                &s.l1.current_goal
            }
        ));
    }
    if missing_key {
        out.push_str(
            "\n> 提示: 运行 `tbrief auth` 绑定服务商凭证后执行 `tbrief sum --all` 可生成跨窗口智能汇总分析。\n",
        );
    }
    out
}

fn require_session_id(override_id: Option<String>) -> Result<String> {
    if let Some(id) = override_id.filter(|s| !s.trim().is_empty()) {
        return Ok(id);
    }
    if let Ok(id) = std::env::var("TERMBRIEF_SESSION_ID") {
        if !id.trim().is_empty() {
            return Ok(id);
        }
    }
    anyhow::bail!(
        "未检测到 $TERMBRIEF_SESSION_ID。请确认已在 Shell 中启用 termbrief 插件，或使用 --session <ID> 指定目标窗口（可通过 `tbrief status` 查看所有活跃窗口 ID）。"
    )
}

async fn handle_logs_cmd(
    paths: &AppPaths,
    follow: bool,
    lines: usize,
    show_path: bool,
    clear: bool,
    set_level: Option<String>,
) -> Result<()> {
    if show_path {
        println!("{}", paths.log_file.display());
        return Ok(());
    }

    if let Some(lvl) = set_level {
        let mut cfg = Config::load(&paths.config_file)?;
        cfg.set_key("daemon.log_level", &lvl)?;
        cfg.save(&paths.config_file)?;
        if paths.socket_file.exists() {
            let _ = send_request(paths, &IpcRequest::ReloadConfig, false).await;
        }
        println!(
            "已将日志级别设为 '{}' 并热同步至 tbriefd (日志文件: {})",
            cfg.daemon.log_level,
            paths.log_file.display()
        );
        if !follow && !clear {
            return Ok(());
        }
    }

    if clear {
        if paths.log_file.exists() {
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&paths.log_file)?;
        }
        let backup = paths.log_file.with_extension("log.1");
        let _ = fs::remove_file(backup);
        println!("已清空日志文件: {}", paths.log_file.display());
        if !follow {
            return Ok(());
        }
    }

    let cfg = Config::load(&paths.config_file).unwrap_or_default();
    eprintln!(
        "=== termbrief 运行日志 ({}, level={}) ===",
        paths.log_file.display(),
        cfg.daemon.log_level
    );

    if !paths.log_file.exists() {
        if !follow {
            println!("(日志文件尚未生成，执行任意命令唤醒守护进程后将自动输出日志)");
            return Ok(());
        }
        paths.ensure_dirs()?;
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths.log_file);
    }

    let content = fs::read_to_string(&paths.log_file).unwrap_or_default();
    let all_lines: Vec<&str> = content.lines().collect();
    let start = all_lines.len().saturating_sub(lines);
    for l in &all_lines[start..] {
        println!("{}", l);
    }

    if !follow {
        return Ok(());
    }

    let mut pos = fs::metadata(&paths.log_file).map(|m| m.len()).unwrap_or(0);
    let mut stdout = io::stdout();

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                let Ok(meta) = fs::metadata(&paths.log_file) else {
                    continue;
                };
                if meta.len() < pos {
                    // Log file was rotated or truncated
                    pos = 0;
                }
                if meta.len() > pos {
                    if let Ok(mut f) = fs::File::open(&paths.log_file) {
                        use std::io::{Seek, SeekFrom};
                        if f.seek(SeekFrom::Start(pos)).is_ok() {
                            let mut buf = Vec::new();
                            if let Ok(n) = f.read_to_end(&mut buf) {
                                pos += n as u64;
                                let _ = stdout.write_all(&buf);
                                let _ = stdout.flush();
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}
