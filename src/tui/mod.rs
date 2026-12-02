pub mod state;
pub mod ui;

use crate::config::{AppPaths, Config};
use crate::ipc::{send_request, IpcRequest, IpcResponse};
use crate::llm::LlmClient;
use crate::tui::state::{
    backspace_at, delete_at, insert_char_at, ActiveTab, DaemonStatusInfo, ModalState, ProbeStatus,
    RedactionListKind, RedactionPane, TextTarget, TuiState, DEFAULT_SANDBOX_SAMPLE,
};
use anyhow::{Context, Result};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io;
use std::time::{Duration, Instant};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

struct TerminalRestoreGuard;

impl TerminalRestoreGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("Failed to enable terminal raw mode")?;
        execute!(io::stdout(), EnterAlternateScreen).context("Failed to enter alternate screen")?;
        Ok(Self)
    }
}

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

enum AsyncUiEvent {
    DaemonStatus(DaemonStatusInfo),
    ProbeDone(Result<u64, String>),
}

pub async fn run_config_tui(paths: &AppPaths) -> Result<()> {
    // SAFETY: `STDOUT_FILENO` is a valid standard descriptor; `isatty` has no preconditions.
    if unsafe { libc::isatty(libc::STDOUT_FILENO) } != 1 {
        anyhow::bail!("`tbrief config` TUI 需要在交互式终端 (TTY) 中运行；非交互环境请使用 `tbrief config show` 或 `tbrief config set <key> <val>`。");
    }

    // Install panic hook so terminal state is always restored cleanly
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        prev_hook(info);
    }));

    let initial_cfg = Config::load_file_only(&paths.config_file)?;
    let mut app = TuiState::new(paths.config_file.clone(), initial_cfg);

    let _guard = TerminalRestoreGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let (tx, mut rx) = mpsc::unbounded_channel::<AsyncUiEvent>();

    // Initial daemon status check (without auto-spawning if offline)
    spawn_daemon_probe(paths.clone(), tx.clone());
    let mut last_daemon_poll = Instant::now();

    while !app.should_quit {
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AsyncUiEvent::DaemonStatus(info) => app.daemon = info,
                AsyncUiEvent::ProbeDone(Ok(ms)) => app.probe = ProbeStatus::Success(ms),
                AsyncUiEvent::ProbeDone(Err(e)) => app.probe = ProbeStatus::Failed(e),
            }
        }

        if last_daemon_poll.elapsed() >= Duration::from_secs(2) {
            last_daemon_poll = Instant::now();
            spawn_daemon_probe(paths.clone(), tx.clone());
        }

        terminal.draw(|f| ui::draw(f, &app))?;

        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                handle_key_event(&mut app, paths, &tx, key).await;
            }
        }
    }

    Ok(())
}

fn spawn_daemon_probe(paths: AppPaths, tx: mpsc::UnboundedSender<AsyncUiEvent>) {
    tokio::spawn(async move {
        if !paths.socket_file.exists() || UnixStream::connect(&paths.socket_file).await.is_err() {
            let _ = tx.send(AsyncUiEvent::DaemonStatus(DaemonStatusInfo {
                online: false,
                pid: None,
                config_generation: 0,
                last_config_error: None,
            }));
            return;
        }
        if let Ok(IpcResponse::Pong {
            pid,
            config_generation,
            last_config_error,
            ..
        }) = send_request(&paths, &IpcRequest::Ping, false).await
        {
            let _ = tx.send(AsyncUiEvent::DaemonStatus(DaemonStatusInfo {
                online: true,
                pid: Some(pid),
                config_generation,
                last_config_error,
            }));
        }
    });
}

