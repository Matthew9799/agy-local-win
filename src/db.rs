use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub workspace: String,
    pub backend: String,
    pub proxy_mode: String,
    pub model: String,
    pub persona_id: String,
    pub reasoning_level: String,
    pub lightweight: bool,
    pub allow_all_tools: bool,
    pub allow_outside_reads: bool,
    pub review_file_edits: bool,
    pub pinned: bool,
    pub summary: String,
    pub summary_updated_at: f64,
    pub resume_note: String,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub conversation_id: String,
    pub role: String,
    pub content: String,
    pub thoughts: String,
    pub tools: serde_json::Value,
    pub segments: serde_json::Value,
    pub usage: serde_json::Value,
    pub file_changes: serde_json::Value,
    pub status: String,
    pub created_at: f64,
    /// v2.2.3 (port of agy-local-web v5.1.5/v5.1.6): internal bookkeeping rows
    /// (currently the LLM-authored in-context summary) are hidden from the UI
    /// but replay into the LLM context like any other assistant message.
    pub hidden: bool,
}

pub struct Database {
    conn: Mutex<Connection>,
}

fn now_ts() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn ensure_column(conn: &Connection, table: &str, column: &str, ddl: &str) {
    let mut stmt = match conn.prepare(&format!("PRAGMA table_info({})", table)) {
        Ok(s) => s,
        Err(_) => return,
    };
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .ok()
        .map(|rows| rows.flatten().any(|name| name == column))
        .unwrap_or(false);
    if !exists {
        let _ = conn.execute(&format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, ddl), []);
    }
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS sessions (
                token_hash TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                created_at REAL NOT NULL,
                last_seen REAL NOT NULL,
                revoked INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS conversations (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace TEXT NOT NULL,
                backend TEXT NOT NULL DEFAULT 'primary',
                proxy_mode TEXT NOT NULL DEFAULT 'direct',
                model TEXT NOT NULL DEFAULT 'auto',
                persona_id TEXT NOT NULL DEFAULT 'default',
                reasoning_level TEXT NOT NULL DEFAULT '',
                lightweight INTEGER NOT NULL DEFAULT 1,
                allow_all_tools INTEGER NOT NULL DEFAULT 0,
                allow_outside_reads INTEGER NOT NULL DEFAULT 1,
                review_file_edits INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0,
                summary TEXT NOT NULL DEFAULT '',
                summary_updated_at REAL NOT NULL DEFAULT 0,
                resume_note TEXT NOT NULL DEFAULT '',
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL DEFAULT '',
                thoughts TEXT NOT NULL DEFAULT '',
                tools_json TEXT NOT NULL DEFAULT '[]',
                segments_json TEXT NOT NULL DEFAULT '[]',
                usage_json TEXT NOT NULL DEFAULT '{}',
                file_changes_json TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL DEFAULT 'done',
                created_at REAL NOT NULL,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_messages_conv ON messages(conversation_id, created_at);

            CREATE TABLE IF NOT EXISTS templates (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                prompt TEXT NOT NULL,
                created_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS personas (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                system_prompt TEXT NOT NULL DEFAULT '',
                is_default INTEGER NOT NULL DEFAULT 0,
                created_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS artifacts (
                id TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL DEFAULT '',
                title TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'markdown',
                content TEXT NOT NULL DEFAULT '',
                language TEXT NOT NULL DEFAULT '',
                file_path TEXT NOT NULL DEFAULT '',
                created_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS schedules (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                cron_expr TEXT NOT NULL,
                prompt TEXT NOT NULL DEFAULT '',
                workspace TEXT NOT NULL DEFAULT '',
                backend TEXT NOT NULL DEFAULT 'primary',
                persona_id TEXT NOT NULL DEFAULT 'default',
                enabled INTEGER NOT NULL DEFAULT 1,
                next_run_at REAL NOT NULL DEFAULT 0,
                last_run_at REAL NOT NULL DEFAULT 0,
                steps_json TEXT NOT NULL DEFAULT '[]',
                created_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS schedule_runs (
                id TEXT PRIMARY KEY,
                schedule_id TEXT NOT NULL,
                conversation_id TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'running',
                started_at REAL NOT NULL,
                finished_at REAL NOT NULL DEFAULT 0,
                summary TEXT NOT NULL DEFAULT '',
                error TEXT NOT NULL DEFAULT '',
                FOREIGN KEY (schedule_id) REFERENCES schedules(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS subagent_runs (
                id TEXT PRIMARY KEY,
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                child_conversation_id TEXT NOT NULL DEFAULT '',
                batch_id TEXT NOT NULL DEFAULT '',
                title TEXT NOT NULL,
                role TEXT NOT NULL DEFAULT 'researcher',
                prompt TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'running',
                result TEXT NOT NULL DEFAULT '',
                error TEXT NOT NULL DEFAULT '',
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS workflows (
                id TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL DEFAULT '',
                title TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'running',
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS workflow_steps (
                id TEXT PRIMARY KEY,
                workflow_id TEXT NOT NULL,
                step_no INTEGER NOT NULL,
                title TEXT NOT NULL,
                prompt TEXT NOT NULL DEFAULT '',
                role TEXT NOT NULL DEFAULT 'researcher',
                status TEXT NOT NULL DEFAULT 'pending',
                subagent_run_id TEXT NOT NULL DEFAULT '',
                result TEXT NOT NULL DEFAULT '',
                error TEXT NOT NULL DEFAULT '',
                FOREIGN KEY (workflow_id) REFERENCES workflows(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS workflow_templates (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                steps_json TEXT NOT NULL DEFAULT '[]',
                created_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS mcp_servers (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                transport TEXT NOT NULL DEFAULT 'stdio',
                command TEXT NOT NULL DEFAULT '',
                args_json TEXT NOT NULL DEFAULT '[]',
                url TEXT NOT NULL DEFAULT '',
                env_json TEXT NOT NULL DEFAULT '{}',
                enabled INTEGER NOT NULL DEFAULT 1,
                source TEXT NOT NULL DEFAULT 'manual',
                created_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS plan_steps (
                conversation_id TEXT PRIMARY KEY,
                steps_json TEXT NOT NULL DEFAULT '[]',
                updated_at REAL NOT NULL
            );
            ",
        )?;

        // Idempotent column migrations for pre-v2 databases
        ensure_column(&conn, "conversations", "reasoning_level", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "conversations", "summary", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "conversations", "summary_updated_at", "REAL NOT NULL DEFAULT 0");
        ensure_column(&conn, "conversations", "resume_note", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "messages", "file_changes_json", "TEXT NOT NULL DEFAULT '[]'");
        // v2.2.3 (port of agy-local-web v5.1.5): hidden messages are internal
        // bookkeeping rows (currently the LLM-authored in-context summary).
        // They replay into the LLM context like any other assistant message —
        // so every later request carries the conversation prefix and the
        // engine KV prefix stays warm — but the chat UI never renders them.
        ensure_column(&conn, "messages", "hidden", "INTEGER NOT NULL DEFAULT 0");

        // Audit H1 (v2.1.0, ported from agy-local-web v5.1.1): the agent approval gate
        // used to default to "yolo" (allow_all_tools = 1), so every tool executed
        // without human review. The default is now false; migrate existing
        // conversations to the safe default exactly once (guarded by a settings flag
        // so an intentional later opt-in is never overwritten on subsequent boots).
        let migrated: Option<String> = conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params!["allow_all_tools_default_migrated"],
                |r| r.get(0),
            )
            .ok();
        if migrated.is_none() {
            let _ = conn.execute(
                "UPDATE conversations SET allow_all_tools = 0 WHERE allow_all_tools = 1",
                [],
            );
            let _ = conn.execute(
                "INSERT OR REPLACE INTO settings (key, value_json) VALUES (?1, ?2)",
                params!["allow_all_tools_default_migrated", "\"true\""],
            );
        }

        let db = Self {
            conn: Mutex::new(conn),
        };
        db.seed_defaults()?;
        Ok(db)
    }

    fn seed_defaults(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let p_count: i64 = conn.query_row("SELECT COUNT(*) FROM personas", [], |r| r.get(0))?;
        if p_count == 0 {
            let ts = now_ts();
            conn.execute(
                "INSERT INTO personas (id, name, description, system_prompt, is_default, created_at) VALUES (?1,?2,?3,?4,1,?5)",
                params![
                    "default",
                    "Antigravity Engineer",
                    "Balanced local coding, debugging, and desktop assistant.",
                    "You are Antigravity Local, a sharp pragmatic software engineer and local AI assistant running privately on the user's machine. Use tools carefully when reading or editing workspace files, verify results cleanly, and be concise.",
                    ts
                ],
            )?;
        }
        let t_count: i64 = conn.query_row("SELECT COUNT(*) FROM templates", [], |r| r.get(0))?;
        if t_count == 0 {
            let ts = now_ts();
            for (id, name, desc, prompt) in [
                ("code-review", "Code Review", "Inspect recent git changes & flag risks", "Inspect the workspace git diff and review changed files for bugs, edge cases, and regressions."),
                ("explain-repo", "Architecture Tour", "Summarize folder structure & entrypoints", "Inspect the active workspace files and explain the architecture, build system, and main entrypoints."),
                ("write-tests", "Add Tests", "Generate unit/integration tests for recent work", "Inspect the recent code changes and add comprehensive tests verifying normal cases and edge cases."),
            ] {
                conn.execute(
                    "INSERT INTO templates (id, name, description, prompt, created_at) VALUES (?1,?2,?3,?4,?5)",
                    params![id, name, desc, prompt, ts],
                )?;
            }
        }
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Option<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn set_setting(&self, key: &str, value: &serde_json::Value) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let json = serde_json::to_string(value)?;
        conn.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![key, json],
        )?;
        Ok(())
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn create_session(&self, token_hash: &str, username: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let ts = now_ts();
        conn.execute(
            "INSERT INTO sessions (token_hash, username, created_at, last_seen, revoked)
             VALUES (?1, ?2, ?3, ?3, 0)",
            params![token_hash, username, ts],
        )?;
        Ok(())
    }

    pub fn verify_session(&self, token_hash: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        let username: Option<String> = conn
            .query_row(
                "SELECT username FROM sessions WHERE token_hash = ?1 AND revoked = 0",
                params![token_hash],
                |row| row.get(0),
            )
            .ok();
        if username.is_some() {
            let _ = conn.execute(
                "UPDATE sessions SET last_seen = ?1 WHERE token_hash = ?2",
                params![now_ts(), token_hash],
            );
        }
        username
    }

    pub fn revoke_session(&self, token_hash: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE sessions SET revoked = 1 WHERE token_hash = ?1", params![token_hash])?;
        Ok(())
    }

    /// v2.2.14 (port of agy-local-web v5.3.7): sessions rows were never pruned —
    /// revoked rows and rows untouched for >30 days accumulated forever. The
    /// session Max-Age is 30 days, so this matches the cookie lifetime.
    pub fn prune_expired_sessions(&self) {
        let conn = self.conn.lock().unwrap();
        let now = now_ts();
        let _ = conn.execute(
            "DELETE FROM sessions WHERE revoked = 1 OR last_seen < ?1",
            params![now - 30.0 * 86400.0],
        );
    }

    /// Test-only: backdate a session row so prune tests can exercise the
    /// stale-window branch without waiting 30 days.
    #[cfg(test)]
    pub fn backdate_session(&self, token_hash: &str, ts: f64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("UPDATE sessions SET last_seen = ?1 WHERE token_hash = ?2", params![ts, token_hash]);
    }
    pub fn revoke_session_prefix(&self, prefix_or_hash: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET revoked = 1 WHERE token_hash = ?1 OR substr(token_hash, 1, 12) = ?1",
            params![prefix_or_hash],
        )?;
        Ok(())
    }

    pub fn revoke_other_sessions(&self, keep_hash: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET revoked = 1 WHERE token_hash != ?1",
            params![keep_hash],
        )?;
        Ok(())
    }

    pub fn list_sessions(&self, current_hash: Option<&str>) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT token_hash, username, created_at, last_seen FROM sessions WHERE revoked = 0 ORDER BY last_seen DESC LIMIT 50")
            .unwrap();
        stmt.query_map([], |r| {
            let th: String = r.get(0)?;
            let short = th.chars().take(12).collect::<String>();
            Ok(serde_json::json!({
                "id": short,
                "username": r.get::<_, String>(1)?,
                "created_at": r.get::<_, f64>(2)?,
                "last_seen": r.get::<_, f64>(3)?,
                "current": current_hash.map(|c| c == th).unwrap_or(false),
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn create_conversation(
        &self,
        title: &str,
        workspace: &str,
        backend: &str,
        model: &str,
        persona_id: &str,
        reasoning_level: &str,
        allow_all_tools: bool,
        allow_outside_reads: bool,
        review_file_edits: bool,
    ) -> Result<Conversation> {
        let id = uuid::Uuid::new_v4().to_string()[..12].to_string();
        let ts = now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO conversations
             (id, title, workspace, backend, proxy_mode, model, persona_id, reasoning_level, lightweight, allow_all_tools, allow_outside_reads, review_file_edits, pinned, summary, summary_updated_at, resume_note, created_at, updated_at)
             VALUES (?1,?2,?3,?4,'direct',?5,?6,?7,1,?8,?9,?10,0,'',0,'',?11,?11)",
            params![
                id,
                title,
                workspace,
                backend,
                model,
                persona_id,
                reasoning_level,
                allow_all_tools as i64,
                allow_outside_reads as i64,
                review_file_edits as i64,
                ts
            ],
        )?;
        Ok(Conversation {
            id,
            title: title.to_string(),
            workspace: workspace.to_string(),
            backend: backend.to_string(),
            proxy_mode: "direct".to_string(),
            model: model.to_string(),
            persona_id: persona_id.to_string(),
            reasoning_level: reasoning_level.to_string(),
            lightweight: true,
            allow_all_tools,
            allow_outside_reads,
            review_file_edits,
            pinned: false,
            summary: String::new(),
            summary_updated_at: 0.0,
            resume_note: String::new(),
            created_at: ts,
            updated_at: ts,
        })
    }

    fn row_to_conv(row: &rusqlite::Row) -> rusqlite::Result<Conversation> {
        Ok(Conversation {
            id: row.get(0)?,
            title: row.get(1)?,
            workspace: row.get(2)?,
            backend: row.get(3)?,
            proxy_mode: row.get(4)?,
            model: row.get(5)?,
            persona_id: row.get(6)?,
            reasoning_level: row.get(7)?,
            lightweight: row.get::<_, i64>(8)? != 0,
            allow_all_tools: row.get::<_, i64>(9)? != 0,
            allow_outside_reads: row.get::<_, i64>(10)? != 0,
            review_file_edits: row.get::<_, i64>(11)? != 0,
            pinned: row.get::<_, i64>(12)? != 0,
            summary: row.get(13)?,
            summary_updated_at: row.get(14)?,
            resume_note: row.get(15)?,
            created_at: row.get(16)?,
            updated_at: row.get(17)?,
        })
    }

    pub fn list_conversations(&self, query: Option<&str>) -> Vec<Conversation> {
        let conn = self.conn.lock().unwrap();
        let sql = "SELECT id, title, workspace, backend, proxy_mode, model, persona_id, reasoning_level,
                          lightweight, allow_all_tools, allow_outside_reads, review_file_edits, pinned,
                          summary, summary_updated_at, resume_note, created_at, updated_at
                   FROM conversations ORDER BY pinned DESC, updated_at DESC LIMIT 250";
        let mut stmt = conn.prepare(sql).unwrap();
        let all: Vec<Conversation> = stmt
            .query_map([], Self::row_to_conv)
            .unwrap()
            .flatten()
            .collect();
        if let Some(q) = query.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
            all.into_iter()
                .filter(|c| c.title.to_lowercase().contains(&q) || c.summary.to_lowercase().contains(&q) || c.workspace.to_lowercase().contains(&q))
                .collect()
        } else {
            all
        }
    }

    pub fn get_conversation(&self, id: &str) -> Option<Conversation> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, title, workspace, backend, proxy_mode, model, persona_id, reasoning_level,
                    lightweight, allow_all_tools, allow_outside_reads, review_file_edits, pinned,
                    summary, summary_updated_at, resume_note, created_at, updated_at
             FROM conversations WHERE id = ?1",
            params![id],
            Self::row_to_conv,
        )
        .ok()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_conversation(
        &self,
        id: &str,
        title: Option<&str>,
        pinned: Option<bool>,
        workspace: Option<&str>,
        model: Option<&str>,
        backend: Option<&str>,
        persona_id: Option<&str>,
        reasoning_level: Option<&str>,
        allow_all_tools: Option<bool>,
        allow_outside_reads: Option<bool>,
        review_file_edits: Option<bool>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let ts = now_ts();
        if let Some(t) = title {
            conn.execute("UPDATE conversations SET title = ?1, updated_at = ?2 WHERE id = ?3", params![t, ts, id])?;
        }
        if let Some(p) = pinned {
            conn.execute("UPDATE conversations SET pinned = ?1, updated_at = ?2 WHERE id = ?3", params![p as i64, ts, id])?;
        }
        if let Some(w) = workspace {
            conn.execute("UPDATE conversations SET workspace = ?1, updated_at = ?2 WHERE id = ?3", params![w, ts, id])?;
        }
        if let Some(m) = model {
            conn.execute("UPDATE conversations SET model = ?1, updated_at = ?2 WHERE id = ?3", params![m, ts, id])?;
        }
        if let Some(b) = backend {
            conn.execute("UPDATE conversations SET backend = ?1, updated_at = ?2 WHERE id = ?3", params![b, ts, id])?;
        }
        if let Some(pid) = persona_id {
            conn.execute("UPDATE conversations SET persona_id = ?1, updated_at = ?2 WHERE id = ?3", params![pid, ts, id])?;
        }
        if let Some(rl) = reasoning_level {
            conn.execute("UPDATE conversations SET reasoning_level = ?1, updated_at = ?2 WHERE id = ?3", params![rl, ts, id])?;
        }
        if let Some(v) = allow_all_tools {
            conn.execute("UPDATE conversations SET allow_all_tools = ?1, updated_at = ?2 WHERE id = ?3", params![v as i64, ts, id])?;
        }
        if let Some(v) = allow_outside_reads {
            conn.execute("UPDATE conversations SET allow_outside_reads = ?1, updated_at = ?2 WHERE id = ?3", params![v as i64, ts, id])?;
        }
        if let Some(v) = review_file_edits {
            conn.execute("UPDATE conversations SET review_file_edits = ?1, updated_at = ?2 WHERE id = ?3", params![v as i64, ts, id])?;
        }
        Ok(())
    }

    pub fn set_conversation_summary(&self, id: &str, summary: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let ts = now_ts();
        conn.execute(
            "UPDATE conversations SET summary = ?1, summary_updated_at = ?2 WHERE id = ?3",
            params![summary, ts, id],
        )?;
        Ok(())
    }

    pub fn set_resume_note(&self, id: &str, note: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE conversations SET resume_note = ?1 WHERE id = ?2", params![note, id])?;
        Ok(())
    }

    pub fn delete_conversation(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM conversations WHERE id = ?1", params![id])?;
        let _ = conn.execute("DELETE FROM plan_steps WHERE conversation_id = ?1", params![id]);
        Ok(())
    }

    // ---------- Plan Steps (v2.2.4, port of agy-local-web v5.2.0) ----------
    /// The conversation's persisted task-card plan (empty when none was declared).
    /// Rehydrated at turn start so an in-flight plan survives restarts, cancels,
    /// and steers; `get_steps` reads it back for the model.
    pub fn plan_steps_get(&self, cid: &str) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT steps_json FROM plan_steps WHERE conversation_id = ?1",
            params![cid],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
    }

    /// True when at least one row is still open (not done/skipped/failed/cancelled).
    pub fn plan_steps_has_open(&self, cid: &str) -> bool {
        self.plan_steps_get(cid).iter().any(|s| {
            !crate::tools::is_complete_step_status(s["status"].as_str().unwrap_or(""))
        })
    }

    pub fn plan_steps_set(&self, cid: &str, steps: &[serde_json::Value]) -> Result<()> {
        let payload = serde_json::to_string(steps).unwrap_or_else(|_| "[]".to_string());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO plan_steps (conversation_id, steps_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(conversation_id) DO UPDATE SET steps_json = excluded.steps_json, updated_at = excluded.updated_at",
            params![cid, payload, now_ts()],
        )?;
        Ok(())
    }

    pub fn plan_steps_delete(&self, cid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM plan_steps WHERE conversation_id = ?1", params![cid]).unwrap_or(0) > 0
    }

    pub fn add_message(&self, conversation_id: &str, role: &str, content: &str, status: &str) -> Result<Message> {
        self.add_message_with_flags(conversation_id, role, content, status, false)
    }

    /// v2.2.3 (port of agy-local-web v5.1.5/v5.1.6): variant with the `hidden`
    /// flag. Hidden messages are internal bookkeeping rows (currently: the
    /// LLM-generated in-context summary) that replay into the LLM context like
    /// any other assistant message — so the summary request carries the
    /// conversation prefix and the engine KV cache stays warm — but the chat
    /// UI never renders them.
    pub fn add_message_with_flags(
        &self,
        conversation_id: &str,
        role: &str,
        content: &str,
        status: &str,
        hidden: bool,
    ) -> Result<Message> {
        let id = uuid::Uuid::new_v4().to_string()[..12].to_string();
        let ts = now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, file_changes_json, hidden, status, created_at)
             VALUES (?1,?2,?3,?4,'','[]','[]','{}','[]',?5,?6,?7)",
            params![id, conversation_id, role, content, hidden as i64, status, ts],
        )?;
        conn.execute("UPDATE conversations SET updated_at = ?1 WHERE id = ?2", params![ts, conversation_id])?;
        Ok(Message {
            id,
            conversation_id: conversation_id.to_string(),
            role: role.to_string(),
            content: content.to_string(),
            thoughts: String::new(),
            tools: serde_json::json!([]),
            segments: serde_json::json!([]),
            usage: serde_json::json!({}),
            file_changes: serde_json::json!([]),
            status: status.to_string(),
            created_at: ts,
            hidden,
        })
    }

    pub fn update_message(
        &self,
        id: &str,
        content: &str,
        thoughts: &str,
        tools: &serde_json::Value,
        segments: &serde_json::Value,
        usage: &serde_json::Value,
        file_changes: &serde_json::Value,
        status: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE messages SET content=?1, thoughts=?2, tools_json=?3, segments_json=?4, usage_json=?5, file_changes_json=?6, status=?7 WHERE id=?8",
            params![
                content,
                thoughts,
                serde_json::to_string(tools)?,
                serde_json::to_string(segments)?,
                serde_json::to_string(usage)?,
                serde_json::to_string(file_changes)?,
                status,
                id
            ],
        )?;
        Ok(())
    }

    fn row_to_msg(row: &rusqlite::Row) -> rusqlite::Result<Message> {
        let tools_s: String = row.get(5)?;
        let seg_s: String = row.get(6)?;
        let usage_s: String = row.get(7)?;
        let fc_s: String = row.get(8)?;
        Ok(Message {
            id: row.get(0)?,
            conversation_id: row.get(1)?,
            role: row.get(2)?,
            content: row.get(3)?,
            thoughts: row.get(4)?,
            tools: serde_json::from_str(&tools_s).unwrap_or_else(|_| serde_json::json!([])),
            segments: serde_json::from_str(&seg_s).unwrap_or_else(|_| serde_json::json!([])),
            usage: serde_json::from_str(&usage_s).unwrap_or_else(|_| serde_json::json!({})),
            file_changes: serde_json::from_str(&fc_s).unwrap_or_else(|_| serde_json::json!([])),
            status: row.get(9)?,
            created_at: row.get(10)?,
            // v2.2.3: hidden flag (added via ensure_column; pre-migration rows
            // read 0 because the column default is 0).
            hidden: row.get::<_, i64>(11).unwrap_or(0) != 0,
        })
    }

    pub fn get_messages(&self, conversation_id: &str) -> Vec<Message> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, file_changes_json, status, created_at, hidden
                 FROM messages WHERE conversation_id = ?1 ORDER BY created_at ASC",
            )
            .unwrap();
        stmt.query_map(params![conversation_id], Self::row_to_msg)
            .unwrap()
            .flatten()
            .collect()
    }

    /// v2.2.3 (port of agy-local-web v5.1.5): UI-facing message view — hidden
    /// bookkeeping rows (in-context summaries) are excluded; the chat never
    /// renders them. The full transcript INCLUDING hidden rows stays available
    /// via `get_messages`, so the LLM context replay still carries them and
    /// the engine's KV prefix remains warm.
    pub fn get_visible_messages(&self, conversation_id: &str) -> Vec<Message> {
        self.get_messages(conversation_id)
            .into_iter()
            .filter(|m| !m.hidden)
            .collect()
    }

    pub fn get_message(&self, message_id: &str) -> Option<Message> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, file_changes_json, status, created_at, hidden
             FROM messages WHERE id = ?1",
            params![message_id],
            Self::row_to_msg,
        )
        .ok()
    }

    pub fn fork_conversation(&self, cid: &str) -> Result<Option<Conversation>> {
        let Some(orig) = self.get_conversation(cid) else {
            return Ok(None);
        };
        let msgs = self.get_messages(cid);
        let new_conv = self.create_conversation(
            &format!("{} (Fork)", orig.title),
            &orig.workspace,
            &orig.backend,
            &orig.model,
            &orig.persona_id,
            &orig.reasoning_level,
            orig.allow_all_tools,
            orig.allow_outside_reads,
            orig.review_file_edits,
        )?;
        let conn = self.conn.lock().unwrap();
        for m in msgs {
            let mid = uuid::Uuid::new_v4().to_string()[..12].to_string();
            conn.execute(
                "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, file_changes_json, hidden, status, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![
                    mid,
                    new_conv.id,
                    m.role,
                    m.content,
                    m.thoughts,
                    serde_json::to_string(&m.tools)?,
                    serde_json::to_string(&m.segments)?,
                    serde_json::to_string(&m.usage)?,
                    serde_json::to_string(&m.file_changes)?,
                    // v2.2.3: preserve the hidden flag so forked transcripts keep
                    // their internal bookkeeping rows (in-context summaries).
                    m.hidden as i64,
                    "done",
                    m.created_at
                ],
            )?;
        }
        Ok(Some(new_conv))
    }

    pub fn regenerate_prepare(&self, cid: &str) -> Result<Option<String>> {
        // v2.2.3 (port of agy-local-web v5.1.5/v5.1.6): hidden bookkeeping rows
        // (in-context summaries) are skipped when locating the last visible
        // user turn, and any hidden rows written AFTER that turn are deleted
        // with it — a stale summary would otherwise be spliced into the middle
        // of the regenerated transcript. Hidden rows from earlier turns stay.
        let msgs = self.get_messages(cid);
        let Some(last_user) = msgs
            .iter()
            .rev()
            .find(|m| !m.hidden && m.role == "user")
        else {
            return Ok(None);
        };
        let prompt = last_user.content.clone();
        let cutoff = last_user.created_at;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM messages WHERE conversation_id = ?1 AND created_at >= ?2",
            params![cid, cutoff],
        )?;
        // Belt-and-braces: drop any hidden bookkeeping row at/after the cutoff
        // that the timestamp delete might have missed (same created_at edge).
        conn.execute(
            "DELETE FROM messages WHERE conversation_id = ?1 AND hidden = 1 AND created_at >= ?2",
            params![cid, cutoff],
        )?;
        Ok(Some(prompt))
    }

    pub fn build_conversation_context_snippet(&self, cid: &str, max_chars: usize) -> Option<serde_json::Value> {
        let conv = self.get_conversation(cid)?;
        let msgs = self.get_messages(cid);
        let mut lines = Vec::new();
        if !conv.summary.trim().is_empty() {
            lines.push(format!("Summary: {}", conv.summary.trim()));
        }
        for m in msgs.iter().rev().take(12).collect::<Vec<_>>().into_iter().rev() {
            let tag = if m.role == "user" { "User" } else { "Assistant" };
            let txt: String = m.content.chars().take(1200).collect();
            if !txt.trim().is_empty() {
                lines.push(format!("{}: {}", tag, txt));
            }
        }
        let mut joined = lines.join("\n\n");
        if joined.chars().count() > max_chars {
            joined = joined.chars().rev().take(max_chars).collect::<Vec<_>>().into_iter().rev().collect();
        }
        Some(serde_json::json!({
            "id": conv.id,
            "title": conv.title,
            "workspace": conv.workspace,
            "message_count": msgs.len(),
            "snippet": joined,
        }))
    }

    /// Recover any in-flight messages / subagents / workflows orphaned by crash/reboot.
    pub fn recover_orphaned_state(&self) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT DISTINCT conversation_id FROM messages WHERE status IN ('running', 'streaming')")
            .unwrap();
        let cids: Vec<String> = stmt.query_map([], |r| r.get(0)).unwrap().flatten().collect();
        let _ = conn.execute(
            "UPDATE messages SET status = 'interrupted' WHERE status IN ('running', 'streaming')",
            [],
        );
        let _ = conn.execute(
            "UPDATE subagent_runs SET status = 'error', error = 'Process restarted' WHERE status = 'running'",
            [],
        );
        let _ = conn.execute(
            "UPDATE workflows SET status = 'failed' WHERE status = 'running'",
            [],
        );
        cids
    }

    // ---- Templates ----
    pub fn list_templates(&self) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, name, description, prompt FROM templates ORDER BY created_at DESC").unwrap();
        stmt.query_map([], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "description": r.get::<_, String>(2)?,
                "prompt": r.get::<_, String>(3)?,
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn create_template(&self, name: &str, description: &str, prompt: &str) -> Result<serde_json::Value> {
        let id = uuid::Uuid::new_v4().to_string()[..10].to_string();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO templates (id, name, description, prompt, created_at) VALUES (?1,?2,?3,?4,?5)",
            params![id, name, description, prompt, now_ts()],
        )?;
        Ok(serde_json::json!({"id": id, "name": name, "description": description, "prompt": prompt}))
    }

    pub fn delete_template(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM templates WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---- Personas ----
    pub fn list_personas(&self) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, name, description, system_prompt, is_default FROM personas ORDER BY is_default DESC, created_at ASC").unwrap();
        stmt.query_map([], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "description": r.get::<_, String>(2)?,
                "system_prompt": r.get::<_, String>(3)?,
                "is_default": r.get::<_, i64>(4)? != 0,
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn get_persona(&self, id: &str) -> Option<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, description, system_prompt, is_default FROM personas WHERE id = ?1",
            params![id],
            |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "name": r.get::<_, String>(1)?,
                    "description": r.get::<_, String>(2)?,
                    "system_prompt": r.get::<_, String>(3)?,
                    "is_default": r.get::<_, i64>(4)? != 0,
                }))
            },
        )
        .ok()
    }

    pub fn create_persona(&self, name: &str, description: &str, system_prompt: &str) -> Result<serde_json::Value> {
        let id = uuid::Uuid::new_v4().to_string()[..10].to_string();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO personas (id, name, description, system_prompt, is_default, created_at) VALUES (?1,?2,?3,?4,0,?5)",
            params![id, name, description, system_prompt, now_ts()],
        )?;
        Ok(serde_json::json!({"id": id, "name": name, "description": description, "system_prompt": system_prompt, "is_default": false}))
    }

    pub fn delete_persona(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM personas WHERE id = ?1 AND is_default = 0", params![id])?;
        Ok(n > 0)
    }

    // ---- Artifacts ----
    pub fn list_artifacts(&self, conversation_id: Option<&str>) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        if let Some(cid) = conversation_id.filter(|s| !s.is_empty()) {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, title, kind, content, language, file_path, created_at FROM artifacts WHERE conversation_id = ?1 ORDER BY created_at DESC LIMIT 100")
                .unwrap();
            stmt.query_map(params![cid], |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "conversation_id": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "kind": r.get::<_, String>(3)?,
                    "content": r.get::<_, String>(4)?,
                    "language": r.get::<_, String>(5)?,
                    "file_path": r.get::<_, String>(6)?,
                    "created_at": r.get::<_, f64>(7)?,
                }))
            })
            .unwrap()
            .flatten()
            .collect()
        } else {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, title, kind, content, language, file_path, created_at FROM artifacts ORDER BY created_at DESC LIMIT 100")
                .unwrap();
            stmt.query_map([], |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "conversation_id": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "kind": r.get::<_, String>(3)?,
                    "content": r.get::<_, String>(4)?,
                    "language": r.get::<_, String>(5)?,
                    "file_path": r.get::<_, String>(6)?,
                    "created_at": r.get::<_, f64>(7)?,
                }))
            })
            .unwrap()
            .flatten()
            .collect()
        }
    }

    pub fn create_artifact(
        &self,
        conversation_id: &str,
        title: &str,
        kind: &str,
        content: &str,
        language: &str,
        file_path: &str,
    ) -> Result<serde_json::Value> {
        let id = uuid::Uuid::new_v4().to_string()[..12].to_string();
        let ts = now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO artifacts (id, conversation_id, title, kind, content, language, file_path, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![id, conversation_id, title, kind, content, language, file_path, ts],
        )?;
        Ok(serde_json::json!({
            "id": id,
            "conversation_id": conversation_id,
            "title": title,
            "kind": kind,
            "content": content,
            "language": language,
            "file_path": file_path,
            "created_at": ts,
        }))
    }

    pub fn delete_artifact(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM artifacts WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---- Schedules & Runs ----
    pub fn list_schedules(&self) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, name, cron_expr, prompt, workspace, backend, persona_id, enabled, next_run_at, last_run_at, steps_json, created_at FROM schedules ORDER BY created_at DESC")
            .unwrap();
        stmt.query_map([], |r| {
            let steps_s: String = r.get(10)?;
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "cron_expr": r.get::<_, String>(2)?,
                "prompt": r.get::<_, String>(3)?,
                "workspace": r.get::<_, String>(4)?,
                "backend": r.get::<_, String>(5)?,
                "persona_id": r.get::<_, String>(6)?,
                "enabled": r.get::<_, i64>(7)? != 0,
                "next_run_at": r.get::<_, f64>(8)?,
                "last_run_at": r.get::<_, f64>(9)?,
                "steps": serde_json::from_str::<serde_json::Value>(&steps_s).unwrap_or_else(|_| serde_json::json!([])),
                "created_at": r.get::<_, f64>(11)?,
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn get_schedule(&self, id: &str) -> Option<serde_json::Value> {
        self.list_schedules().into_iter().find(|s| s["id"].as_str() == Some(id))
    }

    pub fn create_schedule(
        &self,
        name: &str,
        cron_expr: &str,
        prompt: &str,
        workspace: &str,
        backend: &str,
        persona_id: &str,
        enabled: bool,
        next_run_at: f64,
        steps: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let id = uuid::Uuid::new_v4().to_string()[..12].to_string();
        let ts = now_ts();
        let steps_json = serde_json::to_string(steps)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO schedules (id, name, cron_expr, prompt, workspace, backend, persona_id, enabled, next_run_at, last_run_at, steps_json, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,0,?10,?11)",
            params![id, name, cron_expr, prompt, workspace, backend, persona_id, enabled as i64, next_run_at, steps_json, ts],
        )?;
        drop(conn);
        Ok(self.get_schedule(&id).unwrap_or_else(|| serde_json::json!({"id": id})))
    }

    pub fn update_schedule(&self, id: &str, patch: &serde_json::Value) -> Result<Option<serde_json::Value>> {
        {
            let conn = self.conn.lock().unwrap();
            if let Some(v) = patch.get("name").and_then(|v| v.as_str()) {
                conn.execute("UPDATE schedules SET name = ?1 WHERE id = ?2", params![v, id])?;
            }
            if let Some(v) = patch.get("cron_expr").and_then(|v| v.as_str()) {
                conn.execute("UPDATE schedules SET cron_expr = ?1 WHERE id = ?2", params![v, id])?;
            }
            if let Some(v) = patch.get("prompt").and_then(|v| v.as_str()) {
                conn.execute("UPDATE schedules SET prompt = ?1 WHERE id = ?2", params![v, id])?;
            }
            if let Some(v) = patch.get("workspace").and_then(|v| v.as_str()) {
                conn.execute("UPDATE schedules SET workspace = ?1 WHERE id = ?2", params![v, id])?;
            }
            if let Some(v) = patch.get("enabled").and_then(|v| v.as_bool()) {
                conn.execute("UPDATE schedules SET enabled = ?1 WHERE id = ?2", params![v as i64, id])?;
            }
            if let Some(v) = patch.get("next_run_at").and_then(|v| v.as_f64()) {
                conn.execute("UPDATE schedules SET next_run_at = ?1 WHERE id = ?2", params![v, id])?;
            }
            if let Some(v) = patch.get("last_run_at").and_then(|v| v.as_f64()) {
                conn.execute("UPDATE schedules SET last_run_at = ?1 WHERE id = ?2", params![v, id])?;
            }
        }
        Ok(self.get_schedule(id))
    }

    pub fn delete_schedule(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM schedules WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    pub fn create_schedule_run(&self, schedule_id: &str, conversation_id: &str) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string()[..12].to_string();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO schedule_runs (id, schedule_id, conversation_id, status, started_at) VALUES (?1,?2,?3,'running',?4)",
            params![id, schedule_id, conversation_id, now_ts()],
        )?;
        Ok(id)
    }

    pub fn finish_schedule_run(&self, id: &str, status: &str, summary: &str, error: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE schedule_runs SET status=?1, finished_at=?2, summary=?3, error=?4 WHERE id=?5",
            params![status, now_ts(), summary, error, id],
        )?;
        Ok(())
    }

    pub fn list_schedule_runs(&self, schedule_id: Option<&str>, limit: usize) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let sql = if schedule_id.is_some() {
            "SELECT r.id, r.schedule_id, COALESCE(s.name,''), r.conversation_id, r.status, r.started_at, r.finished_at, r.summary, r.error
             FROM schedule_runs r LEFT JOIN schedules s ON s.id = r.schedule_id
             WHERE r.schedule_id = ?1 ORDER BY r.started_at DESC LIMIT ?2"
        } else {
            "SELECT r.id, r.schedule_id, COALESCE(s.name,''), r.conversation_id, r.status, r.started_at, r.finished_at, r.summary, r.error
             FROM schedule_runs r LEFT JOIN schedules s ON s.id = r.schedule_id
             ORDER BY r.started_at DESC LIMIT ?1"
        };
        let mut stmt = conn.prepare(sql).unwrap();
        let mapper = |r: &rusqlite::Row| -> rusqlite::Result<serde_json::Value> {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "schedule_id": r.get::<_, String>(1)?,
                "schedule_name": r.get::<_, String>(2)?,
                "conversation_id": r.get::<_, String>(3)?,
                "status": r.get::<_, String>(4)?,
                "started_at": r.get::<_, f64>(5)?,
                "finished_at": r.get::<_, f64>(6)?,
                "summary": r.get::<_, String>(7)?,
                "error": r.get::<_, String>(8)?,
            }))
        };
        if let Some(sid) = schedule_id {
            stmt.query_map(params![sid, limit as i64], mapper).unwrap().flatten().collect()
        } else {
            stmt.query_map(params![limit as i64], mapper).unwrap().flatten().collect()
        }
    }

    // ---- Subagent Runs & Workflows & Workflow Templates ----
    pub fn subagent_run_create(
        &self,
        parent_cid: &str,
        child_cid: &str,
        batch_id: &str,
        title: &str,
        role: &str,
        prompt: &str,
    ) -> Result<serde_json::Value> {
        let id = uuid::Uuid::new_v4().to_string()[..12].to_string();
        let ts = now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO subagent_runs (id, parent_conversation_id, child_conversation_id, batch_id, title, role, prompt, status, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'running',?8,?8)",
            params![id, parent_cid, child_cid, batch_id, title, role, prompt, ts],
        )?;
        Ok(serde_json::json!({
            "id": id,
            "parent_conversation_id": parent_cid,
            "child_conversation_id": child_cid,
            "batch_id": batch_id,
            "title": title,
            "role": role,
            "prompt": prompt,
            "status": "running",
            "result": "",
            "error": "",
            "created_at": ts,
            "updated_at": ts,
        }))
    }

    pub fn subagent_run_finish(&self, id: &str, status: &str, result: &str, error: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE subagent_runs SET status=?1, result=?2, error=?3, updated_at=?4 WHERE id=?5",
            params![status, result, error, now_ts(), id],
        )?;
        Ok(())
    }

    /// v2.2.2: parent conversation id for a child conversation (subagent runs
    /// only). Returns None when the conversation is not a subagent child.
    pub fn subagent_parent_of(&self, child_cid: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT parent_conversation_id FROM subagent_runs WHERE child_conversation_id = ?1 ORDER BY created_at DESC LIMIT 1",
            params![child_cid],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .filter(|p| !p.is_empty())
    }

    pub fn subagent_run_get(&self, id: &str) -> Option<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, parent_conversation_id, child_conversation_id, batch_id, title, role, prompt, status, result, error, created_at, updated_at
             FROM subagent_runs WHERE id = ?1",
            params![id],
            |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "parent_conversation_id": r.get::<_, String>(1)?,
                    "child_conversation_id": r.get::<_, String>(2)?,
                    "batch_id": r.get::<_, String>(3)?,
                    "title": r.get::<_, String>(4)?,
                    "role": r.get::<_, String>(5)?,
                    "prompt": r.get::<_, String>(6)?,
                    "status": r.get::<_, String>(7)?,
                    "result": r.get::<_, String>(8)?,
                    "error": r.get::<_, String>(9)?,
                    "created_at": r.get::<_, f64>(10)?,
                    "updated_at": r.get::<_, f64>(11)?,
                }))
            },
        )
        .ok()
    }

    pub fn subagent_run_list(&self, parent: Option<&str>) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let sql = "SELECT id, parent_conversation_id, child_conversation_id, batch_id, title, role, prompt, status, result, error, created_at, updated_at
                   FROM subagent_runs ORDER BY created_at DESC LIMIT 100";
        let mut stmt = conn.prepare(sql).unwrap();
        let items: Vec<serde_json::Value> = stmt
            .query_map([], |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "parent_conversation_id": r.get::<_, String>(1)?,
                    "child_conversation_id": r.get::<_, String>(2)?,
                    "batch_id": r.get::<_, String>(3)?,
                    "title": r.get::<_, String>(4)?,
                    "role": r.get::<_, String>(5)?,
                    "prompt": r.get::<_, String>(6)?,
                    "status": r.get::<_, String>(7)?,
                    "result": r.get::<_, String>(8)?,
                    "error": r.get::<_, String>(9)?,
                    "created_at": r.get::<_, f64>(10)?,
                    "updated_at": r.get::<_, f64>(11)?,
                }))
            })
            .unwrap()
            .flatten()
            .collect();
        if let Some(p) = parent.filter(|s| !s.is_empty()) {
            items.into_iter().filter(|x| x["parent_conversation_id"].as_str() == Some(p)).collect()
        } else {
            items
        }
    }

    pub fn workflow_list(&self) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, conversation_id, title, status, created_at, updated_at FROM workflows ORDER BY created_at DESC LIMIT 50").unwrap();
        let wfs: Vec<(String, String, String, String, f64, f64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .unwrap()
            .flatten()
            .collect();
        drop(stmt);
        wfs.into_iter()
            .map(|(id, cid, title, status, ca, ua)| {
                let mut sstmt = conn
                    .prepare("SELECT step_no, title, prompt, role, status, subagent_run_id, result, error FROM workflow_steps WHERE workflow_id = ?1 ORDER BY step_no ASC")
                    .unwrap();
                let steps: Vec<serde_json::Value> = sstmt
                    .query_map(params![id], |r| {
                        Ok(serde_json::json!({
                            "step_no": r.get::<_, i64>(0)?,
                            "title": r.get::<_, String>(1)?,
                            "prompt": r.get::<_, String>(2)?,
                            "role": r.get::<_, String>(3)?,
                            "status": r.get::<_, String>(4)?,
                            "subagent_run_id": r.get::<_, String>(5)?,
                            "result": r.get::<_, String>(6)?,
                            "error": r.get::<_, String>(7)?,
                        }))
                    })
                    .unwrap()
                    .flatten()
                    .collect();
                serde_json::json!({
                    "id": id,
                    "conversation_id": cid,
                    "title": title,
                    "status": status,
                    "steps": steps,
                    "created_at": ca,
                    "updated_at": ua,
                })
            })
            .collect()
    }

    pub fn workflow_create(&self, cid: &str, title: &str, steps: &[serde_json::Value]) -> Result<serde_json::Value> {
        let id = uuid::Uuid::new_v4().to_string()[..12].to_string();
        let ts = now_ts();
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO workflows (id, conversation_id, title, status, created_at, updated_at) VALUES (?1,?2,?3,'running',?4,?4)",
                params![id, cid, title, ts],
            )?;
            for (idx, st) in steps.iter().enumerate() {
                let sid = uuid::Uuid::new_v4().to_string()[..12].to_string();
                conn.execute(
                    "INSERT INTO workflow_steps (id, workflow_id, step_no, title, prompt, role, status) VALUES (?1,?2,?3,?4,?5,?6,'pending')",
                    params![
                        sid,
                        id,
                        (idx + 1) as i64,
                        st["title"].as_str().unwrap_or("Step"),
                        st["prompt"].as_str().unwrap_or(""),
                        st["role"].as_str().unwrap_or("researcher"),
                    ],
                )?;
            }
        }
        Ok(self.workflow_list().into_iter().find(|w| w["id"].as_str() == Some(&id)).unwrap_or_else(|| serde_json::json!({"id": id})))
    }

    pub fn wf_template_list(&self) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, name, description, steps_json, created_at FROM workflow_templates ORDER BY created_at DESC").unwrap();
        stmt.query_map([], |r| {
            let sjson: String = r.get(3)?;
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "description": r.get::<_, String>(2)?,
                "steps": serde_json::from_str::<serde_json::Value>(&sjson).unwrap_or_else(|_| serde_json::json!([])),
                "created_at": r.get::<_, f64>(4)?,
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn wf_template_create(&self, name: &str, description: &str, steps: &serde_json::Value) -> Result<serde_json::Value> {
        let id = uuid::Uuid::new_v4().to_string()[..12].to_string();
        let ts = now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO workflow_templates (id, name, description, steps_json, created_at) VALUES (?1,?2,?3,?4,?5)",
            params![id, name, description, serde_json::to_string(steps)?, ts],
        )?;
        Ok(serde_json::json!({"id": id, "name": name, "description": description, "steps": steps, "created_at": ts}))
    }

    pub fn wf_template_delete(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM workflow_templates WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---- MCP Servers ----
    pub fn list_mcp_servers(&self) -> Vec<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, name, transport, command, args_json, url, env_json, enabled, source FROM mcp_servers ORDER BY created_at DESC")
            .unwrap();
        stmt.query_map([], |r| {
            let args_s: String = r.get(4)?;
            let env_s: String = r.get(6)?;
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "transport": r.get::<_, String>(2)?,
                "command": r.get::<_, String>(3)?,
                "args": serde_json::from_str::<serde_json::Value>(&args_s).unwrap_or_else(|_| serde_json::json!([])),
                "url": r.get::<_, String>(5)?,
                "env": serde_json::from_str::<serde_json::Value>(&env_s).unwrap_or_else(|_| serde_json::json!({})),
                "enabled": r.get::<_, i64>(7)? != 0,
                "source": r.get::<_, String>(8)?,
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn upsert_mcp_server(&self, item: &serde_json::Value) -> Result<serde_json::Value> {
        let id = item["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()[..10].to_string());
        let name = item["name"].as_str().unwrap_or(&id);
        let transport = item["transport"].as_str().unwrap_or("stdio");
        let command = item["command"].as_str().unwrap_or("");
        let args = item.get("args").cloned().unwrap_or_else(|| serde_json::json!([]));
        let url = item["url"].as_str().unwrap_or("");
        let env = item.get("env").cloned().unwrap_or_else(|| serde_json::json!({}));
        let enabled = item["enabled"].as_bool().unwrap_or(true);
        let source = item["source"].as_str().unwrap_or("manual");

        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO mcp_servers (id, name, transport, command, args_json, url, env_json, enabled, source, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, transport=excluded.transport, command=excluded.command, args_json=excluded.args_json, url=excluded.url, env_json=excluded.env_json, enabled=excluded.enabled",
            params![id, name, transport, command, serde_json::to_string(&args)?, url, serde_json::to_string(&env)?, enabled as i64, source, now_ts()],
        )?;
        Ok(serde_json::json!({"id": id, "name": name, "transport": transport, "command": command, "args": args, "url": url, "env": env, "enabled": enabled, "source": source}))
    }

    pub fn toggle_mcp_server(&self, id: &str, enabled: bool) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("UPDATE mcp_servers SET enabled = ?1 WHERE id = ?2", params![enabled as i64, id])?;
        Ok(n > 0)
    }

    pub fn delete_mcp_server(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM mcp_servers WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }
}
