use crate::config::{AppPaths, Config};
use crate::ipc::notify_session_exit_fast;
use crate::terminal::pty_screen_file;
use anyhow::{Context, Result};
use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

static SIGWINCH_RECEIVED: AtomicBool = AtomicBool::new(false);
static TERM_SIGNAL_RECEIVED: AtomicI32 = AtomicI32::new(0);

extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    SIGWINCH_RECEIVED.store(true, Ordering::Relaxed);
}

extern "C" fn handle_term_signal(sig: libc::c_int) {
    TERM_SIGNAL_RECEIVED.store(sig, Ordering::Relaxed);
}

struct RawModeGuard {
    fd: libc::c_int,
    orig: Option<libc::termios>,
}

impl RawModeGuard {
    fn enter(fd: libc::c_int) -> Self {
        // SAFETY: `termios` is plain-old-data safe to zero-initialize; `isatty`, `tcgetattr`,
        // `cfmakeraw`, and `tcsetattr` operate solely on `fd` and stack-local structs.
        unsafe {
            if libc::isatty(fd) != 1 {
                return Self { fd, orig: None };
            }
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut orig) != 0 {
                return Self { fd, orig: None };
            }
            let mut raw = orig;
            libc::cfmakeraw(&mut raw);
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &raw);
            Self {
                fd,
                orig: Some(orig),
            }
        }
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if let Some(orig) = &self.orig {
            // SAFETY: `self.fd` and `orig` were captured from a valid TTY in `RawModeGuard::enter`.
            unsafe {
                let _ = libc::tcsetattr(self.fd, libc::TCSADRAIN, orig);
            }
        }
    }
}

fn query_winsize(fd: libc::c_int) -> libc::winsize {
    // SAFETY: `winsize` is plain-old-data safe to zero-initialize, and `TIOCGWINSZ` writes
    // terminal dimensions into `&mut ws` when `fd` refers to a TTY.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::isatty(fd) == 1 && libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0
        {
            ws
        } else {
            libc::winsize {
                ws_row: 40,
                ws_col: 120,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }
        }
    }
}

