use anyhow::Result;
use rusqlite::params;

use super::{hex12, now_ts, Database};

impl Database {
    pub fn workflow_list(&self) -> Vec<serde_json::Value> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT id, conversation_id, title, status, created_at, updated_at FROM workflows ORDER BY created_at DESC LIMIT 50")
            .unwrap();
        let wfs: Vec<(String, String, String, String, f64, f64)> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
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

    pub fn workflow_create(
        &self,
        cid: &str,
        title: &str,
        steps: &[serde_json::Value],
    ) -> Result<serde_json::Value> {
        let id = hex12();
        let ts = now_ts();
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO workflows (id, conversation_id, title, status, created_at, updated_at) VALUES (?1,?2,?3,'running',?4,?4)",
                params![id, cid, title, ts],
            )?;
            for (idx, st) in steps.iter().enumerate() {
                let sid = hex12();
                tx.execute(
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
            tx.commit()?;
        }
        Ok(self
            .workflow_list()
            .into_iter()
            .find(|w| w["id"].as_str() == Some(&id))
            .unwrap_or_else(|| serde_json::json!({"id": id})))
    }

    pub fn workflow_delete(&self, wid: &str) -> bool {
        let mut conn = self.conn();
        let Ok(tx) = conn.transaction() else {
            return false;
        };
        let _ = tx.execute("DELETE FROM workflow_steps WHERE workflow_id = ?1", params![wid]);
        let n = tx
            .execute("DELETE FROM workflows WHERE id = ?1", params![wid])
            .unwrap_or(0);
        let _ = tx.commit();
        n > 0
    }

    pub fn wf_template_list(&self) -> Vec<serde_json::Value> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT id, name, description, steps_json, created_at FROM workflow_templates ORDER BY created_at DESC")
            .unwrap();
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

    pub fn wf_template_create(
        &self,
        name: &str,
        description: &str,
        steps: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let id = hex12();
        let ts = now_ts();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO workflow_templates (id, name, description, steps_json, created_at) VALUES (?1,?2,?3,?4,?5)",
            params![id, name, description, serde_json::to_string(steps)?, ts],
        )?;
        Ok(serde_json::json!({"id": id, "name": name, "description": description, "steps": steps, "created_at": ts}))
    }

    pub fn wf_template_delete(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let n = conn.execute("DELETE FROM workflow_templates WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }
}
