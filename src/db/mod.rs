//! SQLite database layer split across cohesive domain submodules.

mod agent_state;
mod auth;
mod backup;
mod conversations;
mod library;
mod messages;
mod recovery;
mod row_map;
mod schedules;
mod schema;
mod settings;
mod subagents;
mod workflows;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::util::lock_unpoison;
pub use crate::util::now_ts;
pub use agent_state::{build_mandatory_notes_block, AgentNoteRow, MANDATORY_NOTE_TAG};
pub use recovery::RecoveryReport;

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
    #[serde(default)]
    pub mcp_servers: Vec<String>,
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
    pub hidden: bool,
}

pub fn hex12() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

pub fn hex10() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_string()
}

pub struct Database {
    conn: Mutex<Connection>,
    db_path: PathBuf,
    db_dir: PathBuf,
    session_cache: Mutex<HashMap<String, (Instant, Option<String>)>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        let db_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let db = Self {
            conn: Mutex::new(conn),
            db_path: path.to_path_buf(),
            db_dir,
            session_cache: Mutex::new(HashMap::new()),
        };
        db.init_schema()?;
        db.seed_defaults()?;
        Ok(db)
    }

    pub(super) fn conn(&self) -> MutexGuard<'_, Connection> {
        lock_unpoison(&self.conn)
    }

    pub(super) fn session_cache(&self) -> MutexGuard<'_, HashMap<String, (Instant, Option<String>)>> {
        lock_unpoison(&self.session_cache)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn db_dir(&self) -> &Path {
        &self.db_dir
    }

    pub fn checkpoint_wal(&self) {
        let conn = self.conn();
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
}
