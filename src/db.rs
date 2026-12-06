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
    pub lightweight: bool,
    pub allow_all_tools: bool,
    pub allow_outside_reads: bool,
    pub review_file_edits: bool,
    pub pinned: bool,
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
    pub status: String,
    pub created_at: f64,
}

pub struct Database {
    conn: Mutex<Connection>,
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
                lightweight INTEGER NOT NULL DEFAULT 1,
                allow_all_tools INTEGER NOT NULL DEFAULT 1,
                allow_outside_reads INTEGER NOT NULL DEFAULT 1,
                review_file_edits INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0,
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
                status TEXT NOT NULL DEFAULT 'done',
                created_at REAL NOT NULL,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_messages_conv ON messages(conversation_id, created_at);

            CREATE TABLE IF NOT EXISTS templates (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                prompt TEXT NOT NULL,
                created_at REAL NOT NULL
            );
            ",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn now_ts() -> f64 {
        chrono::Utc::now().timestamp_millis() as f64 / 1000.0
    }

    pub fn get_setting(&self, key: &str) -> Option<serde_json::Value> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row("SELECT value_json FROM settings WHERE key = ?1", params![key], |r| r.get(0))
            .ok();
        raw.and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn set_setting(&self, key: &str, val: &serde_json::Value) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let raw = serde_json::to_string(val)?;
        conn.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![key, raw],
        )?;
        Ok(())
    }

    pub fn create_session(&self, token_hash: &str, username: &str) -> Result<()> {
        let now = Self::now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (token_hash, username, created_at, last_seen, revoked)
             VALUES (?1, ?2, ?3, ?3, 0)",
            params![token_hash, username, now],
        )?;
        Ok(())
    }

    pub fn validate_session(&self, token_hash: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        let user: Option<String> = conn
            .query_row(
                "SELECT username FROM sessions WHERE token_hash = ?1 AND revoked = 0",
                params![token_hash],
                |r| r.get(0),
            )
            .ok();
        if user.is_some() {
            let _ = conn.execute(
                "UPDATE sessions SET last_seen = ?1 WHERE token_hash = ?2",
                params![Self::now_ts(), token_hash],
            );
        }
        user
    }

    pub fn revoke_session(&self, token_hash: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE sessions SET revoked = 1 WHERE token_hash = ?1", params![token_hash])?;
        Ok(())
    }

    pub fn create_conversation(&self, title: &str, workspace: &str, model: &str) -> Result<Conversation> {
        let now = Self::now_ts();
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let conv = Conversation {
            id: id.clone(),
            title: if title.trim().is_empty() {
                "New conversation".to_string()
            } else {
                title.trim().to_string()
            },
            workspace: workspace.to_string(),
            backend: "primary".to_string(),
            proxy_mode: "direct".to_string(),
            model: if model.trim().is_empty() { "auto".to_string() } else { model.to_string() },
            persona_id: "default".to_string(),
            lightweight: true,
            allow_all_tools: true,
            allow_outside_reads: true,
            review_file_edits: false,
            pinned: false,
            created_at: now,
            updated_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO conversations (id, title, workspace, backend, proxy_mode, model, persona_id,
              lightweight, allow_all_tools, allow_outside_reads, review_file_edits, pinned, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                conv.id, conv.title, conv.workspace, conv.backend, conv.proxy_mode, conv.model,
                conv.persona_id, conv.lightweight as i32, conv.allow_all_tools as i32,
                conv.allow_outside_reads as i32, conv.review_file_edits as i32,
                conv.pinned as i32, conv.created_at, conv.updated_at
            ],
        )?;
        Ok(conv)
    }

    pub fn list_conversations(&self, query: Option<&str>) -> Result<Vec<Conversation>> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let (sql, q_param) = if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
            (
                "SELECT id, title, workspace, backend, proxy_mode, model, persona_id,
                        lightweight, allow_all_tools, allow_outside_reads, review_file_edits,
                        pinned, created_at, updated_at
                 FROM conversations WHERE title LIKE ?1
                 ORDER BY pinned DESC, updated_at DESC LIMIT 200",
                Some(format!("%{}%", q.trim())),
            )
        } else {
            (
                "SELECT id, title, workspace, backend, proxy_mode, model, persona_id,
                        lightweight, allow_all_tools, allow_outside_reads, review_file_edits,
                        pinned, created_at, updated_at
                 FROM conversations
                 ORDER BY pinned DESC, updated_at DESC LIMIT 200",
                None,
            )
        };
        let mut stmt = conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Conversation> {
            Ok(Conversation {
                id: r.get(0)?,
                title: r.get(1)?,
                workspace: r.get(2)?,
                backend: r.get(3)?,
                proxy_mode: r.get(4)?,
                model: r.get(5)?,
                persona_id: r.get(6)?,
                lightweight: r.get::<_, i32>(7)? != 0,
                allow_all_tools: r.get::<_, i32>(8)? != 0,
                allow_outside_reads: r.get::<_, i32>(9)? != 0,
                review_file_edits: r.get::<_, i32>(10)? != 0,
                pinned: r.get::<_, i32>(11)? != 0,
                created_at: r.get(12)?,
                updated_at: r.get(13)?,
            })
        };
        if let Some(qp) = q_param {
            let rows = stmt.query_map(params![qp], map_row)?;
            for c in rows.flatten() {
                out.push(c);
            }
        } else {
            let rows = stmt.query_map([], map_row)?;
            for c in rows.flatten() {
                out.push(c);
            }
        }
        Ok(out)
    }

    pub fn get_conversation(&self, id: &str) -> Option<Conversation> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, title, workspace, backend, proxy_mode, model, persona_id,
                    lightweight, allow_all_tools, allow_outside_reads, review_file_edits,
                    pinned, created_at, updated_at
             FROM conversations WHERE id = ?1",
            params![id],
            |r| {
                Ok(Conversation {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    workspace: r.get(2)?,
                    backend: r.get(3)?,
                    proxy_mode: r.get(4)?,
                    model: r.get(5)?,
                    persona_id: r.get(6)?,
                    lightweight: r.get::<_, i32>(7)? != 0,
                    allow_all_tools: r.get::<_, i32>(8)? != 0,
                    allow_outside_reads: r.get::<_, i32>(9)? != 0,
                    review_file_edits: r.get::<_, i32>(10)? != 0,
                    pinned: r.get::<_, i32>(11)? != 0,
                    created_at: r.get(12)?,
                    updated_at: r.get(13)?,
                })
            },
        )
        .ok()
    }

    pub fn update_conversation_title(&self, id: &str, title: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE conversations SET title = ?1, updated_at = ?2 WHERE id = ?3",
            params![title, Self::now_ts(), id],
        )?;
        Ok(())
    }

    pub fn update_conversation_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE conversations SET pinned = ?1, updated_at = ?2 WHERE id = ?3",
            params![pinned as i32, Self::now_ts(), id],
        )?;
        Ok(())
    }

    pub fn delete_conversation(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM conversations WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn add_message(&self, conversation_id: &str, role: &str, content: &str, status: &str) -> Result<Message> {
        let now = Self::now_ts();
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let msg = Message {
            id: id.clone(),
            conversation_id: conversation_id.to_string(),
            role: role.to_string(),
            content: content.to_string(),
            thoughts: String::new(),
            tools: serde_json::json!([]),
            segments: serde_json::json!([]),
            usage: serde_json::json!({}),
            status: status.to_string(),
            created_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, status, created_at)
             VALUES (?1, ?2, ?3, ?4, '', '[]', '[]', '{}', ?5, ?6)",
            params![msg.id, msg.conversation_id, msg.role, msg.content, msg.status, msg.created_at],
        )?;
        let _ = conn.execute(
            "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
            params![now, conversation_id],
        );
        Ok(msg)
    }

    pub fn update_message(
        &self,
        id: &str,
        content: &str,
        thoughts: &str,
        tools: &serde_json::Value,
        segments: &serde_json::Value,
        usage: &serde_json::Value,
        status: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE messages SET content = ?1, thoughts = ?2, tools_json = ?3, segments_json = ?4, usage_json = ?5, status = ?6 WHERE id = ?7",
            params![
                content,
                thoughts,
                serde_json::to_string(tools)?,
                serde_json::to_string(segments)?,
                serde_json::to_string(usage)?,
                status,
                id
            ],
        )?;
        Ok(())
    }

    pub fn list_messages(&self, conversation_id: &str, limit: usize) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, status, created_at
             FROM messages WHERE conversation_id = ?1
             ORDER BY created_at ASC, rowid ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![conversation_id, limit as i64], |r| {
            let tools_s: String = r.get(5)?;
            let segs_s: String = r.get(6)?;
            let usage_s: String = r.get(7)?;
            Ok(Message {
                id: r.get(0)?,
                conversation_id: r.get(1)?,
                role: r.get(2)?,
                content: r.get(3)?,
                thoughts: r.get(4)?,
                tools: serde_json::from_str(&tools_s).unwrap_or_else(|_| serde_json::json!([])),
                segments: serde_json::from_str(&segs_s).unwrap_or_else(|_| serde_json::json!([])),
                usage: serde_json::from_str(&usage_s).unwrap_or_else(|_| serde_json::json!({})),
                status: r.get(8)?,
                created_at: r.get(9)?,
            })
        })?;
        Ok(rows.flatten().collect())
    }
}
