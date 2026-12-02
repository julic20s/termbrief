use crate::auth::AuthStore;
use crate::config::{AppPaths, Config, TmuxMultiPaneStrategy};
use crate::ipc::{IpcRequest, IpcResponse};
use crate::llm::{heuristic_fallback_l1, LlmClient};
use crate::memory::{compact_command_output, MemoryStore};
use crate::redactor::{CommandPolicy, RedactorEngine, SessionVault};
use crate::terminal::{
    apply_terminal_title, cached_title_file, capture_session_screen, compute_screen_delta,
    format_window_title, pty_screen_file, resolve_tmux_window_id,
};
use anyhow::{Context, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

struct ActiveCommand {
    event_id: i64,
    raw_cmd: String,
    before_screen: Option<String>,
    omit_output: bool,
    started_at: Instant,
    last_polled_at: Instant,
    poll_count: u32,
    llm_poll_count: u32,
    last_polled_output: Option<String>,
}

struct LiveSessionState {
    vault: SessionVault,
    active_cmd: Option<ActiveCommand>,
    debounce_gen: u64,
    pending_valid_cmds: usize,
    llm_in_flight: bool,
    last_git_root: Option<String>,
}

pub struct DaemonRuntime {
    paths: AppPaths,
    cfg: Mutex<Config>,
    redactor: Mutex<Arc<RedactorEngine>>,
    llm: Mutex<Arc<LlmClient>>,
    store: Mutex<MemoryStore>,
    sessions: Mutex<HashMap<String, LiveSessionState>>,
    recently_exited: Mutex<HashMap<String, Instant>>,
    last_activity: Mutex<Instant>,
    shutdown_flag: AtomicBool,
    config_generation: AtomicU64,
    last_config_raw: Mutex<String>,
    last_auth_raw: Mutex<String>,
    last_config_error: Mutex<Option<String>>,
}

impl DaemonRuntime {
    pub fn new(paths: AppPaths, cfg: Config) -> Result<Arc<Self>> {
        paths.ensure_dirs()?;
        let auth = AuthStore::load(&paths.auth_file)?;
        let redactor = Arc::new(RedactorEngine::new(cfg.redaction.clone())?);
        let llm = Arc::new(LlmClient::from_config(&cfg, &auth)?);
        let store = MemoryStore::open(&paths.db_file, cfg.memory.clone())?;
        let _ = store.prune_expired();
        if let Ok(reaped) = store.reap_dead_sessions() {
            for sid in reaped {
                let _ = fs::remove_file(cached_title_file(&paths, &sid));
                let _ = fs::remove_file(pty_screen_file(&paths, &sid));
                info!("[{}] startup_reaped | stale session marked exited", sid);
            }
        }
        let initial_raw = fs::read_to_string(&paths.config_file).unwrap_or_default();
        let initial_auth_raw = fs::read_to_string(&paths.auth_file).unwrap_or_default();

        Ok(Arc::new(Self {
            paths,
            cfg: Mutex::new(cfg),
            redactor: Mutex::new(redactor),
            llm: Mutex::new(llm),
            store: Mutex::new(store),
            sessions: Mutex::new(HashMap::new()),
            recently_exited: Mutex::new(HashMap::new()),
            last_activity: Mutex::new(Instant::now()),
            shutdown_flag: AtomicBool::new(false),
            config_generation: AtomicU64::new(1),
            last_config_raw: Mutex::new(initial_raw),
            last_auth_raw: Mutex::new(initial_auth_raw),
            last_config_error: Mutex::new(None),
        }))
    }

    async fn touch_activity(&self) {
        *self.last_activity.lock().await = Instant::now();
    }

    async fn cleanup_exited_session(&self, session_id: &str, reason: &str) {
        {
            let mut recent = self.recently_exited.lock().await;
            let now = Instant::now();
            recent.retain(|_, ts| now.duration_since(*ts) < Duration::from_secs(60));
            recent.insert(session_id.to_string(), now);
        }
        self.sessions.lock().await.remove(session_id);
        let _ = fs::remove_file(cached_title_file(&self.paths, session_id));
        let _ = fs::remove_file(pty_screen_file(&self.paths, session_id));
        match self.store.lock().await.mark_session_exited(session_id) {
            Ok(true) => info!("[{}] session_exit | reason={}", session_id, reason),
            Ok(false) => debug!(
                "[{}] session_exit | already exited ({})",
                session_id, reason
            ),
            Err(e) => warn!("[{}] failed to mark session exited: {}", session_id, e),
        }
    }

    async fn reap_stale_sessions(&self) {
        let reaped = match self.store.lock().await.reap_dead_sessions() {
            Ok(list) => list,
            Err(e) => {
                warn!("Failed to reap dead sessions: {}", e);
                return;
            }
        };
        if reaped.is_empty() {
            return;
        }
        let mut sessions = self.sessions.lock().await;
        for sid in reaped {
            sessions.remove(&sid);
            let _ = fs::remove_file(cached_title_file(&self.paths, &sid));
            let _ = fs::remove_file(pty_screen_file(&self.paths, &sid));
            info!("[{}] session_reaped | process no longer alive", sid);
        }
    }

    async fn is_in_exit_cooldown(&self, session_id: &str, raw_cmd: &str) -> bool {
        let mut recent = self.recently_exited.lock().await;
        if let Some(&exit_inst) = recent.get(session_id) {
            let elapsed = exit_inst.elapsed();
            let base = extract_base_command(raw_cmd);
            if elapsed < Duration::from_secs(2) || matches!(base, "exit" | "logout") {
                return true;
            }
            // Genuine command in surviving parent shell after nested shell exited
            recent.remove(session_id);
        }
        false
    }

    /// Hot-reload configuration atomically. If `skip_if_unchanged` is true and file content
    /// matches the last loaded snapshot, skips redundant rebuilds. On parse/regex errors,
    /// preserves the previous working state and records `last_config_error`.
    async fn reload_config(&self, skip_if_unchanged: bool) -> Result<()> {
        let current_raw = if self.paths.config_file.exists() {
            match fs::read_to_string(&self.paths.config_file) {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("Failed to read config file: {}", e);
                    *self.last_config_error.lock().await = Some(msg.clone());
                    anyhow::bail!("{}", msg);
                }
            }
        } else {
            String::new()
        };

        let current_auth_raw = if self.paths.auth_file.exists() {
            fs::read_to_string(&self.paths.auth_file).unwrap_or_default()
        } else {
            String::new()
        };

        if skip_if_unchanged {
            let last_raw = self.last_config_raw.lock().await;
            let last_auth = self.last_auth_raw.lock().await;
            if *last_raw == current_raw && *last_auth == current_auth_raw {
                // If user reverted a broken edit back to the active valid config, clear any stale error banner
                *self.last_config_error.lock().await = None;
                return Ok(());
            }
        }

        let attempt = (|| -> Result<(Config, Arc<RedactorEngine>, Arc<LlmClient>)> {
            let new_cfg = Config::load(&self.paths.config_file)?;
            new_cfg.validate()?;
            let new_auth = AuthStore::load(&self.paths.auth_file)?;
            let new_redactor = Arc::new(RedactorEngine::new(new_cfg.redaction.clone())?);
            let new_llm = Arc::new(LlmClient::from_config(&new_cfg, &new_auth)?);
            Ok((new_cfg, new_redactor, new_llm))
        })();

        match attempt {
            Ok((new_cfg, new_redactor, new_llm)) => {
                crate::logging::update_daemon_logging(&new_cfg.daemon);
                let consistent = new_cfg.redaction.consistent_placeholders;
                let mem_cfg = new_cfg.memory.clone();
                let mode_str = new_cfg.capture.mode.as_str().to_string();
                let sum_model_str = new_llm.summary_target().full_spec();
                let title_model_str = new_llm.title_target().full_spec();
                let lvl_str = new_cfg.daemon.log_level.clone();

                *self.cfg.lock().await = new_cfg;
                *self.redactor.lock().await = new_redactor;
                *self.llm.lock().await = new_llm;
                self.store.lock().await.update_config(mem_cfg);
                {
                    let mut sessions = self.sessions.lock().await;
                    for live in sessions.values_mut() {
                        live.vault.set_consistent(consistent);
                    }
                }
                *self.last_config_raw.lock().await = current_raw;
                *self.last_auth_raw.lock().await = current_auth_raw;
                *self.last_config_error.lock().await = None;
                let gen = self.config_generation.fetch_add(1, Ordering::Relaxed) + 1;
                info!(
                    "config_reloaded | gen=#{} mode={} model={} title_model={} log_level={}",
                    gen, mode_str, sum_model_str, title_model_str, lvl_str
                );
                Ok(())
            }
            Err(e) => {
                let err_msg = e.to_string();
                warn!(
                    "Config reload failed (keeping previous valid config): {}",
                    err_msg
                );
                *self.last_config_error.lock().await = Some(err_msg);
                Err(e)
            }
        }
    }
}

