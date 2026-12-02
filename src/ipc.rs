use crate::config::{AppPaths, Config};
use crate::memory::{MemoryStore, SessionRecord, SessionSnapshot};
use crate::terminal::{cached_title_file, pty_screen_file};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::UnixStream;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    Preexec {
        session_id: String,
        shell: String,
        #[serde(default)]
        pid: Option<u32>,
        command: String,
        cwd: String,
        git_root: Option<String>,
        git_branch: Option<String>,
        tty: Option<String>,
        term_program: Option<String>,
        pane_id: Option<String>,
    },
    Precmd {
        session_id: String,
        exit_code: i32,
        duration_ms: u64,
        cwd: String,
        git_root: Option<String>,
        git_branch: Option<String>,
    },
    SessionExit {
        session_id: String,
    },
    SetPaused {
        session_id: String,
        paused: bool,
    },
    SetPinned {
        session_id: String,
        title: Option<String>,
    },
    RefreshTitle {
        session_id: String,
    },
    GetSnapshot {
        session_id: String,
    },
    ListSessions {
        max_age_secs: i64,
    },
    ReloadConfig,
    Ping,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Ack,
    Pong {
        pid: u32,
        version: String,
        capture_mode: String,
        llm_configured: bool,
        #[serde(default)]
        config_generation: u64,
        #[serde(default)]
        last_config_error: Option<String>,
    },
    Snapshot {
        snapshot: Option<Box<SessionSnapshot>>,
        live_screen: Option<String>,
    },
    Sessions {
        sessions: Vec<SessionRecord>,
    },
    Error {
        message: String,
    },
}

/// Send an IPC request to the local daemon, auto-spawning the daemon if needed.
pub async fn send_request(
    paths: &AppPaths,
    req: &IpcRequest,
    wait_for_spawn: bool,
) -> Result<IpcResponse> {
    if let Ok(stream) = UnixStream::connect(&paths.socket_file).await {
        return exchange_on_stream(stream, req).await;
    }

    // Auto-spawn background daemon
    spawn_daemon_detached(paths)?;

    if !wait_for_spawn {
        // For ultra-fast non-blocking shell hooks on first cold start, wait up to 60ms max
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if let Ok(stream) = UnixStream::connect(&paths.socket_file).await {
                return exchange_on_stream(stream, req).await;
            }
        }
        return Ok(IpcResponse::Ack);
    }

    // For interactive CLI commands (`tbrief sum`, `tbrief status`, etc.), wait up to 1.5s
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(stream) = UnixStream::connect(&paths.socket_file).await {
            return exchange_on_stream(stream, req).await;
        }
    }

    anyhow::bail!(
        "Failed to connect to tbriefd daemon socket at {:?}",
        paths.socket_file
    )
}

async fn exchange_on_stream(stream: UnixStream, req: &IpcRequest) -> Result<IpcResponse> {
    let (reader, mut writer) = stream.into_split();
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .context("Failed to write IPC request")?;
    writer.flush().await?;

    let mut buf_reader = TokioBufReader::new(reader);
    let mut resp_line = String::new();
    buf_reader
        .read_line(&mut resp_line)
        .await
        .context("Failed to read IPC response")?;

    if resp_line.trim().is_empty() {
        return Ok(IpcResponse::Ack);
    }

    let resp: IpcResponse =
        serde_json::from_str(&resp_line).context("Invalid JSON in IPC response")?;
    Ok(resp)
}

pub fn spawn_daemon_detached(paths: &AppPaths) -> Result<()> {
    paths.ensure_dirs()?;
    let exe = std::env::current_exe().context("Cannot determine tbrief executable path")?;

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: The closure runs in the forked child right before `exec` and only invokes
        // async-signal-safe `setsid(2)` to detach from the controlling terminal.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    let _child = cmd
        .spawn()
        .context("Failed to spawn background tbriefd daemon")?;
    Ok(())
}

/// Ultra-fast synchronous stdlib Unix socket sender (< 1ms, zero async runtime overhead).
pub fn send_hook_std(sock_path: &Path, req: &IpcRequest) -> Result<()> {
    let mut stream = StdUnixStream::connect(sock_path)?;
    let _ = stream.set_write_timeout(Some(Duration::from_millis(80)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(80)));
    let mut payload = serde_json::to_string(req)?;
    payload.push('\n');
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut ack = String::new();
    let _ = reader.read_line(&mut ack);
    Ok(())
}

/// Notify daemon of session exit if online; if daemon is offline, clean up runtime files and
/// mark the session exited directly in SQLite without spawning a new daemon process.
pub fn notify_session_exit_fast(paths: &AppPaths, session_id: &str) {
    let req = IpcRequest::SessionExit {
        session_id: session_id.to_string(),
    };
    if send_hook_std(&paths.socket_file, &req).is_ok() {
        return;
    }

    let _ = fs::remove_file(cached_title_file(paths, session_id));
    let _ = fs::remove_file(pty_screen_file(paths, session_id));
    if paths.db_file.exists() {
        let mem_cfg = Config::load(&paths.config_file)
            .map(|c| c.memory)
            .unwrap_or_default();
        if let Ok(store) = MemoryStore::open(&paths.db_file, mem_cfg) {
            let _ = store.mark_session_exited(session_id);
        }
    }
}
