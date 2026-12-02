pub mod pty_wrap;

use crate::config::{AppPaths, CaptureMode, TitleConfig, TmuxTarget};
use crate::memory::SessionStatus;
use anyhow::Result;
use std::ffi::CStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use tokio::process::Command;
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalKind {
    Tmux,
    WezTerm,
    Kitty,
    Zellij,
    Generic,
}

impl TerminalKind {
    pub fn from_name(name: Option<&str>, pane_id: Option<&str>) -> Self {
        let lower = name.unwrap_or("").to_ascii_lowercase();
        if lower.contains("tmux") || pane_id.is_some_and(|p| p.starts_with('%')) {
            Self::Tmux
        } else if lower.contains("wezterm") {
            Self::WezTerm
        } else if lower.contains("kitty") {
            Self::Kitty
        } else if lower.contains("zellij") {
            Self::Zellij
        } else {
            Self::Generic
        }
    }

    pub fn has_native_capture(&self) -> bool {
        matches!(
            self,
            Self::Tmux | Self::WezTerm | Self::Kitty | Self::Zellij
        )
    }
}

#[derive(Debug, Clone)]
pub struct DetectedTerminalEnv {
    pub kind: TerminalKind,
    pub term_program: String,
    pub tty: Option<String>,
    pub pane_id: Option<String>,
}

pub fn detect_current_terminal() -> DetectedTerminalEnv {
    let tty = current_tty_path();
    if let Ok(tmux_pane) = std::env::var("TMUX_PANE") {
        if !tmux_pane.is_empty() {
            return DetectedTerminalEnv {
                kind: TerminalKind::Tmux,
                term_program: "tmux".into(),
                tty,
                pane_id: Some(tmux_pane),
            };
        }
    }
    if let Ok(wez_pane) = std::env::var("WEZTERM_PANE") {
        if !wez_pane.is_empty() {
            return DetectedTerminalEnv {
                kind: TerminalKind::WezTerm,
                term_program: "wezterm".into(),
                tty,
                pane_id: Some(wez_pane),
            };
        }
    }
    if let Ok(kitty_win) = std::env::var("KITTY_WINDOW_ID") {
        if !kitty_win.is_empty() {
            return DetectedTerminalEnv {
                kind: TerminalKind::Kitty,
                term_program: "kitty".into(),
                tty,
                pane_id: Some(kitty_win),
            };
        }
    }
    if let Ok(zellij_pane) = std::env::var("ZELLIJ_PANE_ID") {
        if !zellij_pane.is_empty() {
            return DetectedTerminalEnv {
                kind: TerminalKind::Zellij,
                term_program: "zellij".into(),
                tty,
                pane_id: Some(zellij_pane),
            };
        }
    }

    let term_prog = std::env::var("TERM_PROGRAM")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("TERM").ok())
        .unwrap_or_else(|| "generic".into());

    DetectedTerminalEnv {
        kind: TerminalKind::Generic,
        term_program: term_prog,
        tty,
        pane_id: None,
    }
}

