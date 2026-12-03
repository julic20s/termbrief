use crate::config::{CaptureConfig, MemoryConfig};
use anyhow::{Context, Result};
use chrono::{Local, TimeZone};
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    #[default]
    Active,
    Running,
    Debugging,
    Succeeded,
    Idle,
}

impl SessionStatus {
    pub fn icon(&self) -> &'static str {
        match self {
            Self::Active => "⚡",
            Self::Running => "⏳",
            Self::Debugging => "🔴",
            Self::Succeeded => "🟢",
            Self::Idle => "💤",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Running => "running",
            Self::Debugging => "debugging",
            Self::Succeeded => "succeeded",
            Self::Idle => "idle",
        }
    }
}

/// L1: Compact structured rolling working memory (~150-250 tokens).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WorkingMemory {
    pub window_title: String,
    pub current_goal: String,
    pub workspace: String,
    pub status: SessionStatus,
    pub key_context: Vec<String>,
    pub open_errors: Vec<String>,
    pub episode_started_at: i64,
}

/// L0: Individual command delta event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandEvent {
    pub id: i64,
    pub session_id: String,
    pub command: String,
    pub cwd: String,
    pub git_branch: Option<String>,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub output_snippet: String,
    pub started_at: i64,
    pub summarized: bool,
}

/// L2: Archived historical phase / milestone when topic shifts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Episode {
    pub id: i64,
    pub session_id: String,
    pub started_at: i64,
    pub ended_at: i64,
    pub summary: String,
}

impl Episode {
    pub fn format_time_range(&self) -> String {
        let start = Local
            .timestamp_opt(self.started_at, 0)
            .single()
            .map(|dt| dt.format("%H:%M").to_string())
            .unwrap_or_else(|| "??:??".into());
        let end = Local
            .timestamp_opt(self.ended_at, 0)
            .single()
            .map(|dt| dt.format("%H:%M").to_string())
            .unwrap_or_else(|| "??:??".into());
        format!("[{} - {}]", start, end)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub shell: String,
    #[serde(default)]
    pub pid: Option<u32>,
    pub tty: Option<String>,
    pub term_program: Option<String>,
    pub pane_id: Option<String>,
    pub window_group_id: Option<String>,
    pub cwd: String,
    pub git_root: Option<String>,
    pub paused: bool,
    pub pinned_title: Option<String>,
    pub l1: WorkingMemory,
    pub last_payload: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub exited_at: Option<i64>,
}

const SESSION_SELECT_COLS: &str = "session_id, shell, pid, tty, term_program, pane_id, window_group_id, cwd, git_root, paused, pinned_title, l1_json, last_payload, created_at, updated_at, exited_at";

/// Extract embedded root PID from standard session IDs (`tbrief-<pid>-<ts>` or `tbrief-<shell>-<pid>-<ts>`).
pub fn extract_pid_from_session_id(session_id: &str) -> Option<u32> {
    let parts: Vec<&str> = session_id.split('-').collect();
    let pid_str = match parts.as_slice() {
        ["tbrief", pid_s, ts_s] if ts_s.chars().all(|c| c.is_ascii_digit()) => *pid_s,
        ["tbrief", _shell, pid_s, ts_s] if ts_s.chars().all(|c| c.is_ascii_digit()) => *pid_s,
        _ => return None,
    };
    pid_str.parse::<u32>().ok().filter(|&p| p > 0)
}

pub fn system_boot_time_secs() -> Option<i64> {
    static BOOT_TS: OnceLock<Option<i64>> = OnceLock::new();
    *BOOT_TS.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            let content = std::fs::read_to_string("/proc/stat").ok()?;
            for line in content.lines() {
                if let Some(rest) = line.strip_prefix("btime ") {
                    if let Ok(ts) = rest.trim().parse::<i64>() {
                        return Some(ts);
                    }
                }
            }
            None
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    })
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{}/stat", pid);
        let Ok(stat_content) = std::fs::read_to_string(&stat_path) else {
            return false;
        };
        if let Some(rparen) = stat_content.rfind(')') {
            let after = stat_content[rparen + 1..].trim_start();
            if after.starts_with('Z') || after.starts_with('X') {
                return false;
            }
        }
    }
    #[cfg(unix)]
    // SAFETY: Sending signal 0 via `kill(2)` performs an existence/permission check without
    // delivering a signal to `pid`.
    unsafe {
        if libc::kill(pid as libc::pid_t, 0) == 0 {
            true
        } else {
            let err = std::io::Error::last_os_error().raw_os_error();
            err != Some(libc::ESRCH) && err != Some(libc::EPERM)
        }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session: SessionRecord,
    pub l2_episodes: Vec<Episode>,
    pub recent_l0: Vec<CommandEvent>,
}