async fn save_and_sync(app: &mut TuiState, paths: &AppPaths) -> bool {
    if let Err(e) = app.draft.save_preserving_comments(&app.config_path) {
        app.status_banner = Some((format!("保存失败: {}", e), true));
        return false;
    }
    app.saved = app.draft.clone();

    // If daemon is online, explicitly notify it for immediate feedback (in addition to file watcher)
    if paths.socket_file.exists() && UnixStream::connect(&paths.socket_file).await.is_ok() {
        match send_request(paths, &IpcRequest::ReloadConfig, false).await {
            Ok(IpcResponse::Ack) => {
                if let Ok(IpcResponse::Pong {
                    pid,
                    config_generation,
                    last_config_error,
                    ..
                }) = send_request(paths, &IpcRequest::Ping, false).await
                {
                    app.daemon = DaemonStatusInfo {
                        online: true,
                        pid: Some(pid),
                        config_generation,
                        last_config_error,
                    };
                }
                app.status_banner = Some((
                    format!(
                        "配置已保存并实时热同步至 tbriefd (Gen #{})",
                        app.daemon.config_generation
                    ),
                    false,
                ));
            }
            Ok(IpcResponse::Error { message }) => {
                app.status_banner = Some((format!("守护进程热加载报错: {}", message), true));
                return false;
            }
            _ => {
                app.status_banner = Some(("配置已保存 (守护进程将自动热加载)".into(), false));
            }
        }
    } else {
        app.status_banner = Some((format!("配置已保存至 {}", app.config_path.display()), false));
    }
    true
}

async fn handle_key_event(
    app: &mut TuiState,
    paths: &AppPaths,
    tx: &mpsc::UnboundedSender<AsyncUiEvent>,
    key: KeyEvent,
) {
    // Ctrl+C exits immediately (or closes modal)
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    // Handle active modal first
    if !matches!(app.modal, ModalState::None) {
        handle_modal_key(app, paths, key).await;
        return;
    }

    // Global Ctrl+S save shortcut
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
        save_and_sync(app, paths).await;
        return;
    }

    // Global quit shortcut
    if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
        if app.is_dirty() {
            app.modal = ModalState::ConfirmQuit;
        } else {
            app.should_quit = true;
        }
        return;
    }

    // Global tab switching (`1`..=`5`, `Tab`, `BackTab`)
    match key.code {
        KeyCode::Tab => {
            app.tab = app.tab.next();
            return;
        }
        KeyCode::BackTab => {
            app.tab = app.tab.prev();
            return;
        }
        KeyCode::Char('1') => {
            app.tab = ActiveTab::Llm;
            return;
        }
        KeyCode::Char('2') => {
            app.tab = ActiveTab::Capture;
            return;
        }
        KeyCode::Char('3') => {
            app.tab = ActiveTab::Title;
            return;
        }
        KeyCode::Char('4') => {
            app.tab = ActiveTab::Redaction;
            return;
        }
        KeyCode::Char('5') => {
            app.tab = ActiveTab::Sandbox;
            return;
        }
        _ => {}
    }

    match app.tab {
        ActiveTab::Llm => handle_llm_tab_key(app, tx, key),
        ActiveTab::Capture => handle_capture_tab_key(app, key),
        ActiveTab::Title => handle_title_tab_key(app, key),
        ActiveTab::Redaction => handle_redaction_tab_key(app, key),
        ActiveTab::Sandbox => handle_sandbox_tab_key(app, key),
    }
}

async fn handle_modal_key(app: &mut TuiState, paths: &AppPaths, key: KeyEvent) {
    match &mut app.modal {
        ModalState::ConfirmQuit => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                if save_and_sync(app, paths).await {
                    app.should_quit = true;
                } else {
                    app.modal = ModalState::None;
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                app.should_quit = true;
            }
            KeyCode::Esc => {
                app.modal = ModalState::None;
            }
            _ => {}
        },
        ModalState::EditText {
            buf,
            cursor,
            secret,
            reveal_secret,
            error,
            ..
        } => {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.code == KeyCode::Char('r')
                && *secret
            {
                *reveal_secret = !*reveal_secret;
                return;
            }
            match key.code {
                KeyCode::Esc => app.modal = ModalState::None,
                KeyCode::Enter => {
                    app.commit_text_modal();
                }
                KeyCode::Left => {
                    *cursor = cursor.saturating_sub(1);
                }
                KeyCode::Right => {
                    let len = buf.chars().count();
                    if *cursor < len {
                        *cursor += 1;
                    }
                }
                KeyCode::Home => *cursor = 0,
                KeyCode::End => *cursor = buf.chars().count(),
                KeyCode::Backspace => {
                    *error = None;
                    backspace_at(buf, cursor);
                }
                KeyCode::Delete => {
                    *error = None;
                    delete_at(buf, *cursor);
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    *error = None;
                    insert_char_at(buf, cursor, c);
                }
                _ => {}
            }
        }
        ModalState::EditCustomRule {
            field,
            name,
            pattern,
            placeholder,
            error,
            ..
        } => match key.code {
            KeyCode::Esc => app.modal = ModalState::None,
            KeyCode::Tab | KeyCode::Down => *field = (*field + 1) % 3,
            KeyCode::BackTab | KeyCode::Up => *field = (*field + 2) % 3,
            KeyCode::Enter => {
                app.commit_custom_rule_modal();
            }
            KeyCode::Backspace => {
                *error = None;
                let target_str = match *field {
                    0 => name,
                    1 => pattern,
                    _ => placeholder,
                };
                target_str.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                *error = None;
                let target_str = match *field {
                    0 => name,
                    1 => pattern,
                    _ => placeholder,
                };
                target_str.push(c);
            }
            _ => {}
        },
        ModalState::None => {}
    }
}