pub fn current_tty_path() -> Option<String> {
    if let Ok(outer) = std::env::var("TERMBRIEF_OUTER_TTY") {
        if !outer.trim().is_empty() {
            return Some(outer);
        }
    }
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        let mut buf = [0 as libc::c_char; 256];
        // SAFETY: `fd` is a standard stream descriptor; `ttyname_r` is thread-safe and writes
        // a NUL-terminated TTY path into caller-owned `buf` when returning 0.
        let ok = unsafe {
            libc::isatty(fd) == 1 && libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) == 0
        };
        if ok {
            // SAFETY: `ttyname_r` returned 0 above, so `buf` contains a valid NUL-terminated C string.
            let cstr = unsafe { CStr::from_ptr(buf.as_ptr()) };
            if let Ok(s) = cstr.to_str() {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// Resolve tmux window_id (e.g. `@1`) for multi-pane grouping when inside tmux.
pub async fn resolve_tmux_window_id(pane_id: &str) -> Option<String> {
    let out = Command::new("tmux")
        .args(["display-message", "-p", "-t", pane_id, "#{window_id}"])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Capture rendered visible/scrollback lines for a session according to CaptureMode.
pub async fn capture_session_screen(
    paths: &AppPaths,
    mode: CaptureMode,
    session_id: &str,
    term_program: Option<&str>,
    pane_id: Option<&str>,
) -> Option<String> {
    if mode == CaptureMode::Telemetry {
        return None;
    }

    // 1. Check built-in VT100 PTY wrapper snapshot first (if running inside `tbrief wrap`)
    if matches!(mode, CaptureMode::Auto | CaptureMode::Pty) {
        let pty_snap = pty_screen_file(paths, session_id);
        if pty_snap.exists() {
            if let Ok(content) = fs::read_to_string(&pty_snap) {
                if !content.trim().is_empty() {
                    return Some(content);
                }
            }
        }
    }

    // 2. Query native multiplexer / terminal emulator API
    let kind = TerminalKind::from_name(term_program, pane_id);
    match kind {
        TerminalKind::Tmux => {
            let pane = pane_id?;
            let out = Command::new("tmux")
                .args(["capture-pane", "-p", "-J", "-t", pane, "-S", "-160"])
                .output()
                .await
                .ok()?;
            if out.status.success() {
                Some(String::from_utf8_lossy(&out.stdout).into_owned())
            } else {
                None
            }
        }
        TerminalKind::WezTerm => {
            let pane = pane_id?;
            let out = Command::new("wezterm")
                .args(["cli", "get-text", "--pane-id", pane, "--start-line", "-160"])
                .output()
                .await
                .ok()?;
            if out.status.success() {
                Some(String::from_utf8_lossy(&out.stdout).into_owned())
            } else {
                None
            }
        }
        TerminalKind::Kitty => {
            let win_id = pane_id?;
            let match_arg = format!("id:{}", win_id);
            let out = Command::new("kitty")
                .args(["@", "get-text", "--match", &match_arg, "--extent", "screen"])
                .output()
                .await
                .ok()?;
            if out.status.success() {
                Some(String::from_utf8_lossy(&out.stdout).into_owned())
            } else {
                None
            }
        }
        TerminalKind::Zellij => {
            let tmp = paths
                .runtime_dir
                .join(format!("zellij-dump-{}.txt", session_id));
            let status = Command::new("zellij")
                .args(["action", "dump-screen", &tmp.to_string_lossy()])
                .status()
                .await
                .ok()?;
            if status.success() {
                let text = fs::read_to_string(&tmp).ok();
                let _ = fs::remove_file(&tmp);
                text
            } else {
                None
            }
        }
        TerminalKind::Generic => None,
    }
}

pub fn pty_screen_file(paths: &AppPaths, session_id: &str) -> std::path::PathBuf {
    paths
        .runtime_dir
        .join("pty")
        .join(format!("{}.screen", sanitize_filename(session_id)))
}

pub fn cached_title_file(paths: &AppPaths, session_id: &str) -> std::path::PathBuf {
    paths
        .runtime_dir
        .join("titles")
        .join(format!("{}.title", sanitize_filename(session_id)))
}

fn sanitize_filename(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Extract newly produced lines between `before` screen snapshot and `after` screen snapshot.
pub fn compute_screen_delta(before: Option<&str>, after: &str, cmd: &str) -> String {
    let after_lines: Vec<&str> = after.lines().map(|l| l.trim_end()).collect();

    // Trim trailing empty lines
    let mut end_idx = after_lines.len();
    while end_idx > 0 && after_lines[end_idx - 1].trim().is_empty() {
        end_idx -= 1;
    }
    if end_idx == 0 {
        return String::new();
    }
    let after_trimmed = &after_lines[..end_idx];

    let mut start_idx = 0usize;
    if let Some(prev) = before {
        let prev_non_empty: Vec<&str> = prev
            .lines()
            .map(|l| l.trim_end())
            .filter(|l| !l.trim().is_empty())
            .collect();

        let after_non_empty_positions: Vec<(usize, &str)> = after_trimmed
            .iter()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
            .map(|(i, &l)| (i, l))
            .collect();

        // Try matching the tail of `before` (and also dropping up to 2 mutable prompt lines, e.g. Powerlevel10k transient prompt)
        for drop_tail in 0..=2 {
            if prev_non_empty.len() <= drop_tail {
                break;
            }
            let candidate_prev = &prev_non_empty[..prev_non_empty.len() - drop_tail];
            for anchor_len in (1..=3.min(candidate_prev.len())).rev() {
                let anchor = &candidate_prev[candidate_prev.len() - anchor_len..];
                if after_non_empty_positions.len() >= anchor_len {
                    for pos in (0..=after_non_empty_positions.len() - anchor_len).rev() {
                        let window_matches = (0..anchor_len).all(|k| {
                            let after_line = after_non_empty_positions[pos + k].1;
                            let anchor_line = anchor[k];
                            if k + 1 == anchor_len && drop_tail == 0 {
                                // Last line of `before` may be a prompt prefix onto which the command was typed
                                after_line == anchor_line || after_line.starts_with(anchor_line)
                            } else {
                                after_line == anchor_line
                            }
                        });
                        if window_matches {
                            start_idx = after_non_empty_positions[pos + anchor_len - 1].0 + 1;
                            break;
                        }
                    }
                }
                if start_idx > 0 {
                    break;
                }
            }
            if start_idx > 0 {
                break;
            }
        }
    }

    if start_idx >= after_trimmed.len() {
        return String::new();
    }

    let mut delta: Vec<&str> = after_trimmed[start_idx..].to_vec();

    // Remove the echoed command prompt line at the start of delta if present
    let first_cmd_line = cmd.lines().next().unwrap_or("").trim();
    if !first_cmd_line.is_empty() {
        if let Some(first_non_empty) = delta.iter().position(|l| !l.trim().is_empty()) {
            if delta[first_non_empty].contains(first_cmd_line) {
                delta.drain(..=first_non_empty);
            }
        }
    }

    delta.join("\n").trim().to_string()
}

/// Sanitize and format terminal title respecting CJK character display width.
pub fn format_window_title(raw_title: &str, status: SessionStatus, cfg: &TitleConfig) -> String {
    // Strip control chars & escape sequences to prevent terminal escape injection
    let safe_core: String = raw_title
        .chars()
        .filter(|c| !c.is_control() && *c != '\x1b')
        .collect::<String>()
        .trim()
        .to_string();

    if safe_core.is_empty() {
        return String::new();
    }

    let rendered = if cfg.show_status_icon {
        cfg.template
            .replace("{icon}", status.icon())
            .replace("{status}", status.as_str())
            .replace("{title}", &safe_core)
    } else {
        safe_core
    };

    truncate_display_width(rendered.trim(), cfg.max_width.max(8))
}

pub fn truncate_display_width(s: &str, max_width: usize) -> String {
    let mut width = 0usize;
    let mut out = String::new();
    let mut truncated = false;

    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(1);
        if width + cw > max_width {
            truncated = true;
            break;
        }
        width += cw;
        out.push(ch);
    }

    if truncated && !out.is_empty() {
        // Pop 1 char if needed to fit ellipsis `…`
        if width >= max_width {
            out.pop();
        }
        out.push('…');
    }
    out
}

/// Apply title across cached runtime file, native multiplexer IPC, and atomic TTY OSC 0/1/2.
pub async fn apply_terminal_title(
    paths: &AppPaths,
    cfg: &TitleConfig,
    session_id: &str,
    term_program: Option<&str>,
    pane_id: Option<&str>,
    tty: Option<&str>,
    formatted_title: &str,
) -> Result<()> {
    if !cfg.enabled || formatted_title.is_empty() {
        return Ok(());
    }

    // 1. Persist cached title for instant zero-fork Zsh precmd restoration
    let cache_path = cached_title_file(paths, session_id);
    if let Some(parent) = cache_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&cache_path, formatted_title);

    // 2. Dispatch to multiplexer / terminal native API if applicable
    let kind = TerminalKind::from_name(term_program, pane_id);
    match kind {
        TerminalKind::Tmux => {
            if let Some(pane) = pane_id {
                let _ = Command::new("tmux")
                    .args([
                        "set-option",
                        "-p",
                        "-q",
                        "-t",
                        pane,
                        "@termbrief_title",
                        formatted_title,
                    ])
                    .status()
                    .await;
                if matches!(cfg.tmux_target, TmuxTarget::Pane | TmuxTarget::Both) {
                    let _ = Command::new("tmux")
                        .args(["select-pane", "-t", pane, "-T", formatted_title])
                        .status()
                        .await;
                }
                if matches!(cfg.tmux_target, TmuxTarget::Window | TmuxTarget::Both) {
                    let _ = Command::new("tmux")
                        .args(["rename-window", "-t", pane, formatted_title])
                        .status()
                        .await;
                }
                return Ok(());
            }
        }
        TerminalKind::WezTerm => {
            if let Some(pane) = pane_id {
                let _ = Command::new("wezterm")
                    .args(["cli", "set-tab-title", "--pane-id", pane, formatted_title])
                    .status()
                    .await;
            }
        }
        TerminalKind::Kitty => {
            if let Some(win_id) = pane_id {
                let match_arg = format!("id:{}", win_id);
                let _ = Command::new("kitty")
                    .args(["@", "set-tab-title", "--match", &match_arg, formatted_title])
                    .status()
                    .await;
            }
        }
        TerminalKind::Zellij => {
            let _ = Command::new("zellij")
                .args(["action", "rename-pane", formatted_title])
                .status()
                .await;
        }
        TerminalKind::Generic => {}
    }

    // 3. Atomic OSC 0/1/2 write directly to the session TTY slave device
    if let Some(tty_path) = tty {
        let _ = write_osc_title_to_tty(Path::new(tty_path), formatted_title);
    }

    Ok(())
}

pub fn write_osc_title_to_tty(tty_path: &Path, title: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if !tty_path.exists() {
            return Ok(());
        }
        let safe: String = title
            .chars()
            .filter(|c| !c.is_control() && *c != '\x1b')
            .collect();
        // OSC 0 sets icon+window, OSC 1 sets tab/icon, OSC 2 sets window title
        let payload = format!("\x1b]0;{0}\x07\x1b]1;{0}\x07\x1b]2;{0}\x07", safe);
        let mut file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(tty_path)?;
        file.write_all(payload.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_screen_delta_with_anchor() {
        let before = "jncai@host:~/proj$ ls\nCargo.toml  src\njncai@host:~/proj$ ";
        let after = "jncai@host:~/proj$ ls\nCargo.toml  src\njncai@host:~/proj$ cargo check\n    Checking termbrief v0.1.0\n    Finished dev target\n";
        let delta = compute_screen_delta(Some(before), after, "cargo check");
        assert!(delta.contains("Checking termbrief v0.1.0"));
        assert!(delta.contains("Finished dev target"));
        assert!(!delta.contains("Cargo.toml  src"));
    }

    #[test]
    fn test_cjk_title_width_truncation() {
        let cfg = TitleConfig {
            max_width: 16,
            template: "{icon} {title}".into(),
            show_status_icon: true,
            ..TitleConfig::default()
        };
        let t = format_window_title(
            "排查数据库连接池泄漏超时问题",
            SessionStatus::Debugging,
            &cfg,
        );
        assert!(t.ends_with('…'));
        assert!(t.contains("🔴"));
    }
}