pub async fn run_daemon_server(paths: AppPaths, cfg: Config) -> Result<()> {
    paths.ensure_dirs()?;

    // Clean up stale socket if no live daemon responds
    if paths.socket_file.exists() {
        if UnixStream::connect(&paths.socket_file).await.is_ok() {
            info!("Daemon already running on {:?}; exiting", paths.socket_file);
            return Ok(());
        }
        let _ = fs::remove_file(&paths.socket_file);
    }

    let listener = UnixListener::bind(&paths.socket_file)
        .with_context(|| format!("Failed to bind Unix socket {:?}", paths.socket_file))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&paths.socket_file, fs::Permissions::from_mode(0o600));
    }

    let startup_mode = cfg.capture.mode.as_str().to_string();
    let startup_lvl = cfg.daemon.log_level.clone();
    let state = DaemonRuntime::new(paths.clone(), cfg)?;
    let (startup_sum_model, startup_title_model) = {
        let llm = state.llm.lock().await;
        (
            llm.summary_target().full_spec(),
            llm.title_target().full_spec(),
        )
    };
    info!(
        "tbriefd started | pid={} version={} mode={} model={} title_model={} log_level={} socket={:?} log={:?}",
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        startup_mode,
        startup_sum_model,
        startup_title_model,
        startup_lvl,
        paths.socket_file,
        paths.log_file
    );

    // Watch parent directory of config.toml (handles vim/atomic rename saves seamlessly)
    let _config_watcher = start_config_watcher(Arc::clone(&state));

    // Background ticker: long-running command poller + idle auto-shutdown
    let ticker_state = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        loop {
            interval.tick().await;
            if ticker_state.shutdown_flag.load(Ordering::Relaxed) {
                break;
            }
            ticker_state.reap_stale_sessions().await;
            poll_long_running_commands(Arc::clone(&ticker_state)).await;

            let idle_limit = ticker_state.cfg.lock().await.daemon.idle_exit_secs;
            if idle_limit > 0 {
                let elapsed = ticker_state.last_activity.lock().await.elapsed();
                let has_running = ticker_state
                    .sessions
                    .lock()
                    .await
                    .values()
                    .any(|s| s.active_cmd.is_some());
                if !has_running && elapsed > Duration::from_secs(idle_limit) {
                    info!("Daemon idle for {:?}, shutting down cleanly", elapsed);
                    ticker_state.shutdown_flag.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
    });

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let conn_state = Arc::clone(&state);
                        tokio::spawn(async move {
                            if let Err(e) = handle_client(conn_state, stream).await {
                                debug!("IPC client error: {}", e);
                            }
                        });
                    }
                    Err(e) => {
                        warn!("Socket accept error: {}", e);
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                info!("Received SIGINT/Ctrl-C, stopping tbriefd");
                break;
            }
            _ = wait_until_shutdown(&state) => {
                break;
            }
        }
    }

    let _ = fs::remove_file(&paths.socket_file);
    Ok(())
}

