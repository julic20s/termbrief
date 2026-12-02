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
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_session(
        &self,
        session_id: &str,
        shell: &str,
        tty: Option<&str>,
        term_program: Option<&str>,
        pane_id: Option<&str>,
        window_group_id: Option<&str>,
        cwd: &str,
        git_root: Option<&str>,
    ) -> Result<SessionRecord> {
        let now = chrono::Utc::now().timestamp();
        if let Some(existing) = self.get_session(session_id)? {
            self.conn.execute(
                r#"
                UPDATE sessions
                SET shell = ?2,
                    tty = COALESCE(?3, tty),
                    term_program = COALESCE(?4, term_program),
                    pane_id = COALESCE(?5, pane_id),
                    window_group_id = COALESCE(?6, window_group_id),
                    cwd = CASE WHEN ?7 != '' THEN ?7 ELSE cwd END,
                    git_root = ?8,
                    updated_at = ?9
                WHERE session_id = ?1
                "#,
                params![
                    session_id,
                    shell,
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
                session_id, shell, tty, term_program, pane_id, window_group_id,
                cwd, git_root, paused, pinned_title, l1_json, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, NULL, ?9, ?10, ?10)
            "#,
            params![
                session_id,
                shell,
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

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionRecord>> {
        self.conn
            .query_row(
                r#"
                SELECT session_id, shell, tty, term_program, pane_id, window_group_id,
                       cwd, git_root, paused, pinned_title, l1_json, last_payload,
                       created_at, updated_at
                FROM sessions
                WHERE session_id = ?1
                "#,
                params![session_id],
                Self::map_session_row,
            )
            .optional()
            .map_err(Into::into)
    }

    fn map_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
        let l1_str: String = row.get(10)?;
        let l1: WorkingMemory = serde_json::from_str(&l1_str).unwrap_or_default();
        Ok(SessionRecord {
            session_id: row.get(0)?,
            shell: row.get(1)?,
            tty: row.get(2)?,
            term_program: row.get(3)?,
            pane_id: row.get(4)?,
            window_group_id: row.get(5)?,
            cwd: row.get(6)?,
            git_root: row.get(7)?,
            paused: row.get::<_, i64>(8)? != 0,
            pinned_title: row.get(9)?,
            l1,
            last_payload: row.get(11)?,
            created_at: row.get(12)?,
            updated_at: row.get(13)?,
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

    #[allow(clippy::too_many_arguments)]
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
        let mut stmt = self.conn.prepare(
            r#"
            SELECT session_id, shell, tty, term_program, pane_id, window_group_id,
                   cwd, git_root, paused, pinned_title, l1_json, last_payload,
                   created_at, updated_at
            FROM sessions
            WHERE updated_at >= ?1
            ORDER BY updated_at DESC
            "#,
        )?;
        let rows = stmt
            .query_map(params![cutoff], Self::map_session_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_sibling_panes(&self, window_group_id: &str) -> Result<Vec<SessionRecord>> {
        let cutoff = chrono::Utc::now().timestamp() - 86400;
        let mut stmt = self.conn.prepare(
            r#"
            SELECT session_id, shell, tty, term_program, pane_id, window_group_id,
                   cwd, git_root, paused, pinned_title, l1_json, last_payload,
                   created_at, updated_at
            FROM sessions
            WHERE window_group_id = ?1 AND updated_at >= ?2
            ORDER BY updated_at DESC
            "#,
        )?;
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
            .unwrap()
    });
    let diag_re = DIAG_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(error|err!|panic|fatal|exception|traceback|failed|denied|timeout)\b")
            .unwrap()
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
}
