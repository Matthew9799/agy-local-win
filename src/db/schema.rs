use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use super::{now_ts, Database};

fn ensure_column(conn: &Connection, table: &str, column: &str, ddl: &str) {
    let mut stmt = match conn.prepare(&format!("PRAGMA table_info({})", table)) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("schema table_info failed for {table}: {e}");
            return;
        }
    };
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .ok()
        .map(|rows| rows.flatten().any(|name| name == column))
        .unwrap_or(false);
    if !exists {
        if let Err(e) = conn.execute(
            &format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, ddl),
            [],
        ) {
            tracing::warn!("schema migration failed adding {table}.{column}: {e}");
        }
    }
}

impl Database {
    pub(super) fn init_schema(&self) -> Result<()> {
        let conn = self.conn();
        conn.execute_batch(
            "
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
                mcp_servers_json TEXT NOT NULL DEFAULT '[]',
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

        ensure_column(&conn, "conversations", "reasoning_level", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "conversations", "summary", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "conversations", "summary_updated_at", "REAL NOT NULL DEFAULT 0");
        ensure_column(&conn, "conversations", "resume_note", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "conversations", "mcp_servers_json", "TEXT NOT NULL DEFAULT '[]'");
        // v5.5.8+ (port): MCP server registry enrichment — description +
        // source_path let the scanner dedupe re-discovered scripts and let the
        // Settings UI show provenance (mirrors agy-local-web's registry fields).
        ensure_column(&conn, "mcp_servers", "description", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "mcp_servers", "source_path", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "messages", "file_changes_json", "TEXT NOT NULL DEFAULT '[]'");
        ensure_column(&conn, "messages", "hidden", "INTEGER NOT NULL DEFAULT 0");

        // v2.3.0: Subagent parity columns (port of agy-local-web v5.4.5-v5.4.9).
        ensure_column(&conn, "subagent_runs", "finished_at", "REAL");
        ensure_column(&conn, "subagent_runs", "stage", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "messages_json", "TEXT NOT NULL DEFAULT '[]'");
        ensure_column(&conn, "subagent_runs", "tokens", "INTEGER NOT NULL DEFAULT 0");
        ensure_column(&conn, "subagent_runs", "model", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "workspace", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "source", "TEXT NOT NULL DEFAULT 'orchestrator'");
        ensure_column(&conn, "subagent_runs", "read_only", "INTEGER NOT NULL DEFAULT 0");

        let migrated: Option<String> = conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params!["allow_all_tools_default_migrated"],
                |r| r.get(0),
            )
            .optional()?;
        if migrated.is_none() {
            conn.execute(
                "UPDATE conversations SET allow_all_tools = 0 WHERE allow_all_tools = 1",
                [],
            )?;
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value_json) VALUES (?1, ?2)",
                params!["allow_all_tools_default_migrated", "\"true\""],
            )?;
        }

        conn.execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_subagent_runs_parent ON subagent_runs(parent_conversation_id, created_at);
            CREATE INDEX IF NOT EXISTS idx_subagent_runs_child ON subagent_runs(child_conversation_id);
            CREATE INDEX IF NOT EXISTS idx_subagent_runs_batch ON subagent_runs(batch_id);
            CREATE INDEX IF NOT EXISTS idx_subagent_runs_status ON subagent_runs(status);
            CREATE INDEX IF NOT EXISTS idx_conversations_pinned_updated ON conversations(pinned, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_messages_streaming ON messages(status) WHERE status IN ('running', 'streaming');
            CREATE INDEX IF NOT EXISTS idx_artifacts_created ON artifacts(created_at DESC);
            ",
        )?;

        Ok(())
    }

    pub(super) fn seed_defaults(&self) -> Result<()> {
        let conn = self.conn();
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
}