async fn wait_until_shutdown(state: &DaemonRuntime) {
    loop {
        if state.shutdown_flag.load(Ordering::Relaxed) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn start_config_watcher(state: Arc<DaemonRuntime>) -> Option<RecommendedWatcher> {
    let config_dir = state.paths.config_file.parent()?.to_path_buf();
    let auth_dir = state
        .paths
        .auth_file
        .parent()
        .map(std::path::Path::to_path_buf);
    if let Err(e) = fs::create_dir_all(&config_dir) {
        warn!(
            "Failed to create config dir for watching {:?}: {}",
            config_dir, e
        );
        return None;
    }
    if let Some(ref ad) = auth_dir {
        let _ = fs::create_dir_all(ad);
    }
    let config_name = state.paths.config_file.file_name()?.to_os_string();
    let auth_name = state
        .paths
        .auth_file
        .file_name()
        .map(std::ffi::OsStr::to_os_string);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let watcher_res = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            // Ignore read/open access events to prevent self-triggering loops
            if !matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            ) {
                return;
            }
            let touches_target = event.paths.iter().any(|p| {
                let fname = p.file_name();
                fname == Some(config_name.as_os_str())
                    || (auth_name.is_some() && fname == auth_name.as_deref())
            });
            if touches_target {
                let _ = tx.send(());
            }
        }
    });

    let mut watcher = match watcher_res {
        Ok(w) => w,
        Err(e) => {
            warn!("Failed to initialize config file watcher: {}", e);
            return None;
        }
    };

    if let Err(e) = watcher.watch(&config_dir, RecursiveMode::NonRecursive) {
        warn!("Failed to watch config directory {:?}: {}", config_dir, e);
        return None;
    }
    if let Some(ref ad) = auth_dir {
        if ad != &config_dir {
            if let Err(e) = watcher.watch(ad, RecursiveMode::NonRecursive) {
                warn!("Failed to watch auth directory {:?}: {}", ad, e);
            }
        }
    }

    info!(
        "Watching {:?} and {:?} for automatic hot-reload",
        state.paths.config_file, state.paths.auth_file
    );

    tokio::spawn(async move {
        while rx.recv().await.is_some() {
            // Debounce burst editor save events over 300ms
            tokio::time::sleep(Duration::from_millis(300)).await;
            while rx.try_recv().is_ok() {}
            if state.shutdown_flag.load(Ordering::Relaxed) {
                break;
            }
            let _ = state.reload_config(true).await;
        }
    });

    Some(watcher)
}

