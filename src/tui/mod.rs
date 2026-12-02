pub mod picker;
pub mod state;
pub mod ui;

use crate::auth::AuthStore;
use crate::config::{AppPaths, Config};
use crate::ipc::{send_request, IpcRequest, IpcResponse};
use crate::llm::providers::{
    fetch_provider_models, resolve_provider, CustomProviderConfig, ModelChoice, ModelSpec,
    ProviderApi,
};
use crate::llm::LlmClient;
use crate::tui::state::{
    backspace_at, delete_at, insert_char_at, load_live_model_choices_for_tui, ActiveTab,
    DaemonStatusInfo, ModalState, ProbeStatus, RedactionListKind, RedactionPane, TextTarget,
    TuiState, DEFAULT_SANDBOX_SAMPLE,
};
use anyhow::{Context, Result};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::collections::BTreeMap;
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
    ProbeDone(Result<(u64, String), String>),
    ModelsLoaded(Vec<ModelChoice>),
}

pub async fn run_config_tui(paths: &AppPaths) -> Result<()> {
    // SAFETY: `STDOUT_FILENO` is a valid standard descriptor; `isatty` has no preconditions.
    if unsafe { libc::isatty(libc::STDOUT_FILENO) } != 1 {
        anyhow::bail!("`tbrief config` TUI 需要在交互式终端 (TTY) 中运行；非交互环境请使用 `tbrief config show`、`tbrief auth` 或 `tbrief model <provider/model>`。");
    }

    // Install panic hook so terminal state is always restored cleanly
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        prev_hook(info);
    }));

    let initial_cfg = Config::load_file_only(&paths.config_file)?;
    let initial_auth = AuthStore::load(&paths.auth_file)?;
    let mut app = TuiState::with_auth(
        paths.config_file.clone(),
        paths.auth_file.clone(),
        initial_cfg,
        initial_auth,
    );

    let _guard = TerminalRestoreGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let (tx, mut rx) = mpsc::unbounded_channel::<AsyncUiEvent>();

    // Initial daemon status check & background live `/models` discovery
    spawn_daemon_probe(paths.clone(), tx.clone());
    spawn_model_discovery(&mut app, &tx);
    let mut last_daemon_poll = Instant::now();

    while !app.should_quit {
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AsyncUiEvent::DaemonStatus(info) => app.daemon = info,
                AsyncUiEvent::ProbeDone(Ok((ms, spec))) => {
                    app.probe = ProbeStatus::Success { ms, spec };
                }
                AsyncUiEvent::ProbeDone(Err(e)) => app.probe = ProbeStatus::Failed(e),
                AsyncUiEvent::ModelsLoaded(choices) => {
                    app.model_choices = choices;
                    app.syncing_models = false;
                }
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

fn spawn_model_discovery(app: &mut TuiState, tx: &mpsc::UnboundedSender<AsyncUiEvent>) {
    app.syncing_models = true;
    let cfg_clone = app.draft.clone();
    let auth_clone = app.auth.clone();
    let tx_clone = tx.clone();
    tokio::spawn(async move {
        let choices = load_live_model_choices_for_tui(cfg_clone, auth_clone).await;
        let _ = tx_clone.send(AsyncUiEvent::ModelsLoaded(choices));
    });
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

async fn notify_daemon_only(app: &mut TuiState, paths: &AppPaths) {
    if paths.socket_file.exists() && UnixStream::connect(&paths.socket_file).await.is_ok() {
        let _ = send_request(paths, &IpcRequest::ReloadConfig, false).await;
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
    }
}

async fn save_and_sync(app: &mut TuiState, paths: &AppPaths) -> bool {
    if let Err(e) = app.draft.save_preserving_comments(&app.config_path) {
        app.status_banner = Some((format!("保存失败: {e}"), true));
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
                app.status_banner = Some((format!("守护进程热加载报错: {message}"), true));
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
        handle_modal_key(app, paths, tx, key).await;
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

async fn handle_modal_key(
    app: &mut TuiState,
    paths: &AppPaths,
    tx: &mpsc::UnboundedSender<AsyncUiEvent>,
    key: KeyEvent,
) {
    match app.modal.clone() {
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
        ModalState::EditText { .. } => {
            if let ModalState::EditText {
                ref mut buf,
                ref mut cursor,
                ref mut error,
                ..
            } = app.modal
            {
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
        }
        ModalState::ConnectProvider {
            mut search,
            mut cursor,
            mut selected,
        } => {
            let providers = app.all_providers();
            let filtered = app.filtered_provider_indices(&search);
            let total = filtered.len() + 1;

            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.code == KeyCode::Char('d')
                && selected < filtered.len()
            {
                let prov = &providers[filtered[selected]];
                if app.auth.remove(&prov.id) {
                    if let Err(e) = app.auth.save(&app.auth_path) {
                        app.status_banner = Some((format!("更新 auth.json 失败: {e}"), true));
                    } else {
                        app.refresh_static_choices();
                        spawn_model_discovery(app, tx);
                        notify_daemon_only(app, paths).await;
                        app.status_banner =
                            Some((format!("✓ 已从 auth.json 移除 {} 密钥", prov.name), false));
                    }
                }
                return;
            }

            match key.code {
                KeyCode::Esc => {
                    app.modal = ModalState::None;
                }
                KeyCode::Down => {
                    selected = (selected + 1) % total;
                    app.modal = ModalState::ConnectProvider {
                        search,
                        cursor,
                        selected,
                    };
                }
                KeyCode::Up => {
                    selected = (selected + total - 1) % total;
                    app.modal = ModalState::ConnectProvider {
                        search,
                        cursor,
                        selected,
                    };
                }
                KeyCode::Enter => {
                    if selected < filtered.len() {
                        let prov = providers[filtered[selected]].clone();
                        if prov.keyless_local {
                            let discovered =
                                fetch_provider_models(&prov, None, Duration::from_millis(600))
                                    .await
                                    .ok()
                                    .filter(|m| !m.is_empty());
                            let def_m = discovered
                                .and_then(|v| v.into_iter().next())
                                .or_else(|| prov.default_model.clone())
                                .unwrap_or_else(|| "local-model".to_owned());
                            app.draft.llm.model = format!("{}/{def_m}", prov.id);
                            app.probe = ProbeStatus::Idle;
                            spawn_model_discovery(app, tx);
                            app.status_banner = Some((
                                format!(
                                    "已选用本地服务商 {} -> {} (按 Ctrl+S 保存生效)",
                                    prov.name, app.draft.llm.model
                                ),
                                false,
                            ));
                            app.modal = ModalState::None;
                        } else {
                            let has_existing = app.auth.has_api_key(&prov.id);
                            app.modal = ModalState::EnterProviderKey {
                                provider: prov,
                                has_existing,
                                buf: String::new(),
                                cursor: 0,
                                reveal: false,
                                error: None,
                            };
                        }
                    } else {
                        app.modal = ModalState::AddCustomProvider {
                            field: 0,
                            id: String::new(),
                            name: String::new(),
                            api: ProviderApi::OpenaiCompatible,
                            base_url: String::new(),
                            key: String::new(),
                            reveal: false,
                            error: None,
                        };
                    }
                }
                KeyCode::Left => {
                    cursor = cursor.saturating_sub(1);
                    app.modal = ModalState::ConnectProvider {
                        search,
                        cursor,
                        selected,
                    };
                }
                KeyCode::Right => {
                    let len = search.chars().count();
                    if cursor < len {
                        cursor += 1;
                    }
                    app.modal = ModalState::ConnectProvider {
                        search,
                        cursor,
                        selected,
                    };
                }
                KeyCode::Backspace => {
                    backspace_at(&mut search, &mut cursor);
                    app.modal = ModalState::ConnectProvider {
                        search,
                        cursor,
                        selected: 0,
                    };
                }
                KeyCode::Delete => {
                    delete_at(&mut search, cursor);
                    app.modal = ModalState::ConnectProvider {
                        search,
                        cursor,
                        selected: 0,
                    };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    insert_char_at(&mut search, &mut cursor, c);
                    app.modal = ModalState::ConnectProvider {
                        search,
                        cursor,
                        selected: 0,
                    };
                }
                _ => {}
            }
        }
        ModalState::EnterProviderKey {
            provider,
            has_existing,
            mut buf,
            mut cursor,
            mut reveal,
            ..
        } => {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r') {
                if !buf.is_empty() {
                    reveal = !reveal;
                } else {
                    reveal = false;
                }
                app.modal = ModalState::EnterProviderKey {
                    provider,
                    has_existing,
                    buf,
                    cursor,
                    reveal,
                    error: None,
                };
                return;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.code == KeyCode::Char('d')
                && has_existing
            {
                buf.clear();
                if app.auth.remove(&provider.id) {
                    if let Err(e) = app.auth.save(&app.auth_path) {
                        app.status_banner = Some((format!("更新 auth.json 失败: {e}"), true));
                    } else {
                        app.refresh_static_choices();
                        spawn_model_discovery(app, tx);
                        notify_daemon_only(app, paths).await;
                        app.status_banner = Some((
                            format!("✓ 已从 auth.json 移除 {} 密钥", provider.name),
                            false,
                        ));
                    }
                }
                app.modal = ModalState::ConnectProvider {
                    search: String::new(),
                    cursor: 0,
                    selected: 0,
                };
                return;
            }
            match key.code {
                KeyCode::Esc => {
                    buf.clear();
                    app.modal = ModalState::ConnectProvider {
                        search: String::new(),
                        cursor: 0,
                        selected: 0,
                    };
                }
                KeyCode::Enter => {
                    let mut trimmed = buf.trim().to_owned();
                    if trimmed.is_empty() {
                        let msg = if has_existing {
                            "请输入新 API Key 覆盖保存（按 Esc 保留原密钥，或按 Ctrl+D 清除）"
                        } else {
                            "API Key 不能为空"
                        };
                        app.modal = ModalState::EnterProviderKey {
                            provider,
                            has_existing,
                            buf,
                            cursor,
                            reveal: false,
                            error: Some(msg.to_owned()),
                        };
                        return;
                    }
                    app.auth.set_api_key(&provider.id, &trimmed);
                    trimmed.clear();
                    if let Err(e) = app.auth.save(&app.auth_path) {
                        app.modal = ModalState::EnterProviderKey {
                            provider,
                            has_existing,
                            buf,
                            cursor,
                            reveal,
                            error: Some(format!("写入 auth.json 失败: {e}")),
                        };
                        return;
                    }
                    buf.clear();
                    app.probe = ProbeStatus::Idle;
                    app.refresh_static_choices();
                    spawn_model_discovery(app, tx);
                    notify_daemon_only(app, paths).await;
                    app.status_banner = Some((
                        format!("✓ 已保存 {} 密钥至 auth.json", provider.name),
                        false,
                    ));
                    app.modal = ModalState::None;
                }
                KeyCode::Left => {
                    cursor = cursor.saturating_sub(1);
                    app.modal = ModalState::EnterProviderKey {
                        provider,
                        has_existing,
                        buf,
                        cursor,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::Right => {
                    let len = buf.chars().count();
                    if cursor < len {
                        cursor += 1;
                    }
                    app.modal = ModalState::EnterProviderKey {
                        provider,
                        has_existing,
                        buf,
                        cursor,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::Home => {
                    app.modal = ModalState::EnterProviderKey {
                        provider,
                        has_existing,
                        buf,
                        cursor: 0,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::End => {
                    let len = buf.chars().count();
                    app.modal = ModalState::EnterProviderKey {
                        provider,
                        has_existing,
                        buf,
                        cursor: len,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::Backspace => {
                    backspace_at(&mut buf, &mut cursor);
                    if buf.is_empty() {
                        reveal = false;
                    }
                    app.modal = ModalState::EnterProviderKey {
                        provider,
                        has_existing,
                        buf,
                        cursor,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::Delete => {
                    delete_at(&mut buf, cursor);
                    if buf.is_empty() {
                        reveal = false;
                    }
                    app.modal = ModalState::EnterProviderKey {
                        provider,
                        has_existing,
                        buf,
                        cursor,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    insert_char_at(&mut buf, &mut cursor, c);
                    app.modal = ModalState::EnterProviderKey {
                        provider,
                        has_existing,
                        buf,
                        cursor,
                        reveal,
                        error: None,
                    };
                }
                _ => {}
            }
        }
        ModalState::AddCustomProvider {
            mut field,
            mut id,
            mut name,
            mut api,
            mut base_url,
            key: mut key_buf,
            mut reveal,
            ..
        } => {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r') {
                if !key_buf.is_empty() {
                    reveal = !reveal;
                } else {
                    reveal = false;
                }
                app.modal = ModalState::AddCustomProvider {
                    field,
                    id,
                    name,
                    api,
                    base_url,
                    key: key_buf,
                    reveal,
                    error: None,
                };
                return;
            }
            match key.code {
                KeyCode::Esc => {
                    key_buf.clear();
                    app.modal = ModalState::ConnectProvider {
                        search: String::new(),
                        cursor: 0,
                        selected: 0,
                    };
                }
                KeyCode::Tab | KeyCode::Down => {
                    field = (field + 1) % 5;
                    app.modal = ModalState::AddCustomProvider {
                        field,
                        id,
                        name,
                        api,
                        base_url,
                        key: key_buf,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::BackTab | KeyCode::Up => {
                    field = (field + 4) % 5;
                    app.modal = ModalState::AddCustomProvider {
                        field,
                        id,
                        name,
                        api,
                        base_url,
                        key: key_buf,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if field == 2 => {
                    api = api.toggle();
                    app.modal = ModalState::AddCustomProvider {
                        field,
                        id,
                        name,
                        api,
                        base_url,
                        key: key_buf,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::Enter => {
                    let clean_id = id.trim().to_ascii_lowercase();
                    let clean_url = base_url.trim().to_owned();
                    if clean_id.is_empty() || clean_id.contains('/') || clean_id.contains(' ') {
                        app.modal = ModalState::AddCustomProvider {
                            field,
                            id,
                            name,
                            api,
                            base_url,
                            key: key_buf,
                            reveal,
                            error: Some("服务商 ID 不能为空且不能含空格或 '/'".to_owned()),
                        };
                        return;
                    }
                    if !clean_url.starts_with("http://") && !clean_url.starts_with("https://") {
                        app.modal = ModalState::AddCustomProvider {
                            field,
                            id,
                            name,
                            api,
                            base_url,
                            key: key_buf,
                            reveal,
                            error: Some("Base URL 必须以 http:// 或 https:// 开头".to_owned()),
                        };
                        return;
                    }

                    app.draft.providers.insert(
                        clean_id.clone(),
                        CustomProviderConfig {
                            name: if name.trim().is_empty() {
                                None
                            } else {
                                Some(name.trim().to_owned())
                            },
                            api,
                            base_url: clean_url,
                            env: Vec::new(),
                            models: Vec::new(),
                            extra_headers: BTreeMap::new(),
                        },
                    );

                    if !key_buf.trim().is_empty() {
                        app.auth.set_api_key(&clean_id, key_buf.trim());
                        let _ = app.auth.save(&app.auth_path);
                    }

                    if let Some(desc) = resolve_provider(&clean_id, &app.draft.providers) {
                        if let Ok(live_m) = fetch_provider_models(
                            &desc,
                            if key_buf.trim().is_empty() {
                                None
                            } else {
                                Some(key_buf.trim())
                            },
                            Duration::from_millis(2000),
                        )
                        .await
                        {
                            if let Some(entry) = app.draft.providers.get_mut(&clean_id) {
                                entry.models = live_m.into_iter().take(20).collect();
                            }
                        }
                    }
                    key_buf.clear();

                    app.refresh_static_choices();
                    spawn_model_discovery(app, tx);
                    app.status_banner = Some((
                        format!("✓ 已添加自定义服务商 `{clean_id}` (按 Ctrl+S 保存配置)"),
                        false,
                    ));
                    app.modal = ModalState::None;
                }
                KeyCode::Backspace => {
                    match field {
                        0 => {
                            id.pop();
                        }
                        1 => {
                            name.pop();
                        }
                        3 => {
                            base_url.pop();
                        }
                        4 => {
                            key_buf.pop();
                            if key_buf.is_empty() {
                                reveal = false;
                            }
                        }
                        _ => {}
                    }
                    app.modal = ModalState::AddCustomProvider {
                        field,
                        id,
                        name,
                        api,
                        base_url,
                        key: key_buf,
                        reveal,
                        error: None,
                    };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    match field {
                        0 => id.push(c),
                        1 => name.push(c),
                        3 => base_url.push(c),
                        4 => key_buf.push(c),
                        _ => {}
                    }
                    app.modal = ModalState::AddCustomProvider {
                        field,
                        id,
                        name,
                        api,
                        base_url,
                        key: key_buf,
                        reveal,
                        error: None,
                    };
                }
                _ => {}
            }
        }
        ModalState::SelectModel {
            for_small,
            mut query,
            mut cursor,
            mut selected,
            ..
        } => {
            let filtered = app.filtered_model_indices(&query);
            let show_auto = query.trim().is_empty();
            let offset = usize::from(show_auto);
            let custom_spec = if ModelSpec::parse(&query).is_ok()
                && !filtered.iter().any(|&i| {
                    app.model_choices[i]
                        .full_spec
                        .eq_ignore_ascii_case(query.trim())
                }) {
                Some(query.trim().to_owned())
            } else {
                None
            };
            let total = offset + filtered.len() + usize::from(custom_spec.is_some());

            match key.code {
                KeyCode::Esc => {
                    app.modal = ModalState::None;
                }
                KeyCode::Down => {
                    if total > 0 {
                        selected = (selected + 1) % total;
                    }
                    app.modal = ModalState::SelectModel {
                        for_small,
                        query,
                        cursor,
                        selected,
                        error: None,
                    };
                }
                KeyCode::Up => {
                    if total > 0 {
                        selected = (selected + total - 1) % total;
                    }
                    app.modal = ModalState::SelectModel {
                        for_small,
                        query,
                        cursor,
                        selected,
                        error: None,
                    };
                }
                KeyCode::Enter => {
                    if show_auto && selected == 0 {
                        if for_small {
                            app.draft.llm.small_model.clear();
                        } else {
                            app.draft.llm.model.clear();
                        }
                        app.probe = ProbeStatus::Idle;
                        app.modal = ModalState::None;
                        return;
                    }

                    let chosen_opt = if selected >= offset && selected < offset + filtered.len() {
                        Some(
                            app.model_choices[filtered[selected - offset]]
                                .full_spec
                                .clone(),
                        )
                    } else {
                        custom_spec
                    };

                    if let Some(chosen) = chosen_opt {
                        if let Ok(spec) = ModelSpec::parse(&chosen) {
                            if resolve_provider(&spec.provider_id, &app.draft.providers).is_none() {
                                app.modal = ModalState::SelectModel {
                                    for_small,
                                    query,
                                    cursor,
                                    selected,
                                    error: Some(format!(
                                        "未知服务商 '{}'，请先按 [c] 新增自定义服务商",
                                        spec.provider_id
                                    )),
                                };
                                return;
                            }
                            if for_small {
                                app.draft.llm.small_model = chosen;
                            } else {
                                app.draft.llm.model = chosen;
                            }
                            app.probe = ProbeStatus::Idle;
                            app.modal = ModalState::None;
                        }
                    }
                }
                KeyCode::Left => {
                    cursor = cursor.saturating_sub(1);
                    app.modal = ModalState::SelectModel {
                        for_small,
                        query,
                        cursor,
                        selected,
                        error: None,
                    };
                }
                KeyCode::Right => {
                    let len = query.chars().count();
                    if cursor < len {
                        cursor += 1;
                    }
                    app.modal = ModalState::SelectModel {
                        for_small,
                        query,
                        cursor,
                        selected,
                        error: None,
                    };
                }
                KeyCode::Backspace => {
                    backspace_at(&mut query, &mut cursor);
                    app.modal = ModalState::SelectModel {
                        for_small,
                        query,
                        cursor,
                        selected: 0,
                        error: None,
                    };
                }
                KeyCode::Delete => {
                    delete_at(&mut query, cursor);
                    app.modal = ModalState::SelectModel {
                        for_small,
                        query,
                        cursor,
                        selected: 0,
                        error: None,
                    };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    insert_char_at(&mut query, &mut cursor, c);
                    app.modal = ModalState::SelectModel {
                        for_small,
                        query,
                        cursor,
                        selected: 0,
                        error: None,
                    };
                }
                _ => {}
            }
        }
        ModalState::EditCustomRule { .. } => {
            if let ModalState::EditCustomRule {
                ref mut field,
                ref mut name,
                ref mut pattern,
                ref mut placeholder,
                ref mut error,
                ..
            } = app.modal
            {
                match key.code {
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
                }
            }
        }
        ModalState::None => {}
    }
}

fn handle_llm_tab_key(app: &mut TuiState, tx: &mpsc::UnboundedSender<AsyncUiEvent>, key: KeyEvent) {
    const COUNT: usize = 7;
    match key.code {
        KeyCode::Down | KeyCode::Char('j') => app.llm_idx = (app.llm_idx + 1) % COUNT,
        KeyCode::Up | KeyCode::Char('k') => app.llm_idx = (app.llm_idx + COUNT - 1) % COUNT,
        KeyCode::Char('c') => {
            app.modal = ModalState::ConnectProvider {
                search: String::new(),
                cursor: 0,
                selected: 0,
            };
        }
        KeyCode::Char('t') => {
            app.probe = ProbeStatus::Testing;
            let draft_cfg = app.draft.clone();
            let auth_clone = app.auth.clone();
            let tx_clone = tx.clone();
            tokio::spawn(async move {
                let res = match LlmClient::from_config(&draft_cfg, &auth_clone) {
                    Ok(client) => client.probe_connection().await.map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                };
                let _ = tx_clone.send(AsyncUiEvent::ProbeDone(res));
            });
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
            let forward = key.code != KeyCode::Left;
            match app.llm_idx {
                3 => app.draft.llm.disable_title_thinking = !app.draft.llm.disable_title_thinking,
                4 => {
                    app.draft.llm.language = if app.draft.llm.language == "zh-CN" {
                        "en".into()
                    } else {
                        "zh-CN".into()
                    };
                }
                5 => {
                    let delta = if forward { 0.1 } else { -0.1 };
                    app.draft.llm.temperature = ((app.draft.llm.temperature + delta) * 10.0)
                        .round()
                        .clamp(0.0, 20.0)
                        / 10.0;
                }
                6 => {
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
            0 => {
                app.modal = ModalState::ConnectProvider {
                    search: String::new(),
                    cursor: 0,
                    selected: 0,
                };
            }
            1 => {
                if !app.syncing_models {
                    spawn_model_discovery(app, tx);
                }
                app.modal = ModalState::SelectModel {
                    for_small: false,
                    query: String::new(),
                    cursor: 0,
                    selected: 0,
                    error: None,
                };
            }
            2 => {
                if !app.syncing_models {
                    spawn_model_discovery(app, tx);
                }
                app.modal = ModalState::SelectModel {
                    for_small: true,
                    query: String::new(),
                    cursor: 0,
                    selected: 0,
                    error: None,
                };
            }
            3 => app.draft.llm.disable_title_thinking = !app.draft.llm.disable_title_thinking,
            4 => {
                app.draft.llm.language = if app.draft.llm.language == "zh-CN" {
                    "en".into()
                } else {
                    "zh-CN".into()
                };
            }
            5 => {
                let cur = format!("{:.2}", app.draft.llm.temperature);
                app.open_text_modal("采样温度 (0.0 ~ 2.0)", &cur, TextTarget::Temperature);
            }
            6 => {
                let cur = app.draft.llm.timeout_secs.to_string();
                app.open_text_modal("请求超时秒数", &cur, TextTarget::TimeoutSecs);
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
                app.open_text_modal("标题模板 (template)", &cur, TextTarget::TitleTemplate);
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
            app.open_text_modal("脱敏沙盒测试文本", &cur, TextTarget::SandboxSample);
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_write_only_provider_key_modal_never_exposes_saved_secret() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let dir = tempdir().unwrap();
            let cfg_path = dir.path().join("config.toml");
            let auth_path = dir.path().join("auth.json");
            let paths = AppPaths {
                config_file: cfg_path.clone(),
                auth_file: auth_path.clone(),
                data_dir: dir.path().to_path_buf(),
                db_file: dir.path().join("memory.db"),
                runtime_dir: dir.path().to_path_buf(),
                socket_file: dir.path().join("tbriefd.sock"),
                log_file: dir.path().join("daemon.log"),
            };

            let mut auth = AuthStore::default();
            auth.set_api_key("deepseek", "sk-saved-old-secret-1111");
            auth.save(&auth_path).unwrap();

            let mut app = TuiState::with_auth(cfg_path, auth_path.clone(), Config::default(), auth);
            let (tx, _rx) = mpsc::unbounded_channel();

            // Open ConnectProvider and press Enter on row 0 ("deepseek")
            app.modal = ModalState::ConnectProvider {
                search: String::new(),
                cursor: 0,
                selected: 0,
            };
            handle_modal_key(
                &mut app,
                &paths,
                &tx,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            )
            .await;

            // Saved key MUST NOT be loaded into `buf`!
            match &app.modal {
                ModalState::EnterProviderKey {
                    provider,
                    has_existing,
                    buf,
                    reveal,
                    ..
                } => {
                    assert_eq!(provider.id, "deepseek");
                    assert!(*has_existing);
                    assert!(buf.is_empty());
                    assert!(!*reveal);
                }
                other => panic!("expected EnterProviderKey, got {other:?}"),
            }

            // Pressing Ctrl+R on empty buffer must keep reveal == false and buf empty
            handle_modal_key(
                &mut app,
                &paths,
                &tx,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            )
            .await;
            if let ModalState::EnterProviderKey { buf, reveal, .. } = &app.modal {
                assert!(buf.is_empty());
                assert!(!*reveal);
            }

            // Type a new key: before confirming, Ctrl+R can inspect the newly typed characters
            for ch in "sk-new-secret-2222".chars() {
                handle_modal_key(
                    &mut app,
                    &paths,
                    &tx,
                    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                )
                .await;
            }
            handle_modal_key(
                &mut app,
                &paths,
                &tx,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            )
            .await;
            if let ModalState::EnterProviderKey { reveal, .. } = &app.modal {
                assert!(*reveal);
            }

            // Confirm with Enter -> writes to disk, closes modal, banner contains NO secret chars
            handle_modal_key(
                &mut app,
                &paths,
                &tx,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            )
            .await;
            assert!(matches!(app.modal, ModalState::None));
            let (banner_msg, is_err) = app.status_banner.as_ref().unwrap();
            assert!(!is_err);
            assert!(!banner_msg.contains("sk-new"));
            assert!(!banner_msg.contains("2222"));
            assert_eq!(app.auth.get_api_key("deepseek"), Some("sk-new-secret-2222"));

            // Re-open the same provider -> buffer is once again empty and locked!
            app.modal = ModalState::ConnectProvider {
                search: String::new(),
                cursor: 0,
                selected: 0,
            };
            handle_modal_key(
                &mut app,
                &paths,
                &tx,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            )
            .await;
            if let ModalState::EnterProviderKey {
                has_existing,
                buf,
                reveal,
                ..
            } = &app.modal
            {
                assert!(*has_existing);
                assert!(buf.is_empty());
                assert!(!*reveal);
            } else {
                panic!("expected EnterProviderKey on reopen");
            }
        });
    }
}
