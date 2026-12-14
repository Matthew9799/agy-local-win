use anyhow::Result;
use rusqlite::params;
use serde_json::{json, Value};

use super::row_map::{row_to_object, row_to_subagent_run, SqlUpdateBuilder};
use super::{hex12, now_ts, Database};

impl Database {
    #[allow(clippy::too_many_arguments)]
    pub fn subagent_run_create(
        &self,
        parent_cid: &str,
        child_cid: &str,
        batch_id: &str,
        title: &str,
        role: &str,
        prompt: &str,
    ) -> Result<Value> {
        self.subagent_run_create_full(parent_cid, title, prompt, child_cid, batch_id, role, "", "", "orchestrator")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn subagent_run_create_full(
        &self,
        parent_cid: &str,
        title: &str,
        prompt: &str,
        child_cid: &str,
        batch_id: &str,
        role: &str,
        model: &str,
        workspace: &str,
        source: &str,
    ) -> Result<Value> {
        let rid = hex12();
        let now = now_ts();
        let clean_title: String = title.trim().chars().take(120).collect();
        let clean_role: String = role.chars().take(60).collect();
        let clean_model: String = model.chars().take(120).collect();
        let clean_ws: String = workspace.chars().take(300).collect();
        let clean_src: String = source.chars().take(30).collect();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO subagent_runs (id, parent_conversation_id, child_conversation_id, batch_id, title, role, prompt, status, created_at, updated_at, model, workspace, source, stage, messages_json, tokens, read_only)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'running',?8,?8,?9,?10,?11,'','[]',0,0)",
            params![
                rid,
                parent_cid,
                child_cid,
                batch_id,
                clean_title,
                clean_role,
                prompt,
                now,
                clean_model,
                clean_ws,
                clean_src
            ],
        )?;
        conn.query_row("SELECT * FROM subagent_runs WHERE id = ?1", params![rid], row_to_subagent_run)
            .map_err(Into::into)
    }

    pub fn subagent_run_set_read_only(&self, rid: &str, read_only: bool) {
        let conn = self.conn();
        let _ = conn.execute(
            "UPDATE subagent_runs SET read_only = ?1 WHERE id = ?2",
            params![read_only as i64, rid],
        );
    }

    pub fn subagent_run_finish(&self, id: &str, status: &str, result: &str, error: &str) -> Result<()> {
        let _ = self.subagent_run_update(id, Some(status), Some(result), Some(error), None, None);
        Ok(())
    }

    pub fn subagent_parent_of(&self, child_cid: &str) -> Option<String> {
        let conn = self.conn();
        conn.query_row(
            "SELECT parent_conversation_id FROM subagent_runs WHERE child_conversation_id = ?1 ORDER BY created_at DESC LIMIT 1",
            params![child_cid],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .filter(|p| !p.is_empty())
    }

    pub fn subagent_run_get(&self, id: &str) -> Option<Value> {
        let conn = self.conn();
        conn.query_row("SELECT * FROM subagent_runs WHERE id = ?1", params![id], row_to_subagent_run)
            .ok()
    }

    pub fn subagent_run_update(
        &self,
        rid: &str,
        status: Option<&str>,
        result: Option<&str>,
        error: Option<&str>,
        stage: Option<&str>,
        tokens: Option<u64>,
    ) -> Option<Value> {
        let now = now_ts();
        let mut builder = SqlUpdateBuilder::new();
        builder.push_real("updated_at", now);
        if let Some(st) = status {
            builder.push_str("status", st);
            if matches!(st, "done" | "error" | "cancelled") {
                builder.push_real("finished_at", now);
            }
        }
        if let Some(r) = result {
            builder.push_str("result", r.chars().take(20000).collect::<String>());
        }
        if let Some(e) = error {
            builder.push_str("error", e.chars().take(4000).collect::<String>());
        }
        if let Some(s) = stage {
            builder.push_str("stage", s.chars().take(200).collect::<String>());
        }
        if let Some(t) = tokens {
            builder.push_i64("tokens", t as i64);
        }
        let conn = self.conn();
        let _ = builder.execute(
            &conn,
            "subagent_runs",
            "id = ?",
            [rusqlite::types::Value::Text(rid.to_string())],
        );
        conn.query_row("SELECT * FROM subagent_runs WHERE id = ?1", params![rid], row_to_subagent_run)
            .ok()
    }

    pub fn subagent_run_list(&self, parent: Option<&str>) -> Vec<Value> {
        self.subagent_runs_list(parent, 100, "")
    }

    pub fn subagent_runs_list(
        &self,
        parent_cid: Option<&str>,
        limit: usize,
        batch_id: &str,
    ) -> Vec<Value> {
        let conn = self.conn();
        let mut clauses = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(p) = parent_cid.filter(|s| !s.is_empty()) {
            clauses.push("parent_conversation_id = ?");
            vals.push(rusqlite::types::Value::Text(p.to_string()));
        }
        if !batch_id.is_empty() {
            clauses.push("batch_id = ?");
            vals.push(rusqlite::types::Value::Text(batch_id.to_string()));
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        let order = if !batch_id.is_empty() && parent_cid.map(|s| s.is_empty()).unwrap_or(true) {
            "ASC"
        } else {
            "DESC"
        };
        vals.push(rusqlite::types::Value::Integer(limit.clamp(1, 500) as i64));
        let sql = format!(
            "SELECT * FROM subagent_runs {}ORDER BY created_at {} LIMIT ?",
            where_sql, order
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return Vec::new();
        };
        stmt.query_map(rusqlite::params_from_iter(vals), row_to_subagent_run)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn subagent_active_count(&self, parent_cid: Option<&str>) -> usize {
        let conn = self.conn();
        if let Some(p) = parent_cid.filter(|s| !s.is_empty()) {
            conn.query_row(
                "SELECT COUNT(*) FROM subagent_runs WHERE status IN ('queued', 'running') AND parent_conversation_id = ?1",
                params![p],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize
        } else {
            conn.query_row(
                "SELECT COUNT(*) FROM subagent_runs WHERE status IN ('queued', 'running')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize
        }
    }

    pub fn subagent_batches_list(&self, parent_cid: Option<&str>, limit: usize) -> Vec<Value> {
        let conn = self.conn();
        let lim = limit.clamp(1, 500) as i64;
        if let Some(p) = parent_cid.filter(|s| !s.is_empty()) {
            let Ok(mut stmt) = conn.prepare(
                "SELECT batch_id, COUNT(*) AS n, SUM(tokens) AS tokens, MIN(created_at) AS started, MAX(COALESCE(finished_at, created_at)) AS ended
                 FROM subagent_runs WHERE batch_id != '' AND parent_conversation_id = ?1 GROUP BY batch_id ORDER BY started DESC LIMIT ?2",
            ) else {
                return Vec::new();
            };
            stmt.query_map(params![p, lim], row_to_object)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        } else {
            let Ok(mut stmt) = conn.prepare(
                "SELECT batch_id, COUNT(*) AS n, SUM(tokens) AS tokens, MIN(created_at) AS started, MAX(COALESCE(finished_at, created_at)) AS ended
                 FROM subagent_runs WHERE batch_id != '' GROUP BY batch_id ORDER BY started DESC LIMIT ?1",
            ) else {
                return Vec::new();
            };
            stmt.query_map(params![lim], row_to_object)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        }
    }

    pub fn subagent_run_add_message(&self, rid: &str, role: &str, text: &str) -> Option<Value> {
        let conn = self.conn();
        let raw: String = conn
            .query_row(
                "SELECT messages_json FROM subagent_runs WHERE id = ?1",
                params![rid],
                |r| r.get(0),
            )
            .ok()?;
        let mut arr: Vec<Value> = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        arr.push(json!({
            "role": role.chars().take(20).collect::<String>(),
            "text": text.chars().take(8000).collect::<String>(),
            "ts": now_ts(),
        }));
        let js = serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string());
        let _ = conn.execute(
            "UPDATE subagent_runs SET messages_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![js, now_ts(), rid],
        );
        conn.query_row("SELECT * FROM subagent_runs WHERE id = ?1", params![rid], row_to_subagent_run)
            .ok()
    }

    pub fn subagent_run_messages(&self, rid: &str) -> Vec<Value> {
        let Some(run) = self.subagent_run_get(rid) else {
            return Vec::new();
        };
        let raw = run["messages_json"].as_str().unwrap_or("[]");
        serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    pub fn subagent_batch_stats(&self, batch_id: &str) -> Value {
        let conn = self.conn();
        let mut total = 0usize;
        let mut done = 0usize;
        let mut failed = 0usize;
        let mut queued = 0usize;
        let mut running = 0usize;
        let mut tokens = 0u64;
        if let Ok(mut stmt) = conn.prepare(
            "SELECT status, COUNT(*), COALESCE(SUM(tokens), 0) FROM subagent_runs WHERE batch_id = ?1 GROUP BY status",
        ) {
            if let Ok(rows) = stmt.query_map(params![batch_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            }) {
                for (st, cnt_i, tok_i) in rows.flatten() {
                    let cnt = cnt_i.max(0) as usize;
                    total += cnt;
                    tokens = tokens.saturating_add(tok_i.max(0) as u64);
                    match st.as_str() {
                        "done" => done += cnt,
                        "error" | "cancelled" => failed += cnt,
                        "queued" => queued += cnt,
                        "running" => running += cnt,
                        _ => {}
                    }
                }
            }
        }
        json!({
            "batch_id": batch_id,
            "total": total,
            "done": done,
            "failed": failed,
            "queued": queued,
            "running": running,
            "tokens": tokens,
            "finished": total > 0 && (done + failed) >= total,
        })
    }
}