fn handle_llm_tab_key(app: &mut TuiState, tx: &mpsc::UnboundedSender<AsyncUiEvent>, key: KeyEvent) {
    const COUNT: usize = 10;
    match key.code {
        KeyCode::Down | KeyCode::Char('j') => app.llm_idx = (app.llm_idx + 1) % COUNT,
        KeyCode::Up | KeyCode::Char('k') => app.llm_idx = (app.llm_idx + COUNT - 1) % COUNT,
        KeyCode::Char('t') => {
            app.probe = ProbeStatus::Testing;
            let draft_llm = app.draft.llm.clone();
            let tx_clone = tx.clone();
            tokio::spawn(async move {
                let res = match LlmClient::new(draft_llm) {
                    Ok(client) => client.probe_connection().await.map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                };
                let _ = tx_clone.send(AsyncUiEvent::ProbeDone(res));
            });
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
            let forward = key.code != KeyCode::Left;
            match app.llm_idx {
                0 => app.cycle_preset(forward),
                6 => app.draft.llm.disable_title_thinking = !app.draft.llm.disable_title_thinking,
                7 => {
                    app.draft.llm.language = if app.draft.llm.language == "zh-CN" {
                        "en".into()
                    } else {
                        "zh-CN".into()
                    };
                }
                8 => {
                    let delta = if forward { 0.1 } else { -0.1 };
                    app.draft.llm.temperature = ((app.draft.llm.temperature + delta) * 10.0)
                        .round()
                        .clamp(0.0, 20.0)
                        / 10.0;
                }
                9 => {
                    if forward {
                        app.draft.llm.timeout_secs = (app.draft.llm.timeout_secs + 5).min(300);
                    } else {
                        app.draft.llm.timeout_secs =
                            app.draft.llm.timeout_secs.saturating_sub(5).max(5);
                    }
                }
                _ => {}
            }
        }
        KeyCode::Enter => match app.llm_idx {
            0 => app.cycle_preset(true),
            1 => {
                let cur = app.draft.llm.base_url.clone();
                app.open_text_modal("接口地址 (base_url)", &cur, false, TextTarget::BaseUrl);
            }
            2 => {
                let cur = app.draft.llm.api_key_env.clone();
                app.open_text_modal(
                    "密钥环境变量名 (api_key_env)",
                    &cur,
                    false,
                    TextTarget::ApiKeyEnv,
                );
            }
            3 => {
                let cur = app.draft.llm.api_key.clone();
                app.open_text_modal("直填 API Key", &cur, true, TextTarget::ApiKeyDirect);
            }
            4 => {
                let cur = app.draft.llm.title_model.clone();
                app.open_text_modal(
                    "标题模型 (title_model)",
                    &cur,
                    false,
                    TextTarget::TitleModel,
                );
            }
            5 => {
                let cur = app.draft.llm.summary_model.clone();
                app.open_text_modal(
                    "总结模型 (留空则复用标题模型)",
                    &cur,
                    false,
                    TextTarget::SummaryModel,
                );
            }
            6 => app.draft.llm.disable_title_thinking = !app.draft.llm.disable_title_thinking,
            7 => {
                app.draft.llm.language = if app.draft.llm.language == "zh-CN" {
                    "en".into()
                } else {
                    "zh-CN".into()
                };
            }
            8 => {
                let cur = format!("{:.2}", app.draft.llm.temperature);
                app.open_text_modal("采样温度 (0.0 ~ 2.0)", &cur, false, TextTarget::Temperature);
            }
            9 => {
                let cur = app.draft.llm.timeout_secs.to_string();
                app.open_text_modal("请求超时秒数", &cur, false, TextTarget::TimeoutSecs);
            }
            _ => {}
        },
        _ => {}
    }
}