async fn handle_client(state: Arc<DaemonRuntime>, stream: UnixStream) -> Result<()> {
    state.touch_activity().await;
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    let n = buf_reader.read_line(&mut line).await?;
    if n == 0 {
        return Ok(());
    }

    let req: IpcRequest = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(e) => {
            let err = IpcResponse::Error {
                message: format!("Malformed request: {}", e),
            };
            let mut out = serde_json::to_string(&err)?;
            out.push('\n');
            writer.write_all(out.as_bytes()).await?;
            return Ok(());
        }
    };

    let resp = dispatch_request(Arc::clone(&state), req).await;
    let mut out = serde_json::to_string(&resp)?;
    out.push('\n');
    writer.write_all(out.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn dispatch_request(state: Arc<DaemonRuntime>, req: IpcRequest) -> IpcResponse {
    match req {
        IpcRequest::Ping => {
            let cfg = state.cfg.lock().await.clone();
            let llm_ok = state.llm.lock().await.is_configured();
            let gen = state.config_generation.load(Ordering::Relaxed);
            let last_err = state.last_config_error.lock().await.clone();
            IpcResponse::Pong {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                capture_mode: cfg.capture.mode.as_str().to_string(),
                llm_configured: llm_ok,
                config_generation: gen,
                last_config_error: last_err,
            }
        }
        IpcRequest::Shutdown => {
            state.shutdown_flag.store(true, Ordering::Relaxed);
            IpcResponse::Ack
        }
        IpcRequest::ReloadConfig => match state.reload_config(false).await {
            Ok(()) => IpcResponse::Ack,
            Err(e) => IpcResponse::Error {
                message: e.to_string(),
            },
        },
        IpcRequest::Preexec {
            session_id,
            shell,
            pid,
            command,
            cwd,
            git_root,
            git_branch,
            tty,
            term_program,
            pane_id,
        } => {
            // Spawn background handling so shell hook gets instant Ack (< 0.5ms)!
            let bg = Arc::clone(&state);
            tokio::spawn(async move {
                if let Err(e) = handle_preexec(
                    bg,
                    session_id,
                    shell,
                    pid,
                    command,
                    cwd,
                    git_root,
                    git_branch,
                    tty,
                    term_program,
                    pane_id,
                )
                .await
                {
                    warn!("preexec processing error: {}", e);
                }
            });
            IpcResponse::Ack
        }
        IpcRequest::Precmd {
            session_id,
            exit_code,
            duration_ms,
            cwd,
            git_root,
            git_branch,
        } => {
            let bg = Arc::clone(&state);
            tokio::spawn(async move {
                if let Err(e) = handle_precmd(
                    bg,
                    session_id,
                    exit_code,
                    duration_ms,
                    cwd,
                    git_root,
                    git_branch,
                )
                .await
                {
                    warn!("precmd processing error: {}", e);
                }
            });
            IpcResponse::Ack
        }
        IpcRequest::SessionExit { session_id } => {
            state.cleanup_exited_session(&session_id, "hook").await;
            IpcResponse::Ack
        }
        IpcRequest::SetPaused { session_id, paused } => {
            if let Err(e) = state.store.lock().await.set_paused(&session_id, paused) {
                return IpcResponse::Error {
                    message: e.to_string(),
                };
            }
            IpcResponse::Ack
        }
        IpcRequest::SetPinned { session_id, title } => {
            let res = state
                .store
                .lock()
                .await
                .set_pinned_title(&session_id, title.as_deref());
            if let Err(e) = res {
                return IpcResponse::Error {
                    message: e.to_string(),
                };
            }
            if let Some(pin_text) = title {
                let rec = state
                    .store
                    .lock()
                    .await
                    .get_session(&session_id)
                    .ok()
                    .flatten();
                if let Some(s) = rec {
                    let cfg = state.cfg.lock().await.title.clone();
                    let _ = apply_terminal_title(
                        &state.paths,
                        &cfg,
                        &session_id,
                        s.term_program.as_deref(),
                        s.pane_id.as_deref(),
                        s.tty.as_deref(),
                        &pin_text,
                    )
                    .await;
                }
            }
            IpcResponse::Ack
        }
        IpcRequest::RefreshTitle { session_id } => {
            let bg = Arc::clone(&state);
            tokio::spawn(async move {
                refresh_active_command_output(&bg, &session_id).await;
                let _ = run_incremental_summary_job(bg, session_id, true).await;
            });
            IpcResponse::Ack
        }
        IpcRequest::GetSnapshot { session_id } => {
            let cfg = state.cfg.lock().await.clone();
            let redactor = state.redactor.lock().await.clone();
            let snap = match state.store.lock().await.get_snapshot(&session_id) {
                Ok(s) => s,
                Err(e) => {
                    return IpcResponse::Error {
                        message: e.to_string(),
                    }
                }
            };

            let mut live_screen = None;
            if let Some(ref s) = snap {
                if let Some(raw_screen) = capture_session_screen(
                    &state.paths,
                    cfg.capture.mode,
                    &session_id,
                    s.session.term_program.as_deref(),
                    s.session.pane_id.as_deref(),
                )
                .await
                {
                    let compacted = compact_command_output(&raw_screen, &cfg.capture);
                    let mut sessions = state.sessions.lock().await;
                    let live =
                        sessions
                            .entry(session_id.clone())
                            .or_insert_with(|| LiveSessionState {
                                vault: redactor.new_vault(),
                                active_cmd: None,
                                debounce_gen: 0,
                                pending_valid_cmds: 0,
                                llm_in_flight: false,
                                last_git_root: None,
                            });
                    live_screen = Some(redactor.redact(&compacted, &mut live.vault));
                }
            }

            info!(
                "[{}] snapshot_queried | found={} live_screen_chars={}",
                session_id,
                snap.is_some(),
                live_screen.as_ref().map(|s| s.len()).unwrap_or(0)
            );
            IpcResponse::Snapshot {
                snapshot: snap.map(Box::new),
                live_screen,
            }
        }
        IpcRequest::ListSessions { max_age_secs } => {
            state.reap_stale_sessions().await;
            match state.store.lock().await.list_active_sessions(max_age_secs) {
                Ok(sessions) => IpcResponse::Sessions { sessions },
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "IPC Preexec payload fields are forwarded directly without intermediate allocation"
)]
async fn handle_preexec(
    state: Arc<DaemonRuntime>,
    session_id: String,
    shell: String,
    pid: Option<u32>,
    raw_cmd: String,
    raw_cwd: String,
    git_root: Option<String>,
    git_branch: Option<String>,
    tty: Option<String>,
    term_program: Option<String>,
    pane_id: Option<String>,
) -> Result<()> {
    if state.is_in_exit_cooldown(&session_id, &raw_cmd).await {
        debug!("[{}] cmd_start ignored (session just exited)", session_id);
        return Ok(());
    }

    let cfg = state.cfg.lock().await.clone();
    let redactor = state.redactor.lock().await.clone();

    let policy = redactor.evaluate_command(&raw_cmd, &raw_cwd);
    if policy == CommandPolicy::SkipSessionEvent {
        info!(
            "[{}] cmd_skipped | policy=SkipSessionEvent (leading space or ignored dir)",
            session_id
        );
        return Ok(());
    }

    let (detected_root, detected_branch) = detect_git_info(std::path::Path::new(&raw_cwd));
    let git_root = git_root.or(detected_root);
    let git_branch = git_branch.or(detected_branch);

    let window_group_id = if term_program.as_deref() == Some("tmux") {
        if let Some(ref p) = pane_id {
            resolve_tmux_window_id(p).await
        } else {
            None
        }
    } else {
        None
    };

    if state.is_in_exit_cooldown(&session_id, &raw_cmd).await {
        debug!(
            "[{}] cmd_start aborted after window lookup (session exited)",
            session_id
        );
        return Ok(());
    }

    let (safe_cwd, safe_git_root, safe_cmd, omit_output) = {
        let mut sessions = state.sessions.lock().await;
        let live = sessions
            .entry(session_id.clone())
            .or_insert_with(|| LiveSessionState {
                vault: redactor.new_vault(),
                active_cmd: None,
                debounce_gen: 0,
                pending_valid_cmds: 0,
                llm_in_flight: false,
                last_git_root: None,
            });
        live.debounce_gen = live.debounce_gen.wrapping_add(1);

        let safe_cwd = redactor.redact(&raw_cwd, &mut live.vault);
        let safe_root = git_root
            .as_deref()
            .map(|r| redactor.redact(r, &mut live.vault));
        let (safe_cmd, omit) = if policy == CommandPolicy::OmitOutput {
            (
                "[Sensitive command omitted by redaction policy]".to_string(),
                true,
            )
        } else {
            (redactor.redact(raw_cmd.trim(), &mut live.vault), false)
        };
        (safe_cwd, safe_root, safe_cmd, omit)
    };

    let session_rec = state.store.lock().await.upsert_session(
        &session_id,
        &shell,
        pid,
        tty.as_deref(),
        term_program.as_deref(),
        pane_id.as_deref(),
        window_group_id.as_deref(),
        &safe_cwd,
        safe_git_root.as_deref(),
    )?;

    if session_rec.paused {
        debug!("[{}] cmd_start ignored (session paused)", session_id);
        return Ok(());
    }

    info!(
        "[{}] cmd_start | shell={} term={} tty={} policy={:?} cwd=\"{}\" cmd=\"{}\"",
        session_id,
        shell,
        session_rec.term_program.as_deref().unwrap_or("-"),
        session_rec.tty.as_deref().unwrap_or("-"),
        policy,
        safe_cwd,
        preview_for_log(&safe_cmd, 80)
    );

    let before_screen = if omit_output {
        None
    } else {
        capture_session_screen(
            &state.paths,
            cfg.capture.mode,
            &session_id,
            session_rec.term_program.as_deref(),
            session_rec.pane_id.as_deref(),
        )
        .await
    };

    let now_ts = chrono::Utc::now().timestamp();
    let event_id = state.store.lock().await.insert_l0_event(
        &session_id,
        &safe_cmd,
        &safe_cwd,
        git_branch.as_deref(),
        None,
        None,
        "",
        now_ts,
    )?;

    let now_inst = Instant::now();
    let mut sessions = state.sessions.lock().await;
    if let Some(live) = sessions.get_mut(&session_id) {
        live.active_cmd = Some(ActiveCommand {
            event_id,
            raw_cmd,
            before_screen,
            omit_output,
            started_at: now_inst,
            last_polled_at: now_inst,
            poll_count: 0,
            llm_poll_count: 0,
            last_polled_output: None,
        });
    }

    Ok(())
}

async fn handle_precmd(
    state: Arc<DaemonRuntime>,
    session_id: String,
    exit_code: i32,
    duration_ms: u64,
    raw_cwd: String,
    git_root: Option<String>,
    _git_branch: Option<String>,
) -> Result<()> {
    let (detected_root, _) = detect_git_info(std::path::Path::new(&raw_cwd));
    let git_root = git_root.or(detected_root);
    let cfg = state.cfg.lock().await.clone();
    let redactor = state.redactor.lock().await.clone();

    let Some(session_rec) = state.store.lock().await.get_session(&session_id)? else {
        return Ok(());
    };
    if session_rec.exited_at.is_some() {
        debug!("[{}] cmd_end ignored (session already exited)", session_id);
        return Ok(());
    }
    if session_rec.paused {
        debug!("[{}] cmd_end ignored (session paused)", session_id);
        return Ok(());
    }

    let active_opt = {
        let mut sessions = state.sessions.lock().await;
        sessions
            .get_mut(&session_id)
            .and_then(|s| s.active_cmd.take())
    };

    let mut repo_changed = false;
    let mut captured_chars = 0usize;

    let is_trivial = if let Some(active) = active_opt {
        let safe_output = if active.omit_output {
            "[Output omitted by redaction policy]".to_string()
        } else if let Some(after_screen) = capture_session_screen(
            &state.paths,
            cfg.capture.mode,
            &session_id,
            session_rec.term_program.as_deref(),
            session_rec.pane_id.as_deref(),
        )
        .await
        {
            let delta = compute_screen_delta(
                active.before_screen.as_deref(),
                &after_screen,
                &active.raw_cmd,
            );
            let compacted = compact_command_output(&delta, &cfg.capture);
            let mut sessions = state.sessions.lock().await;
            if let Some(live) = sessions.get_mut(&session_id) {
                redactor.redact(&compacted, &mut live.vault)
            } else {
                compacted
            }
        } else {
            String::new()
        };
        captured_chars = safe_output.len();

        state.store.lock().await.finish_l0_event(
            active.event_id,
            exit_code,
            duration_ms,
            &safe_output,
        )?;

        let base_cmd = extract_base_command(&active.raw_cmd);
        cfg.trigger.skip_trivial_commands
            && exit_code == 0
            && cfg
                .trigger
                .trivial_commands
                .iter()
                .any(|t| t.eq_ignore_ascii_case(base_cmd))
    } else {
        // E.g. pure `cd` or empty Enter without an active tracked command
        true
    };

    let (gen, should_schedule, delay_ms) = {
        let mut sessions = state.sessions.lock().await;
        let live = sessions
            .entry(session_id.clone())
            .or_insert_with(|| LiveSessionState {
                vault: redactor.new_vault(),
                active_cmd: None,
                debounce_gen: 0,
                pending_valid_cmds: 0,
                llm_in_flight: false,
                last_git_root: None,
            });

        let safe_cwd = redactor.redact(&raw_cwd, &mut live.vault);
        let safe_git = git_root
            .as_deref()
            .map(|g| redactor.redact(g, &mut live.vault));

        if safe_git.is_some() && safe_git != live.last_git_root {
            repo_changed = live.last_git_root.is_some();
            live.last_git_root = safe_git.clone();
        }

        // Update session cwd without resurrecting an exited session
        let _ = state.store.lock().await.update_session_cwd(
            &session_id,
            &safe_cwd,
            safe_git.as_deref(),
        );

        if !is_trivial || repo_changed {
            live.pending_valid_cmds += 1;
        }

        let immediate = (exit_code != 0 && cfg.trigger.immediate_on_error)
            || (repo_changed && cfg.trigger.immediate_on_repo_change)
            || session_rec.l1.window_title.is_empty();

        if (live.pending_valid_cmds < cfg.trigger.min_commands && !immediate)
            || (is_trivial && !repo_changed && !session_rec.l1.window_title.is_empty())
        {
            (live.debounce_gen, false, 0)
        } else {
            live.debounce_gen = live.debounce_gen.wrapping_add(1);
            let wait = if immediate {
                500
            } else {
                cfg.trigger.debounce_secs.saturating_mul(1000).max(500)
            };
            (live.debounce_gen, true, wait)
        }
    };

    if should_schedule {
        info!(
            "[{}] cmd_end | exit={} dur={}ms captured_chars={} repo_changed={} -> scheduled summary in {}ms",
            session_id, exit_code, duration_ms, captured_chars, repo_changed, delay_ms
        );
        let timer_state = Arc::clone(&state);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let current_gen = timer_state
                .sessions
                .lock()
                .await
                .get(&session_id)
                .map(|s| s.debounce_gen);
            if current_gen == Some(gen) {
                if let Err(e) = run_incremental_summary_job(timer_state, session_id, false).await {
                    warn!("Incremental summary job failed: {}", e);
                }
            } else {
                debug!(
                    "[{}] debounce_superseded (newer command arrived)",
                    session_id
                );
            }
        });
    } else {
        debug!(
            "[{}] cmd_end | exit={} dur={}ms trivial={} -> skipped summary trigger",
            session_id, exit_code, duration_ms, is_trivial
        );
    }

    Ok(())
}

struct DuePollCandidate {
    session_id: String,
    event_id: i64,
    raw_cmd: String,
    before_screen: Option<String>,
    last_polled_output: Option<String>,
}

/// Extract normalized executable basename from a shell command line, skipping leading env vars
/// and common wrapper prefixes (`sudo`, `env`, `command`, `nohup`, `time`, etc.).
pub fn extract_base_command(raw_cmd: &str) -> &str {
    let mut iter = raw_cmd.split_whitespace().peekable();
    while let Some(w) = iter.peek().copied() {
        if w.contains('=') {
            iter.next();
            continue;
        }
        if matches!(
            w,
            "sudo" | "env" | "command" | "builtin" | "exec" | "nohup" | "time"
        ) {
            iter.next();
            while let Some(flag) = iter.peek().copied() {
                if flag.starts_with('-') {
                    iter.next();
                } else {
                    break;
                }
            }
            continue;
        }
        break;
    }
    let cmd = iter.next().unwrap_or("");
    cmd.rsplit('/').next().unwrap_or(cmd)
}

pub fn is_interactive_command(raw_cmd: &str, interactive_list: &[String]) -> bool {
    let base = extract_base_command(raw_cmd);
    if base.is_empty() {
        return false;
    }
    interactive_list
        .iter()
        .any(|item| item.eq_ignore_ascii_case(base))
}

/// Exponential backoff interval for long-running commands (e.g. default 15s -> 60s -> 300s).
pub fn compute_poll_interval_secs(base_secs: u64, max_secs: u64, poll_count: u32) -> u64 {
    if base_secs == 0 {
        return 0;
    }
    let effective_max = max_secs.max(base_secs);
    let mult: u64 = match poll_count {
        0 => 1,
        1 => 4,
        2 => 20,
        _ => 4u64.saturating_pow(poll_count).max(20),
    };
    base_secs.saturating_mul(mult).min(effective_max)
}

/// Sync latest live screen output for an in-flight command when user manually runs `tbrief refresh`.
async fn refresh_active_command_output(state: &DaemonRuntime, session_id: &str) {
    let cfg = state.cfg.lock().await.clone();
    let active_snapshot = {
        let sessions = state.sessions.lock().await;
        sessions.get(session_id).and_then(|s| {
            s.active_cmd.as_ref().and_then(|a| {
                if a.omit_output {
                    None
                } else {
                    Some((a.event_id, a.raw_cmd.clone(), a.before_screen.clone()))
                }
            })
        })
    };
    let Some((event_id, raw_cmd, before_screen)) = active_snapshot else {
        return;
    };
    let Ok(Some(session_rec)) = state.store.lock().await.get_session(session_id) else {
        return;
    };
    if session_rec.paused {
        return;
    }
    if let Some(screen) = capture_session_screen(
        &state.paths,
        cfg.capture.mode,
        session_id,
        session_rec.term_program.as_deref(),
        session_rec.pane_id.as_deref(),
    )
    .await
    {
        let delta = compute_screen_delta(before_screen.as_deref(), &screen, &raw_cmd);
        let compacted = compact_command_output(&delta, &cfg.capture);
        let redactor = state.redactor.lock().await.clone();
        let safe_out = {
            let mut sessions = state.sessions.lock().await;
            if let Some(live) = sessions.get_mut(session_id) {
                let redacted = redactor.redact(&compacted, &mut live.vault);
                if let Some(ref mut active) = live.active_cmd {
                    if active.event_id == event_id {
                        active.last_polled_output = Some(redacted.clone());
                    }
                }
                redacted
            } else {
                compacted
            }
        };
        let _ = state
            .store
            .lock()
            .await
            .update_l0_output(event_id, &safe_out);
    }
}

async fn poll_long_running_commands(state: Arc<DaemonRuntime>) {
    let cfg = state.cfg.lock().await.clone();
    let poll_secs = cfg.capture.poll_running_interval_secs;
    if poll_secs == 0 {
        return;
    }

    let due_sessions: Vec<DuePollCandidate> = {
        let mut sessions = state.sessions.lock().await;
        let mut due = Vec::new();
        for (sid, live) in sessions.iter_mut() {
            if live.llm_in_flight {
                continue;
            }
            if let Some(ref mut active) = live.active_cmd {
                if active.omit_output {
                    continue;
                }
                // Long-lived interactive TUIs (e.g. agy, vim, ssh, htop, claude) only trigger
                // one initial running-title update, then skip periodic background polling.
                if is_interactive_command(&active.raw_cmd, &cfg.capture.interactive_commands)
                    && active.llm_poll_count >= 1
                {
                    continue;
                }

                let required_secs = compute_poll_interval_secs(
                    poll_secs,
                    cfg.capture.poll_max_interval_secs,
                    active.poll_count,
                );
                if active.started_at.elapsed() >= Duration::from_secs(poll_secs)
                    && active.last_polled_at.elapsed() >= Duration::from_secs(required_secs)
                {
                    active.last_polled_at = Instant::now();
                    active.poll_count = active.poll_count.saturating_add(1);
                    due.push(DuePollCandidate {
                        session_id: sid.clone(),
                        event_id: active.event_id,
                        raw_cmd: active.raw_cmd.clone(),
                        before_screen: active.before_screen.clone(),
                        last_polled_output: active.last_polled_output.clone(),
                    });
                }
            }
        }
        due
    };

    for cand in due_sessions {
        let Ok(Some(session_rec)) = state.store.lock().await.get_session(&cand.session_id) else {
            continue;
        };
        if session_rec.paused {
            continue;
        }

        let safe_out = if let Some(screen) = capture_session_screen(
            &state.paths,
            cfg.capture.mode,
            &cand.session_id,
            session_rec.term_program.as_deref(),
            session_rec.pane_id.as_deref(),
        )
        .await
        {
            let delta = compute_screen_delta(cand.before_screen.as_deref(), &screen, &cand.raw_cmd);
            let compacted = compact_command_output(&delta, &cfg.capture);
            let redactor = state.redactor.lock().await.clone();
            let mut sessions = state.sessions.lock().await;
            if let Some(live) = sessions.get_mut(&cand.session_id) {
                redactor.redact(&compacted, &mut live.vault)
            } else {
                compacted
            }
        } else {
            String::new()
        };

        if cfg.capture.skip_unchanged_poll
            && cand.last_polled_output.as_deref() == Some(safe_out.as_str())
        {
            debug!(
                "[{}] poll_skipped | screen output unchanged (chars={})",
                cand.session_id,
                safe_out.len()
            );
            continue;
        }

        if !safe_out.is_empty() {
            let _ = state
                .store
                .lock()
                .await
                .update_l0_output(cand.event_id, &safe_out);
        }

        {
            let mut sessions = state.sessions.lock().await;
            if let Some(live) = sessions.get_mut(&cand.session_id) {
                if let Some(ref mut active) = live.active_cmd {
                    if active.event_id == cand.event_id {
                        active.last_polled_output = Some(safe_out);
                        active.llm_poll_count = active.llm_poll_count.saturating_add(1);
                    }
                }
            }
        }

        let _ = run_incremental_summary_job(Arc::clone(&state), cand.session_id, false).await;
    }
}

async fn run_incremental_summary_job(
    state: Arc<DaemonRuntime>,
    session_id: String,
    force: bool,
) -> Result<()> {
    {
        let mut sessions = state.sessions.lock().await;
        if let Some(live) = sessions.get_mut(&session_id) {
            if live.llm_in_flight {
                return Ok(());
            }
            live.llm_in_flight = true;
            live.pending_valid_cmds = 0;
        }
    }

    let result = execute_summary_inner(&state, &session_id, force).await;

    if let Some(live) = state.sessions.lock().await.get_mut(&session_id) {
        live.llm_in_flight = false;
    }

    result
}

async fn execute_summary_inner(state: &DaemonRuntime, session_id: &str, force: bool) -> Result<()> {
    let (session_rec, l0_events) = {
        let store = state.store.lock().await;
        let Some(rec) = store.get_session(session_id)? else {
            return Ok(());
        };
        if rec.exited_at.is_some() {
            return Ok(());
        }
        let mut unsummarized = store.get_unsummarized_l0(session_id)?;
        if unsummarized.is_empty() && force {
            unsummarized = store.get_recent_l0(session_id, 5)?;
        }
        (rec, unsummarized)
    };

    if l0_events.is_empty() {
        return Ok(());
    }

    let cfg = state.cfg.lock().await.clone();
    let llm = state.llm.lock().await.clone();

    let (transition, payload_record) = if llm.is_title_configured() {
        info!(
            "[{}] llm_title_req | model={} url={} l0_events={} force={}",
            session_id,
            llm.title_target().full_spec(),
            llm.title_target().base_url,
            l0_events.len(),
            force
        );
        let req_start = Instant::now();
        match llm
            .update_incremental_memory(&session_rec.l1, &l0_events)
            .await
        {
            Ok((res, payload)) => {
                info!(
                    "[{}] llm_title_ok | latency={}ms status={} shifted={} title=\"{}\" goal=\"{}\"",
                    session_id,
                    req_start.elapsed().as_millis(),
                    res.status.as_str(),
                    res.topic_shifted,
                    res.window_title,
                    preview_for_log(&res.current_goal, 60)
                );
                (res, payload)
            }
            Err(e) => {
                let fb = heuristic_fallback_l1(&session_rec.l1, &l0_events);
                warn!(
                    "[{}] llm_title_err | latency={}ms err={} -> fallback title=\"{}\"",
                    session_id,
                    req_start.elapsed().as_millis(),
                    e,
                    fb.window_title
                );
                let payload =
                    crate::llm::build_incremental_user_payload(&session_rec.l1, &l0_events);
                (fb, payload)
            }
        }
    } else {
        let fb = heuristic_fallback_l1(&session_rec.l1, &l0_events);
        info!(
            "[{}] llm_unconfigured | target={} ({}) -> local fallback title=\"{}\"",
            session_id,
            llm.title_target().full_spec(),
            llm.title_target().credential_source.badge(),
            fb.window_title
        );
        let payload = crate::llm::build_incremental_user_payload(&session_rec.l1, &l0_events);
        (fb, payload)
    };

    let archive = if transition.topic_shifted && !session_rec.l1.current_goal.is_empty() {
        let summary = transition
            .archived_episode
            .clone()
            .unwrap_or_else(|| session_rec.l1.current_goal.clone());
        Some((session_rec.l1.episode_started_at, summary))
    } else {
        None
    };

    let new_l1 = crate::memory::WorkingMemory {
        window_title: if transition.window_title.trim().is_empty() {
            session_rec.l1.window_title.clone()
        } else {
            transition.window_title.trim().to_string()
        },
        current_goal: transition.current_goal,
        workspace: if transition.workspace.is_empty() {
            session_rec.cwd.clone()
        } else {
            transition.workspace
        },
        status: transition.status,
        key_context: transition.key_context,
        open_errors: transition.open_errors,
        episode_started_at: session_rec.l1.episode_started_at,
    };

    // Abort if session exited while LLM request was in flight so we don't resurrect `.title` or write to closed/reused TTY
    {
        let store = state.store.lock().await;
        if store
            .get_session(session_id)?
            .is_none_or(|r| r.exited_at.is_some())
        {
            debug!(
                "[{}] summary_aborted | session exited while LLM call was in flight",
                session_id
            );
            return Ok(());
        }
    }

    let consumed_ids: Vec<i64> = l0_events.iter().map(|e| e.id).collect();
    state.store.lock().await.commit_l1_transition(
        session_id,
        new_l1.clone(),
        archive,
        &consumed_ids,
        &payload_record,
    )?;

    // Respect manual pinned title
    if let Some(ref pin) = session_rec.pinned_title {
        debug!(
            "[{}] title_pinned | skipping auto-title, keeping \"{}\"",
            session_id, pin
        );
        return Ok(());
    }

    // Optional multi-pane window title synthesis in tmux
    let mut final_raw_title = new_l1.window_title.clone();
    if session_rec.term_program.as_deref() == Some("tmux")
        && cfg.title.tmux_multi_pane == TmuxMultiPaneStrategy::Merge
    {
        if let Some(ref wg) = session_rec.window_group_id {
            state.reap_stale_sessions().await;
            let siblings = state.store.lock().await.list_sibling_panes(wg)?;
            if siblings.len() > 1 && llm.is_title_configured() {
                let l1s: Vec<_> = siblings.into_iter().map(|s| s.l1).collect();
                if let Ok(merged) = llm.merge_pane_titles(&l1s).await {
                    if !merged.is_empty() {
                        final_raw_title = merged;
                    }
                }
            }
        }
    }

    let formatted = format_window_title(&final_raw_title, new_l1.status, &cfg.title);
    apply_terminal_title(
        &state.paths,
        &cfg.title,
        session_id,
        session_rec.term_program.as_deref(),
        session_rec.pane_id.as_deref(),
        session_rec.tty.as_deref(),
        &formatted,
    )
    .await?;
    info!(
        "[{}] title_applied | term={} tty={} pane={} formatted=\"{}\"",
        session_id,
        session_rec.term_program.as_deref().unwrap_or("-"),
        session_rec.tty.as_deref().unwrap_or("-"),
        session_rec.pane_id.as_deref().unwrap_or("-"),
        formatted
    );

    Ok(())
}

fn preview_for_log(s: &str, max_chars: usize) -> String {
    let single_line: String = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if single_line.chars().count() <= max_chars {
        single_line
    } else {
        let mut out: String = single_line.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// Zero-fork filesystem lookup for Git repository root and active branch (supports worktrees).
fn detect_git_info(start_dir: &std::path::Path) -> (Option<String>, Option<String>) {
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            let root = dir.to_string_lossy().into_owned();
            let branch = read_head_branch(&dot_git.join("HEAD"));
            return (Some(root), branch);
        } else if dot_git.is_file() {
            let root = dir.to_string_lossy().into_owned();
            if let Ok(content) = fs::read_to_string(&dot_git) {
                if let Some(gitdir_str) = content.trim().strip_prefix("gitdir:") {
                    let gitdir_path = std::path::Path::new(gitdir_str.trim());
                    let resolved = if gitdir_path.is_absolute() {
                        gitdir_path.to_path_buf()
                    } else {
                        dir.join(gitdir_path)
                    };
                    let branch = read_head_branch(&resolved.join("HEAD"));
                    return (Some(root), branch);
                }
            }
            return (Some(root), None);
        }
        cur = dir.parent();
    }
    (None, None)
}

fn read_head_branch(head_file: &std::path::Path) -> Option<String> {
    let head = fs::read_to_string(head_file).ok()?;
    let trimmed = head.trim();
    if let Some(rest) = trimmed.strip_prefix("ref: refs/heads/") {
        Some(rest.to_string())
    } else if trimmed.len() >= 7 {
        Some(trimmed[..7].to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CaptureConfig;

    #[test]
    fn test_extract_base_command_and_interactive_detection() {
        let cfg = CaptureConfig::default();
        assert_eq!(extract_base_command("agy"), "agy");
        assert_eq!(extract_base_command("agy --resume"), "agy");
        assert_eq!(
            extract_base_command("RUST_LOG=debug /usr/local/bin/agy chat"),
            "agy"
        );
        assert_eq!(extract_base_command("sudo -E htop -d 5"), "htop");
        assert_eq!(
            extract_base_command("env TERM=xterm-256color nvim src/main.rs"),
            "nvim"
        );
        assert!(is_interactive_command("agy", &cfg.interactive_commands));
        assert!(is_interactive_command(
            "ssh -p 2222 user@host",
            &cfg.interactive_commands
        ));
        assert!(!is_interactive_command(
            "cargo test --workspace",
            &cfg.interactive_commands
        ));
    }

    #[test]
    fn test_exponential_poll_backoff() {
        assert_eq!(compute_poll_interval_secs(0, 300, 0), 0);
        assert_eq!(compute_poll_interval_secs(15, 300, 0), 15);
        assert_eq!(compute_poll_interval_secs(15, 300, 1), 60);
        assert_eq!(compute_poll_interval_secs(15, 300, 2), 300);
        assert_eq!(compute_poll_interval_secs(15, 300, 10), 300);
        // When max_secs < base_secs, clamp to base_secs
        assert_eq!(compute_poll_interval_secs(30, 10, 2), 30);
    }
}