/// Run an interactive shell inside a transparent VT100 PTY proxy so stdout/stderr
/// can be captured cleanly in bare terminals without breaking colors, TUI apps, or ZLE.
pub fn run_pty_wrapper(
    paths: &AppPaths,
    cfg: &Config,
    shell_override: Option<&str>,
) -> Result<i32> {
    paths.ensure_dirs()?;
    let pty_dir = paths.runtime_dir.join("pty");
    fs::create_dir_all(&pty_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&pty_dir, fs::Permissions::from_mode(0o700));
    }

    // Always mint a fresh session ID for each PTY wrapper instance so inherited
    // `TERMBRIEF_SESSION_ID` values from parent shells or IDE env restoration never collide.
    let session_id = format!(
        "tbrief-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_millis()
    );

    // Preserve outer TTY path so OSC title updates reach the real outer terminal!
    let outer_tty = crate::terminal::current_tty_path();

    let shell = shell_override
        .map(String::from)
        .or_else(|| std::env::var("SHELL").ok())
        .unwrap_or_else(|| "/bin/zsh".to_string());

    // Pre-allocate all CStrings prior to `fork()` so the child process performs no Rust heap
    // allocations and cannot return `Err` onto the parent call stack.
    let c_shell = CString::new(shell.as_str()).context("Invalid shell path")?;
    let c_wrapped_key = CString::new("TERMBRIEF_WRAPPED")?;
    let c_wrapped_val = CString::new("1")?;
    let c_sid_key = CString::new("TERMBRIEF_SESSION_ID")?;
    let c_sid_val = CString::new(session_id.as_str()).context("Invalid session ID")?;
    let c_spid_key = CString::new("TERMBRIEF_SESSION_PID")?;
    // Pre-allocate buffer for child PID string (`getpid()` after `fork()`).
    let mut spid_buf = [0u8; 32];
    let c_tty_pair = match outer_tty {
        Some(tty) => Some((
            CString::new("TERMBRIEF_OUTER_TTY")?,
            CString::new(tty).context("Invalid outer TTY path")?,
        )),
        None => None,
    };

    let ws = query_winsize(libc::STDIN_FILENO);
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;

    // SAFETY: `master_fd`, `slave_fd`, and `ws` are valid stack pointers; `openpty(3)` permits
    // null `name` and `termp` arguments.
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &ws,
        )
    };
    if rc != 0 {
        anyhow::bail!("openpty() failed: {}", std::io::Error::last_os_error());
    }

    // SAFETY: `run_pty_wrapper` executes on the synchronous CLI fast path before any multi-threaded
    // Tokio runtime starts, so `fork(2)` runs in a single-threaded process.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        // SAFETY: `openpty` succeeded above, so `master_fd` and `slave_fd` are open descriptors.
        unsafe {
            libc::close(master_fd);
            libc::close(slave_fd);
        }
        anyhow::bail!("fork() failed: {}", std::io::Error::last_os_error());
    }

    if pid == 0 {
        // Child process: attach slave PTY as controlling terminal and exec interactive shell.
        let args = [c_shell.as_ptr(), std::ptr::null()];
        // SAFETY: Executing in single-threaded child right after `fork()`. All descriptors and
        // pre-built NUL-terminated `CString` pointers remain valid until `execvp` or `_exit`.
        unsafe {
            libc::close(master_fd);
            libc::setsid();
            libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0);
            libc::dup2(slave_fd, libc::STDIN_FILENO);
            libc::dup2(slave_fd, libc::STDOUT_FILENO);
            libc::dup2(slave_fd, libc::STDERR_FILENO);
            if slave_fd > 2 {
                libc::close(slave_fd);
            }
            libc::setenv(c_wrapped_key.as_ptr(), c_wrapped_val.as_ptr(), 1);
            libc::setenv(c_sid_key.as_ptr(), c_sid_val.as_ptr(), 1);
            let child_pid = libc::getpid();
            let spid_len = format_i32_to_cstr(child_pid, &mut spid_buf);
            if spid_len > 0 {
                libc::setenv(
                    c_spid_key.as_ptr(),
                    spid_buf.as_ptr().cast::<libc::c_char>(),
                    1,
                );
            }
            if let Some((ref k, ref v)) = c_tty_pair {
                libc::setenv(k.as_ptr(), v.as_ptr(), 1);
            }
            libc::execvp(c_shell.as_ptr(), args.as_ptr());
            libc::_exit(127);
        }
    }

    // Parent process
    SIGWINCH_RECEIVED.store(false, Ordering::Relaxed);
    TERM_SIGNAL_RECEIVED.store(0, Ordering::Relaxed);
    // SAFETY: `slave_fd` is closed in the parent; `sigaction` structs are zero-initialized with
    // `sigemptyset` masks, and both signal handlers only perform async-signal-safe atomic stores.
    unsafe {
        libc::close(slave_fd);
        let mut sa_winch: libc::sigaction = std::mem::zeroed();
        sa_winch.sa_sigaction = handle_sigwinch as *const () as usize;
        sa_winch.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa_winch.sa_mask);
        libc::sigaction(libc::SIGWINCH, &sa_winch, std::ptr::null_mut());

        // Interrupt poll(2) cleanly on SIGHUP/SIGTERM so RawModeGuard, .screen cleanup, and SessionExit always run
        let mut sa_term: libc::sigaction = std::mem::zeroed();
        sa_term.sa_sigaction = handle_term_signal as *const () as usize;
        sa_term.sa_flags = 0;
        libc::sigemptyset(&mut sa_term.sa_mask);
        libc::sigaction(libc::SIGHUP, &sa_term, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa_term, std::ptr::null_mut());
    }

    let _raw_guard = RawModeGuard::enter(libc::STDIN_FILENO);
    let mut parser = vt100::Parser::new(
        ws.ws_row.max(24),
        ws.ws_col.max(80),
        cfg.capture.pty_scrollback_lines,
    );
    let snap_path = pty_screen_file(paths, &session_id);

    // Bridge stdin <-> master_fd using poll(2) for ultra-low overhead.
    // SAFETY: `master_fd` is a valid open PTY master descriptor uniquely owned by `master_file`.
    let mut master_file = unsafe { fs::File::from_raw_fd(master_fd) };
    let mut stdin_buf = [0u8; 4096];
    let mut pty_buf = [0u8; 8192];
    let mut stdout = std::io::stdout();
    let mut dirty_screen = false;
    let mut outer_disconnected = false;

    loop {
        if TERM_SIGNAL_RECEIVED.swap(0, Ordering::Relaxed) != 0 {
            outer_disconnected = true;
            // SAFETY: `pid > 0` is our child process / session leader created via `setsid()`.
            unsafe {
                let _ = libc::kill(-pid, libc::SIGHUP);
                let _ = libc::kill(pid, libc::SIGHUP);
            }
            break;
        }

        if SIGWINCH_RECEIVED.swap(false, Ordering::Relaxed) {
            let new_ws = query_winsize(libc::STDIN_FILENO);
            // SAFETY: `master_fd` remains open via `master_file`, `new_ws` is valid, and `pid > 0`.
            unsafe {
                let _ = libc::ioctl(master_fd, libc::TIOCSWINSZ, &new_ws);
                let _ = libc::kill(pid, libc::SIGWINCH);
            }
            parser.set_size(new_ws.ws_row.max(24), new_ws.ws_col.max(80));
        }

        let mut fds = [
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: master_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let timeout_ms = if dirty_screen { 15 } else { 250 };
        // SAFETY: `fds` is a valid 2-element stack array of `pollfd` structs.
        let poll_rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if poll_rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if poll_rc == 0 && dirty_screen {
            flush_vt100_snapshot(&parser, &snap_path);
            dirty_screen = false;
            continue;
        }

        // Outer stdin -> child PTY master
        if (fds[0].revents & libc::POLLIN) != 0 {
            // SAFETY: `stdin_buf` is a valid mutable stack byte buffer of length `stdin_buf.len()`.
            let n = unsafe {
                libc::read(
                    libc::STDIN_FILENO,
                    stdin_buf.as_mut_ptr().cast::<libc::c_void>(),
                    stdin_buf.len(),
                )
            };
            if n > 0 {
                let _ = master_file.write_all(&stdin_buf[..n as usize]);
            } else if n == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EIO) {
                outer_disconnected = true;
                // SAFETY: `pid > 0` is our child process / session group.
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGHUP);
                    let _ = libc::kill(pid, libc::SIGHUP);
                }
                break;
            }
        } else if (fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            outer_disconnected = true;
            // SAFETY: `pid > 0` is our child process / session group.
            unsafe {
                let _ = libc::kill(-pid, libc::SIGHUP);
                let _ = libc::kill(pid, libc::SIGHUP);
            }
            break;
        }

        // Child PTY master -> outer stdout + VT100 parser
        if (fds[1].revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            match master_file.read(&mut pty_buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &pty_buf[..n];
                    let _ = stdout.write_all(chunk);
                    let _ = stdout.flush();
                    parser.process(chunk);
                    if !parser.screen().alternate_screen() {
                        // Immediately flush if newline or prompt escape seen, else mark dirty
                        if chunk.contains(&b'\n') || chunk.contains(&b'\x07') {
                            flush_vt100_snapshot(&parser, &snap_path);
                            dirty_screen = false;
                        } else {
                            dirty_screen = true;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    }

    // Close PTY master first so slave PTY receives kernel EOF/HUP before reaping child
    drop(master_file);
    let _ = fs::remove_file(&snap_path);

    let mut status: libc::c_int = 0;
    let reaped = if outer_disconnected {
        let mut child_done = false;
        for i in 0..40 {
            // SAFETY: `pid > 0` is our direct child and `&mut status` is a valid stack pointer.
            let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if rc != 0 {
                child_done = rc == pid;
                break;
            }
            if i == 25 {
                // SAFETY: `pid > 0` has not yet been reaped, so PID cannot have been recycled.
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGTERM);
                    let _ = libc::kill(pid, libc::SIGTERM);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        child_done
    } else {
        // SAFETY: `pid > 0` is our direct child and `&mut status` is a valid stack pointer.
        unsafe { libc::waitpid(pid, &mut status, 0) == pid }
    };

    // Idempotent fallback in case inner shell exited via signal without firing shell exit hook
    notify_session_exit_fast(paths, &session_id);

    let exit_code = if reaped && libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else {
        1
    };
    Ok(exit_code)
}

fn format_i32_to_cstr(mut val: i32, buf: &mut [u8; 32]) -> usize {
    if val <= 0 {
        return 0;
    }
    let mut tmp = [0u8; 32];
    let mut n = 0usize;
    while val > 0 && n < tmp.len() - 1 {
        tmp[n] = b'0' + (val % 10) as u8;
        val /= 10;
        n += 1;
    }
    for i in 0..n {
        buf[i] = tmp[n - 1 - i];
    }
    buf[n] = 0;
    n
}

fn flush_vt100_snapshot(parser: &vt100::Parser, snap_path: &std::path::Path) {
    let screen = parser.screen();
    if screen.alternate_screen() {
        return;
    }
    let contents = screen.contents();
    let tmp = snap_path.with_extension("tmp");
    if fs::write(&tmp, contents.as_bytes()).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        let _ = fs::rename(&tmp, snap_path);
    }
}