fn handle_capture_tab_key(app: &mut TuiState, key: KeyEvent) {
    const COUNT: usize = 15;
    match key.code {
        KeyCode::Down | KeyCode::Char('j') => app.capture_idx = (app.capture_idx + 1) % COUNT,
        KeyCode::Up | KeyCode::Char('k') => {
            app.capture_idx = (app.capture_idx + COUNT - 1) % COUNT;
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') | KeyCode::Enter => {
            let fwd = key.code != KeyCode::Left;
            match app.capture_idx {
                0 => {
                    app.draft.capture.mode = if fwd {
                        app.draft.capture.mode.next()
                    } else {
                        app.draft.capture.mode.prev()
                    };
                }
                1 => step_usize(&mut app.draft.capture.max_lines_per_cmd, 10, 20, 300, fwd),
                2 => step_u64(
                    &mut app.draft.capture.poll_running_interval_secs,
                    5,
                    0,
                    120,
                    fwd,
                ),
                3 => step_u64(
                    &mut app.draft.capture.poll_max_interval_secs,
                    30,
                    30,
                    3600,
                    fwd,
                ),
                4 => app.draft.capture.skip_unchanged_poll = !app.draft.capture.skip_unchanged_poll,
                5 => step_u64(&mut app.draft.trigger.debounce_secs, 1, 1, 30, fwd),
                6 => app.draft.trigger.immediate_on_error = !app.draft.trigger.immediate_on_error,
                7 => {
                    app.draft.trigger.immediate_on_repo_change =
                        !app.draft.trigger.immediate_on_repo_change;
                }
                8 => {
                    app.draft.trigger.skip_trivial_commands =
                        !app.draft.trigger.skip_trivial_commands;
                }
                9 => step_usize(&mut app.draft.memory.max_l0_events, 5, 10, 100, fwd),
                10 => step_usize(&mut app.draft.memory.max_l2_episodes, 10, 10, 200, fwd),
                11 => step_u64(&mut app.draft.memory.retention_days, 1, 0, 365, fwd),
                12 => step_u64(&mut app.draft.daemon.idle_exit_secs, 600, 0, 86400, fwd),
                13 => {
                    const LEVELS: [&str; 5] = ["error", "warn", "info", "debug", "trace"];
                    let cur = app.draft.daemon.log_level.to_ascii_lowercase();
                    let pos = LEVELS.iter().position(|&l| l == cur).unwrap_or(2);
                    let next = if fwd {
                        (pos + 1) % LEVELS.len()
                    } else {
                        (pos + LEVELS.len() - 1) % LEVELS.len()
                    };
                    app.draft.daemon.log_level = LEVELS[next].to_string();
                }
                14 => step_u64(&mut app.draft.daemon.max_log_size_mb, 5, 1, 200, fwd),
                _ => {}
            }
        }
        _ => {}
    }
}