pub struct MemoryStore {
    conn: Connection,
    cfg: MemoryConfig,
}

impl MemoryStore {
    pub fn open(path: &Path, cfg: MemoryConfig) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open SQLite DB at {:?}", path))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let store = Self { conn, cfg };
        store.init_schema()?;
        Ok(store)
    }

    pub fn update_config(&mut self, cfg: MemoryConfig) {
        self.cfg = cfg;
    }

    fn init_schema(&self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sessions (
                session_id TEXT PRIMARY KEY,
                shell TEXT NOT NULL,
                pid INTEGER,
                tty TEXT,
                term_program TEXT,
                pane_id TEXT,
                window_group_id TEXT,
                cwd TEXT NOT NULL DEFAULT '',
                git_root TEXT,
                paused INTEGER NOT NULL DEFAULT 0,
                pinned_title TEXT,
                l1_json TEXT NOT NULL DEFAULT '{}',
                last_payload TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                exited_at INTEGER
            );

            CREATE TABLE IF NOT EXISTS l0_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                command TEXT NOT NULL,
                cwd TEXT NOT NULL,
                git_branch TEXT,
                exit_code INTEGER,
                duration_ms INTEGER,
                output_snippet TEXT NOT NULL DEFAULT '',
                started_at INTEGER NOT NULL,
                summarized INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY(session_id) REFERENCES sessions(session_id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_l0_session_sum
                ON l0_events(session_id, summarized, id);

            CREATE TABLE IF NOT EXISTS l2_episodes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                ended_at INTEGER NOT NULL,
                summary TEXT NOT NULL,
                FOREIGN KEY(session_id) REFERENCES sessions(session_id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_l2_session
                ON l2_episodes(session_id, id);
            "#,
        )?;

        // Live schema migration for existing SQLite databases created by earlier versions
        let mut existing_cols = std::collections::HashSet::new();
        {
            let mut stmt = self.conn.prepare("PRAGMA table_info(sessions)")?;
            let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
            for name in names.flatten() {
                existing_cols.insert(name);
            }
        }
        if !existing_cols.contains("pid") {
            self.conn
                .execute("ALTER TABLE sessions ADD COLUMN pid INTEGER", [])?;
        }
        if !existing_cols.contains("exited_at") {
            self.conn
                .execute("ALTER TABLE sessions ADD COLUMN exited_at INTEGER", [])?;
        }
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_sessions_active ON sessions(exited_at, updated_at DESC);",
        )?;

        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "upsert parameters map directly to sessions table columns"
    )]
    pub fn upsert_session(
        &self,
        session_id: &str,
        shell: &str,
        pid: Option<u32>,
        tty: Option<&str>,
        term_program: Option<&str>,
        pane_id: Option<&str>,
        window_group_id: Option<&str>,
        cwd: &str,
        git_root: Option<&str>,
    ) -> Result<SessionRecord> {
        let now = chrono::Utc::now().timestamp();
        // Prefer the explicit live shell/wrapper PID over any PID embedded in `session_id`,
        // because `session_id` may originate from a custom name or legacy/re-attached context.
        let resolved_input_pid = pid.or_else(|| extract_pid_from_session_id(session_id));
        if let Some(existing) = self.get_session(session_id)? {
            let resolved_pid = match existing.pid {
                Some(old_p) if is_pid_alive(old_p) => Some(old_p),
                _ => resolved_input_pid.or(existing.pid),
            };
            self.conn.execute(
                r#"
                UPDATE sessions
                SET shell = ?2,
                    pid = ?3,
                    tty = COALESCE(?4, tty),
                    term_program = COALESCE(?5, term_program),
                    pane_id = COALESCE(?6, pane_id),
                    window_group_id = COALESCE(?7, window_group_id),
                    cwd = CASE WHEN ?8 != '' THEN ?8 ELSE cwd END,
                    git_root = ?9,
                    updated_at = ?10,
                    exited_at = NULL
                WHERE session_id = ?1
                "#,
                params![
                    session_id,
                    shell,
                    resolved_pid.map(i64::from),
                    tty,
                    term_program,
                    pane_id,
                    window_group_id,
                    cwd,
                    git_root,
                    now
                ],
            )?;
            return Ok(self.get_session(session_id)?.unwrap_or(existing));
        }

        let initial_l1 = WorkingMemory {
            workspace: cwd.to_string(),
            episode_started_at: now,
            ..WorkingMemory::default()
        };
        let l1_json = serde_json::to_string(&initial_l1)?;
        self.conn.execute(
            r#"
            INSERT INTO sessions (
                session_id, shell, pid, tty, term_program, pane_id, window_group_id,
                cwd, git_root, paused, pinned_title, l1_json, created_at, updated_at, exited_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL, ?10, ?11, ?11, NULL)
            "#,
            params![
                session_id,
                shell,
                resolved_input_pid.map(i64::from),
                tty,
                term_program,
                pane_id,
                window_group_id,
                cwd,
                git_root,
                l1_json,
                now
            ],
        )?;
        self.get_session(session_id)?
            .context("Newly inserted session missing")
    }

    pub fn update_session_cwd(
        &self,
        session_id: &str,
        cwd: &str,
        git_root: Option<&str>,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.conn.execute(
            r#"
            UPDATE sessions
            SET cwd = CASE WHEN ?2 != '' THEN ?2 ELSE cwd END,
                git_root = ?3,
                updated_at = ?4
            WHERE session_id = ?1 AND exited_at IS NULL
            "#,
            params![session_id, cwd, git_root, now],
        )?;
        Ok(())
    }

    pub fn mark_session_exited(&self, session_id: &str) -> Result<bool> {
        let Some(mut rec) = self.get_session(session_id)? else {
            return Ok(false);
        };
        if rec.exited_at.is_some() {
            return Ok(false);
        }
        let now = chrono::Utc::now().timestamp();
        if rec.l1.status == SessionStatus::Running {
            rec.l1.status = SessionStatus::Idle;
        }
        let l1_json = serde_json::to_string(&rec.l1)?;
        let changed = self.conn.execute(
            r#"
            UPDATE sessions
            SET exited_at = ?2, l1_json = ?3
            WHERE session_id = ?1 AND exited_at IS NULL
            "#,
            params![session_id, now, l1_json],
        )?;
        Ok(changed > 0)
    }

    /// Inspect all currently un-exited sessions and mark any whose owning process or TTY
    /// no longer exists (e.g. after `kill -9`, terminal crash, or OS reboot) as exited.
    pub fn reap_dead_sessions(&self) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT {} FROM sessions WHERE exited_at IS NULL",
            SESSION_SELECT_COLS
        );
        let candidates = {
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt
                .query_map([], Self::map_session_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };

        let boot_ts = system_boot_time_secs();
        let mut reaped = Vec::new();

        for rec in candidates {
            let pre_boot =
                boot_ts.is_some_and(|b| rec.updated_at + 2 < b && rec.created_at + 2 < b);

            let pid_opt = rec
                .pid
                .or_else(|| extract_pid_from_session_id(&rec.session_id));

            let is_dead = if pre_boot {
                true
            } else if let Some(pid) = pid_opt {
                !is_pid_alive(pid)
            } else if let Some(ref tty) = rec.tty {
                !tty.is_empty() && !Path::new(tty).exists()
            } else {
                false
            };

            if is_dead {
                if self.mark_session_exited(&rec.session_id)? {
                    reaped.push(rec.session_id);
                }
            } else if rec.pid.is_none() {
                if let Some(inferred) = pid_opt {
                    let _ = self.conn.execute(
                        "UPDATE sessions SET pid = ?2 WHERE session_id = ?1 AND pid IS NULL",
                        params![rec.session_id, i64::from(inferred)],
                    );
                }
            }
        }

        Ok(reaped)
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionRecord>> {
        let sql = format!(
            "SELECT {} FROM sessions WHERE session_id = ?1",
            SESSION_SELECT_COLS
        );
        self.conn
            .query_row(&sql, params![session_id], Self::map_session_row)
            .optional()
            .map_err(Into::into)
    }

    fn map_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
        let l1_str: String = row.get(11)?;
        let l1: WorkingMemory = serde_json::from_str(&l1_str).unwrap_or_default();
        Ok(SessionRecord {
            session_id: row.get(0)?,
            shell: row.get(1)?,
            pid: row
                .get::<_, Option<i64>>(2)?
                .and_then(|p| u32::try_from(p).ok()),
            tty: row.get(3)?,
            term_program: row.get(4)?,
            pane_id: row.get(5)?,
            window_group_id: row.get(6)?,
            cwd: row.get(7)?,
            git_root: row.get(8)?,
            paused: row.get::<_, i64>(9)? != 0,
            pinned_title: row.get(10)?,
            l1,
            last_payload: row.get(12)?,
            created_at: row.get(13)?,
            updated_at: row.get(14)?,
            exited_at: row.get(15)?,
        })
    }

    pub fn set_paused(&self, session_id: &str, paused: bool) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.conn.execute(
            "UPDATE sessions SET paused = ?2, updated_at = ?3 WHERE session_id = ?1",
            params![session_id, i64::from(paused), now],
        )?;
        Ok(())
    }

    pub fn set_pinned_title(&self, session_id: &str, pinned: Option<&str>) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.conn.execute(
            "UPDATE sessions SET pinned_title = ?2, updated_at = ?3 WHERE session_id = ?1",
            params![session_id, pinned, now],
        )?;
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "insert parameters map directly to l0_events table columns"
    )]
    pub fn insert_l0_event(
        &self,
        session_id: &str,
        command: &str,
        cwd: &str,
        git_branch: Option<&str>,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
        output_snippet: &str,
        started_at: i64,
    ) -> Result<i64> {
        let now = chrono::Utc::now().timestamp();
        self.conn.execute(
            r#"
            INSERT INTO l0_events (
                session_id, command, cwd, git_branch, exit_code, duration_ms, output_snippet, started_at, summarized
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)
            "#,
            params![
                session_id,
                command,
                cwd,
                git_branch,
                exit_code,
                duration_ms.map(|d| d as i64),
                output_snippet,
                started_at
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.conn.execute(
            "UPDATE sessions SET updated_at = ?2 WHERE session_id = ?1",
            params![session_id, now],
        )?;
        self.enforce_l0_cap(session_id)?;
        Ok(id)
    }

    pub fn finish_l0_event(
        &self,
        event_id: i64,
        exit_code: i32,
        duration_ms: u64,
        output_snippet: &str,
    ) -> Result<()> {
        self.conn.execute(
            r#"
            UPDATE l0_events
            SET exit_code = ?2, duration_ms = ?3, output_snippet = ?4, summarized = 0
            WHERE id = ?1
            "#,
            params![event_id, exit_code, duration_ms as i64, output_snippet],
        )?;
        Ok(())
    }

    pub fn update_l0_output(&self, event_id: i64, output_snippet: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE l0_events SET output_snippet = ?2 WHERE id = ?1",
            params![event_id, output_snippet],
        )?;
        Ok(())
    }

    fn enforce_l0_cap(&self, session_id: &str) -> Result<()> {
        let keep = self.cfg.max_l0_events.max(10) as i64;
        self.conn.execute(
            r#"
            DELETE FROM l0_events
            WHERE session_id = ?1
              AND id NOT IN (
                  SELECT id FROM l0_events
                  WHERE session_id = ?1
                  ORDER BY id DESC
                  LIMIT ?2
              )
            "#,
            params![session_id, keep],
        )?;
        Ok(())
    }

    pub fn get_unsummarized_l0(&self, session_id: &str) -> Result<Vec<CommandEvent>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, session_id, command, cwd, git_branch, exit_code, duration_ms,
                   output_snippet, started_at, summarized
            FROM l0_events
            WHERE session_id = ?1 AND summarized = 0
            ORDER BY id ASC
            "#,
        )?;
        let rows = stmt
            .query_map(params![session_id], Self::map_l0_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_recent_l0(&self, session_id: &str, limit: usize) -> Result<Vec<CommandEvent>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, session_id, command, cwd, git_branch, exit_code, duration_ms,
                   output_snippet, started_at, summarized
            FROM (
                SELECT * FROM l0_events
                WHERE session_id = ?1
                ORDER BY id DESC
                LIMIT ?2
            )
            ORDER BY id ASC
            "#,
        )?;
        let rows = stmt
            .query_map(params![session_id, limit as i64], Self::map_l0_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn map_l0_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CommandEvent> {
        Ok(CommandEvent {
            id: row.get(0)?,
            session_id: row.get(1)?,
            command: row.get(2)?,
            cwd: row.get(3)?,
            git_branch: row.get(4)?,
            exit_code: row.get(5)?,
            duration_ms: row.get::<_, Option<i64>>(6)?.map(|d| d.max(0) as u64),
            output_snippet: row.get(7)?,
            started_at: row.get(8)?,
            summarized: row.get::<_, i64>(9)? != 0,
        })
    }

    pub fn commit_l1_transition(
        &mut self,
        session_id: &str,
        mut new_l1: WorkingMemory,
        archived_episode: Option<(i64, String)>,
        consumed_l0_ids: &[i64],
        last_payload: &str,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let tx = self.conn.transaction()?;

        if let Some((ep_start, summary)) = archived_episode {
            let trimmed = summary.trim();
            if !trimmed.is_empty() {
                tx.execute(
                    r#"
                    INSERT INTO l2_episodes (session_id, started_at, ended_at, summary)
                    VALUES (?1, ?2, ?3, ?4)
                    "#,
                    params![session_id, ep_start, now, trimmed],
                )?;
                // Enforce L2 cap
                let keep_l2 = self.cfg.max_l2_episodes.max(10) as i64;
                tx.execute(
                    r#"
                    DELETE FROM l2_episodes
                    WHERE session_id = ?1
                      AND id NOT IN (
                          SELECT id FROM l2_episodes
                          WHERE session_id = ?1
                          ORDER BY id DESC
                          LIMIT ?2
                      )
                    "#,
                    params![session_id, keep_l2],
                )?;
            }
            new_l1.episode_started_at = now;
        } else if new_l1.episode_started_at == 0 {
            new_l1.episode_started_at = now;
        }

        let l1_json = serde_json::to_string(&new_l1)?;
        tx.execute(
            r#"
            UPDATE sessions
            SET l1_json = ?2, last_payload = ?3, updated_at = ?4
            WHERE session_id = ?1
            "#,
            params![session_id, l1_json, last_payload, now],
        )?;

        for &id in consumed_l0_ids {
            tx.execute(
                // Keep running commands (`exit_code IS NULL`) unsummarized until completion
                "UPDATE l0_events SET summarized = 1 WHERE id = ?1 AND exit_code IS NOT NULL",
                params![id],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    pub fn get_l2_episodes(&self, session_id: &str) -> Result<Vec<Episode>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, session_id, started_at, ended_at, summary
            FROM l2_episodes
            WHERE session_id = ?1
            ORDER BY id ASC
            "#,
        )?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                Ok(Episode {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    started_at: row.get(2)?,
                    ended_at: row.get(3)?,
                    summary: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_snapshot(&self, session_id: &str) -> Result<Option<SessionSnapshot>> {
        let Some(session) = self.get_session(session_id)? else {
            return Ok(None);
        };
        let l2_episodes = self.get_l2_episodes(session_id)?;
        let recent_l0 = self.get_recent_l0(session_id, 12)?;
        Ok(Some(SessionSnapshot {
            session,
            l2_episodes,
            recent_l0,
        }))
    }

    pub fn list_active_sessions(&self, max_age_secs: i64) -> Result<Vec<SessionRecord>> {
        let cutoff = chrono::Utc::now().timestamp() - max_age_secs;
        let sql = format!(
            "SELECT {} FROM sessions WHERE exited_at IS NULL AND updated_at >= ?1 ORDER BY updated_at DESC",
            SESSION_SELECT_COLS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![cutoff], Self::map_session_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_sibling_panes(&self, window_group_id: &str) -> Result<Vec<SessionRecord>> {
        let cutoff = chrono::Utc::now().timestamp() - 86400;
        let sql = format!(
            "SELECT {} FROM sessions WHERE window_group_id = ?1 AND exited_at IS NULL AND updated_at >= ?2 ORDER BY updated_at DESC",
            SESSION_SELECT_COLS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![window_group_id, cutoff], Self::map_session_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn prune_expired(&self) -> Result<usize> {
        if self.cfg.retention_days == 0 {
            return Ok(0);
        }
        let cutoff = chrono::Utc::now().timestamp() - (self.cfg.retention_days as i64 * 86400);
        let deleted = self.conn.execute(
            "DELETE FROM sessions WHERE updated_at < ?1",
            params![cutoff],
        )?;
        Ok(deleted)
    }
}

/// Strip residual ANSI escape codes and smart-truncate command output (head + error highlights + tail).
pub fn compact_command_output(raw: &str, cfg: &CaptureConfig) -> String {
    static ANSI_RE: OnceLock<Regex> = OnceLock::new();
    static DIAG_RE: OnceLock<Regex> = OnceLock::new();

    if raw.trim().is_empty() {
        return String::new();
    }

    let ansi_re = ANSI_RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-_]")
            .expect("valid static ANSI_RE regex")
    });
    let diag_re = DIAG_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(error|err!|panic|fatal|exception|traceback|failed|denied|timeout)\b")
            .expect("valid static DIAG_RE regex")
    });

    let stripped = ansi_re.replace_all(raw, "");
    let lines: Vec<&str> = stripped
        .lines()
        .map(|l| l.trim_end())
        .filter(|l| !l.trim().is_empty())
        .collect();

    if lines.is_empty() {
        return String::new();
    }

    let assembled = if lines.len() <= cfg.max_lines_per_cmd {
        lines.join("\n")
    } else {
        let head_n = cfg.head_lines.min(lines.len());
        let tail_n = cfg.tail_lines.min(lines.len().saturating_sub(head_n));
        let mid_start = head_n;
        let mid_end = lines.len().saturating_sub(tail_n);

        let mut out_lines: Vec<String> = lines[..head_n].iter().map(|s| (*s).to_string()).collect();

        if mid_end > mid_start {
            let mut diag_picked = Vec::new();
            for &line in &lines[mid_start..mid_end] {
                if diag_re.is_match(line) {
                    diag_picked.push(line.to_string());
                    if diag_picked.len() >= 8 {
                        break;
                    }
                }
            }
            let omitted = (mid_end - mid_start).saturating_sub(diag_picked.len());
            out_lines.push(format!("... [omitted {} lines] ...", omitted));
            out_lines.extend(diag_picked);
        }

        out_lines.extend(lines[mid_end..].iter().map(|s| (*s).to_string()));
        out_lines.join("\n")
    };

    truncate_chars(&assembled, cfg.max_chars_per_cmd)
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let half = max_chars / 2;
    let prefix: String = s.chars().take(half).collect();
    let suffix: String = s
        .chars()
        .skip(count.saturating_sub(max_chars - half))
        .collect();
    format!("{}\n... [truncated] ...\n{}", prefix, suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_l0_l1_l2_lifecycle() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let mut store = MemoryStore::open(&db_path, MemoryConfig::default()).unwrap();

        store
            .upsert_session(
                "sess-1",
                "zsh",
                Some(std::process::id()),
                Some("/dev/pts/1"),
                Some("xterm-256color"),
                None,
                None,
                "/home/user/proj-a",
                Some("/home/user/proj-a"),
            )
            .unwrap();

        let ev1 = store
            .insert_l0_event(
                "sess-1",
                "cargo test",
                "~/proj-a",
                Some("main"),
                Some(101),
                Some(1420),
                "test auth::login ... FAILED",
                1700000000,
            )
            .unwrap();

        let unsummarized = store.get_unsummarized_l0("sess-1").unwrap();
        assert_eq!(unsummarized.len(), 1);

        let new_l1 = WorkingMemory {
            window_title: "修复登录单测".into(),
            current_goal: "修复 auth::login 失败用例".into(),
            workspace: "~/proj-a".into(),
            status: SessionStatus::Debugging,
            key_context: vec!["cargo test".into()],
            open_errors: vec!["auth::login FAILED".into()],
            episode_started_at: 1700000000,
        };

        store
            .commit_l1_transition("sess-1", new_l1, None, &[ev1], "payload-1")
            .unwrap();
        assert!(store.get_unsummarized_l0("sess-1").unwrap().is_empty());

        // Simulate topic shift to proj-b archiving L2 episode
        let shifted_l1 = WorkingMemory {
            window_title: "部署 Nginx 配置".into(),
            current_goal: "配置反向代理".into(),
            workspace: "~/infra".into(),
            status: SessionStatus::Active,
            key_context: vec!["nginx.conf".into()],
            open_errors: vec![],
            episode_started_at: 1700000500,
        };
        store
            .commit_l1_transition(
                "sess-1",
                shifted_l1,
                Some((1700000000, "完成 proj-a auth::login 单测修复".into())),
                &[],
                "payload-2",
            )
            .unwrap();

        let snap = store.get_snapshot("sess-1").unwrap().unwrap();
        assert_eq!(snap.session.l1.window_title, "部署 Nginx 配置");
        assert_eq!(snap.l2_episodes.len(), 1);
        assert!(snap.l2_episodes[0].summary.contains("auth::login"));
    }

    #[test]
    fn test_extract_pid_from_session_id() {
        assert_eq!(
            extract_pid_from_session_id("tbrief-1545143-1796199017034"),
            Some(1545143)
        );
        assert_eq!(
            extract_pid_from_session_id("tbrief-zsh-1471702-1796190233"),
            Some(1471702)
        );
        assert_eq!(
            extract_pid_from_session_id("tbrief-bash-4242-1700000000"),
            Some(4242)
        );
        assert_eq!(extract_pid_from_session_id("custom-session-name"), None);
        assert_eq!(extract_pid_from_session_id("tbrief-0-1700000000"), None);
    }

    #[test]
    fn test_session_exit_and_dead_pid_reaping_with_legacy_migration() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("legacy.db");

        // 1. Seed a legacy v0.1.0 schema without `pid` or `exited_at` columns
        {
            let raw_conn = Connection::open(&db_path).unwrap();
            raw_conn
                .execute_batch(
                    r#"
                    CREATE TABLE sessions (
                        session_id TEXT PRIMARY KEY,
                        shell TEXT NOT NULL,
                        tty TEXT,
                        term_program TEXT,
                        pane_id TEXT,
                        window_group_id TEXT,
                        cwd TEXT NOT NULL DEFAULT '',
                        git_root TEXT,
                        paused INTEGER NOT NULL DEFAULT 0,
                        pinned_title TEXT,
                        l1_json TEXT NOT NULL DEFAULT '{}',
                        last_payload TEXT,
                        created_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    "#,
                )
                .unwrap();

            let now = chrono::Utc::now().timestamp();
            let running_l1 = serde_json::to_string(&WorkingMemory {
                window_title: "已关闭窗口".into(),
                status: SessionStatus::Running,
                ..WorkingMemory::default()
            })
            .unwrap();
            let live_sid = format!("tbrief-{}-1796199000000", std::process::id());

            raw_conn
                .execute(
                    "INSERT INTO sessions (session_id, shell, cwd, l1_json, created_at, updated_at) VALUES (?1, 'zsh', '~/dead', ?2, ?3, ?3)",
                    params!["tbrief-99999999-1796198000000", running_l1, now],
                )
                .unwrap();
            raw_conn
                .execute(
                    "INSERT INTO sessions (session_id, shell, cwd, l1_json, created_at, updated_at) VALUES (?1, 'zsh', '~/alive', '{}', ?2, ?2)",
                    params![live_sid, now],
                )
                .unwrap();
        }

        // 2. Open with MemoryStore (triggers automatic ALTER TABLE migration) and reap dead sessions
        let store = MemoryStore::open(&db_path, MemoryConfig::default()).unwrap();
        let reaped = store.reap_dead_sessions().unwrap();
        assert_eq!(reaped, vec!["tbrief-99999999-1796198000000".to_string()]);

        // Dead session should no longer appear in active list, and its Running status converged to Idle
        let active = store.list_active_sessions(86400).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].cwd, "~/alive");

        let dead_snap = store
            .get_snapshot("tbrief-99999999-1796198000000")
            .unwrap()
            .unwrap();
        assert!(dead_snap.session.exited_at.is_some());
        assert_eq!(dead_snap.session.l1.status, SessionStatus::Idle);

        // 3. Explicit SessionExit hides the live session from active & sibling lists, while upsert revives it
        let live_sid = active[0].session_id.clone();
        assert!(store.mark_session_exited(&live_sid).unwrap());
        assert!(store.list_active_sessions(86400).unwrap().is_empty());

        store
            .upsert_session(
                &live_sid,
                "zsh",
                Some(std::process::id()),
                None,
                None,
                None,
                Some("@1"),
                "~/alive",
                None,
            )
            .unwrap();
        assert_eq!(store.list_active_sessions(86400).unwrap().len(), 1);
        assert_eq!(store.list_sibling_panes("@1").unwrap().len(), 1);
    }

    #[test]
    fn test_upsert_session_prefers_explicit_live_pid_over_session_id_pid() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("pid_override.db");
        let store = MemoryStore::open(&db_path, MemoryConfig::default()).unwrap();

        let live_pid = std::process::id();
        let stale_sid = "tbrief-zsh-99999999-1796198000";
        let rec = store
            .upsert_session(
                stale_sid,
                "zsh",
                Some(live_pid),
                Some("/dev/pts/1"),
                Some("vscode"),
                None,
                None,
                "~/workspace",
                None,
            )
            .unwrap();
        assert_eq!(rec.pid, Some(live_pid));

        let reaped = store.reap_dead_sessions().unwrap();
        assert!(reaped.is_empty());
        assert_eq!(store.list_active_sessions(86400).unwrap().len(), 1);
    }
}
