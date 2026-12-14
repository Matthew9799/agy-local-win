use anyhow::Result;
use rusqlite::params;

use super::{now_ts, Database};

impl Database {
    pub fn plan_steps_get(&self, cid: &str) -> Vec<serde_json::Value> {
        let conn = self.conn();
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

    pub fn plan_steps_has_open(&self, cid: &str) -> bool {
        self.plan_steps_get(cid).iter().any(|s| {
            !crate::tools::is_complete_step_status(s["status"].as_str().unwrap_or(""))
        })
    }

    pub fn plan_steps_set(&self, cid: &str, steps: &[serde_json::Value]) -> Result<()> {
        let payload = serde_json::to_string(steps)?;
        let conn = self.conn();
        conn.execute(
            "INSERT INTO plan_steps (conversation_id, steps_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(conversation_id) DO UPDATE SET steps_json = excluded.steps_json, updated_at = excluded.updated_at",
            params![cid, payload, now_ts()],
        )?;
        Ok(())
    }

    pub fn plan_steps_delete(&self, cid: &str) -> bool {
        let conn = self.conn();
        conn.execute("DELETE FROM plan_steps WHERE conversation_id = ?1", params![cid])
            .unwrap_or(0)
            > 0
    }
}