fn handle_title_tab_key(app: &mut TuiState, key: KeyEvent) {
    const COUNT: usize = 6;
    match key.code {
        KeyCode::Down | KeyCode::Char('j') => app.title_idx = (app.title_idx + 1) % COUNT,
        KeyCode::Up | KeyCode::Char('k') => app.title_idx = (app.title_idx + COUNT - 1) % COUNT,
        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
            let fwd = key.code != KeyCode::Left;
            match app.title_idx {
                0 => app.draft.title.enabled = !app.draft.title.enabled,
                1 => app.draft.title.show_status_icon = !app.draft.title.show_status_icon,
                2 => step_usize(&mut app.draft.title.max_width, 2, 10, 80, fwd),
                4 => app.draft.title.tmux_target = app.draft.title.tmux_target.next(),
                5 => app.draft.title.tmux_multi_pane = app.draft.title.tmux_multi_pane.toggle(),
                _ => {}
            }
        }
        KeyCode::Enter => match app.title_idx {
            0 => app.draft.title.enabled = !app.draft.title.enabled,
            1 => app.draft.title.show_status_icon = !app.draft.title.show_status_icon,
            2 => step_usize(&mut app.draft.title.max_width, 2, 10, 80, true),
            3 => {
                let cur = app.draft.title.template.clone();
                app.open_text_modal(
                    "标题模板 (template)",
                    &cur,
                    false,
                    TextTarget::TitleTemplate,
                );
            }
            4 => app.draft.title.tmux_target = app.draft.title.tmux_target.next(),
            5 => app.draft.title.tmux_multi_pane = app.draft.title.tmux_multi_pane.toggle(),
            _ => {}
        },
        _ => {}
    }
}

