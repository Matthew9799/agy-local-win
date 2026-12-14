use anyhow::Result;
use rusqlite::params;

use super::{hex10, hex12, now_ts, Database};

impl Database {
    pub fn list_schedules(&self) -> Vec<serde_json::Value> {
        let conn = self.conn();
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
        self.list_schedules()
            .into_iter()
            .find(|s| s["id"].as_str() == Some(id))
    }

    #[allow(clippy::too_many_arguments)]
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
        let id = hex12();
        let ts = now_ts();
        let steps_json = serde_json::to_string(steps)?;
        let conn = self.conn();
        conn.execute(
            "INSERT INTO schedules (id, name, cron_expr, prompt, workspace, backend, persona_id, enabled, next_run_at, last_run_at, steps_json, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,0,?10,?11)",
            params![
                id,
                name,
                cron_expr,
                prompt,
                workspace,
                backend,
                persona_id,
                enabled as i64,
                next_run_at,
                steps_json,
                ts
            ],
        )?;
        drop(conn);
        Ok(self
            .get_schedule(&id)
            .unwrap_or_else(|| serde_json::json!({"id": id})))
    }

    pub fn update_schedule(
        &self,
        id: &str,
        patch: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>> {
        {
            let conn = self.conn();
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
            if let Some(v) = patch.get("backend").and_then(|v| v.as_str()) {
                conn.execute("UPDATE schedules SET backend = ?1 WHERE id = ?2", params![v, id])?;
            }
            if let Some(v) = patch.get("persona_id").and_then(|v| v.as_str()) {
                conn.execute("UPDATE schedules SET persona_id = ?1 WHERE id = ?2", params![v, id])?;
            }
            if let Some(v) = patch
                .get("enabled")
                .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0)))
            {
                conn.execute(
                    "UPDATE schedules SET enabled = ?1 WHERE id = ?2",
                    params![v as i64, id],
                )?;
            }
            if let Some(v) = patch.get("next_run_at").and_then(|v| v.as_f64()) {
                conn.execute(
                    "UPDATE schedules SET next_run_at = ?1 WHERE id = ?2",
                    params![v, id],
                )?;
            }
            if let Some(v) = patch.get("last_run_at").and_then(|v| v.as_f64()) {
                conn.execute(
                    "UPDATE schedules SET last_run_at = ?1 WHERE id = ?2",
                    params![v, id],
                )?;
            }
        }
        Ok(self.get_schedule(id))
    }

    pub fn delete_schedule(&self, id: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let _ = tx.execute("DELETE FROM schedule_runs WHERE schedule_id = ?1", params![id]);
        let n = tx.execute("DELETE FROM schedules WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    pub fn create_schedule_run(&self, schedule_id: &str, conversation_id: &str) -> Result<String> {
        let id = hex10();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO schedule_runs (id, schedule_id, conversation_id, status, started_at) VALUES (?1,?2,?3,'running',?4)",
            params![id, schedule_id, conversation_id, now_ts()],
        )?;
        Ok(id)
    }

    pub fn finish_schedule_run(
        &self,
        id: &str,
        status: &str,
        summary: &str,
        error: &str,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE schedule_runs SET status=?1, finished_at=?2, summary=?3, error=?4 WHERE id=?5",
            params![status, now_ts(), summary, error, id],
        )?;
        Ok(())
    }

    pub fn list_schedule_runs(
        &self,
        schedule_id: Option<&str>,
        limit: usize,
    ) -> Vec<serde_json::Value> {
        let conn = self.conn();
        let lim = limit.clamp(1, 500) as i64;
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
            stmt.query_map(params![sid, lim], mapper)
                .unwrap()
                .flatten()
                .collect()
        } else {
            stmt.query_map(params![lim], mapper)
                .unwrap()
                .flatten()
                .collect()
        }
    }
}