fn handle_redaction_tab_key(app: &mut TuiState, key: KeyEvent) {
    // Switch between left switches pane & right rules list pane
    if matches!(key.code, KeyCode::Char('h')) {
        app.redaction_pane = RedactionPane::Switches;
        return;
    }
    if matches!(key.code, KeyCode::Char('l')) {
        app.redaction_pane = RedactionPane::Lists;
        app.clamp_list_idx();
        return;
    }
    if key.code == KeyCode::Char(']') {
        app.redaction_list_kind = app.redaction_list_kind.next();
        app.clamp_list_idx();
        return;
    }
    if key.code == KeyCode::Char('[') {
        app.redaction_list_kind = app.redaction_list_kind.prev();
        app.clamp_list_idx();
        return;
    }

    match app.redaction_pane {
        RedactionPane::Switches => {
            const COUNT: usize = 13;
            match key.code {
                KeyCode::Down | KeyCode::Char('j') => {
                    app.redaction_switch_idx = (app.redaction_switch_idx + 1) % COUNT;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    app.redaction_switch_idx = (app.redaction_switch_idx + COUNT - 1) % COUNT;
                }
                KeyCode::Right if app.redaction_switch_idx < 11 => {
                    app.redaction_pane = RedactionPane::Lists;
                    app.clamp_list_idx();
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') | KeyCode::Enter => {
                    let fwd = key.code != KeyCode::Left;
                    let r = &mut app.draft.redaction;
                    match app.redaction_switch_idx {
                        0 => r.enabled = !r.enabled,
                        1 => r.consistent_placeholders = !r.consistent_placeholders,
                        2 => r.redact_api_keys = !r.redact_api_keys,
                        3 => r.redact_cli_secrets = !r.redact_cli_secrets,
                        4 => r.redact_env_values = !r.redact_env_values,
                        5 => r.redact_high_entropy = !r.redact_high_entropy,
                        6 => r.redact_ips = !r.redact_ips,
                        7 => r.redact_private_ips_only = !r.redact_private_ips_only,
                        8 => r.redact_emails = !r.redact_emails,
                        9 => r.redact_home_dir = !r.redact_home_dir,
                        10 => r.ignore_leading_space = !r.ignore_leading_space,
                        11 => step_usize(&mut r.entropy_min_len, 2, 12, 64, fwd),
                        12 => {
                            if key.code == KeyCode::Enter {
                                let cur = format!("{:.2}", r.entropy_threshold);
                                app.open_text_modal(
                                    "香农信息熵阈值 (2.0 ~ 6.5)",
                                    &cur,
                                    false,
                                    TextTarget::EntropyThreshold,
                                );
                            } else {
                                let delta = if fwd { 0.1 } else { -0.1 };
                                r.entropy_threshold = ((r.entropy_threshold + delta) * 10.0)
                                    .round()
                                    .clamp(20.0, 65.0)
                                    / 10.0;
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        RedactionPane::Lists => {
            let len = app.list_len(app.redaction_list_kind);
            match key.code {
                KeyCode::Left => app.redaction_pane = RedactionPane::Switches,
                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                    app.redaction_list_idx = (app.redaction_list_idx + 1) % len;
                }
                KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                    app.redaction_list_idx = (app.redaction_list_idx + len - 1) % len;
                }
                KeyCode::Char('a') => match app.redaction_list_kind {
                    RedactionListKind::CustomRules => {
                        app.modal = ModalState::EditCustomRule {
                            index: None,
                            field: 0,
                            name: String::new(),
                            pattern: String::new(),
                            placeholder: String::new(),
                            error: None,
                        };
                    }
                    kind => {
                        app.open_text_modal(
                            kind.label(),
                            "",
                            false,
                            TextTarget::ListSingleItem { kind, index: None },
                        );
                    }
                },
                KeyCode::Enter | KeyCode::Char('e') if len > 0 => {
                    let idx = app.redaction_list_idx;
                    match app.redaction_list_kind {
                        RedactionListKind::CustomRules => {
                            let r = &app.draft.redaction.custom_rules[idx];
                            app.modal = ModalState::EditCustomRule {
                                index: Some(idx),
                                field: 0,
                                name: r.name.clone(),
                                pattern: r.pattern.clone(),
                                placeholder: r.placeholder.clone().unwrap_or_default(),
                                error: None,
                            };
                        }
                        RedactionListKind::AllowPatterns => {
                            let cur = app.draft.redaction.allow_patterns[idx].clone();
                            app.open_text_modal(
                                "白名单正则",
                                &cur,
                                false,
                                TextTarget::ListSingleItem {
                                    kind: RedactionListKind::AllowPatterns,
                                    index: Some(idx),
                                },
                            );
                        }
                        RedactionListKind::IgnoredCommands => {
                            let cur = app.draft.redaction.ignored_commands[idx].clone();
                            app.open_text_modal(
                                "零采集命令通配",
                                &cur,
                                false,
                                TextTarget::ListSingleItem {
                                    kind: RedactionListKind::IgnoredCommands,
                                    index: Some(idx),
                                },
                            );
                        }
                        RedactionListKind::IgnoredDirs => {
                            let cur = app.draft.redaction.ignored_dirs[idx].clone();
                            app.open_text_modal(
                                "零采集目录",
                                &cur,
                                false,
                                TextTarget::ListSingleItem {
                                    kind: RedactionListKind::IgnoredDirs,
                                    index: Some(idx),
                                },
                            );
                        }
                    }
                }
                KeyCode::Char('d') | KeyCode::Delete if len > 0 => {
                    let idx = app.redaction_list_idx;
                    match app.redaction_list_kind {
                        RedactionListKind::CustomRules => {
                            app.draft.redaction.custom_rules.remove(idx);
                        }
                        RedactionListKind::AllowPatterns => {
                            app.draft.redaction.allow_patterns.remove(idx);
                        }
                        RedactionListKind::IgnoredCommands => {
                            app.draft.redaction.ignored_commands.remove(idx);
                        }
                        RedactionListKind::IgnoredDirs => {
                            app.draft.redaction.ignored_dirs.remove(idx);
                        }
                    }
                    app.clamp_list_idx();
                }
                _ => {}
            }
        }
    }
}

fn handle_sandbox_tab_key(app: &mut TuiState, key: KeyEvent) {
    match key.code {
        KeyCode::Enter | KeyCode::Char('i') => {
            let cur = app.sandbox_input.clone();
            app.open_text_modal("脱敏沙盒测试文本", &cur, false, TextTarget::SandboxSample);
        }
        KeyCode::Char('r') => {
            app.sandbox_input = DEFAULT_SANDBOX_SAMPLE.to_string();
        }
        _ => {}
    }
}

fn step_usize(val: &mut usize, step: usize, min: usize, max: usize, forward: bool) {
    if forward {
        *val = (*val + step).min(max);
    } else {
        *val = val.saturating_sub(step).max(min);
    }
}

fn step_u64(val: &mut u64, step: u64, min: u64, max: u64, forward: bool) {
    if forward {
        *val = (*val + step).min(max);
    } else {
        *val = val.saturating_sub(step).max(min);
    }
}
