use std::collections::HashSet;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::{now_ts, Database};

#[derive(Debug, Clone, Default)]
pub struct RecoveryReport {
    pub interrupted_cids: Vec<String>,
    pub settled_plans: Vec<String>,
}

impl Database {
    /// Recover any in-flight messages / subagents / workflows / frozen plan cards orphaned by crash/reboot.
    pub fn recover_orphaned_state(&self) -> Vec<String> {
        self.recover_orphaned_state_detailed().interrupted_cids
    }

    /// Detailed crash-recovery pass: settles interrupted messages, frozen plan cards & segments,
    /// queued/running subagents, and running workflows atomically inside a single transaction.
    pub fn recover_orphaned_state_detailed(&self) -> RecoveryReport {
        let now = now_ts();
        let mut report = RecoveryReport::default();
        let mut conn = self.conn();
        let Ok(tx) = conn.transaction() else {
            return report;
        };

        let mut streaming_rows: Vec<(String, String)> = Vec::new();
        if let Ok(mut stmt) = tx.prepare(
            "SELECT id, conversation_id FROM messages WHERE status IN ('running', 'streaming') ORDER BY created_at DESC, rowid DESC",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                streaming_rows.extend(rows.flatten());
            }
        }

        let mut seen_cids: HashSet<String> = HashSet::new();
        for (mid, cid) in streaming_rows {
            if let Err(e) = settle_message_steps_segment(&tx, &mid) {
                tracing::warn!("failed settling message steps segment {mid}: {e}");
            }
            if !seen_cids.insert(cid.clone()) {
                continue;
            }
            report.interrupted_cids.push(cid.clone());
            if let Ok(rows) = plan_steps_get_inner(&tx, &cid) {
                if !rows.is_empty()
                    && rows.iter().any(|s| {
                        !crate::tools::is_complete_step_status(
                            s["status"].as_str().unwrap_or(""),
                        )
                    })
                {
                    let settled: Vec<Value> = rows
                        .iter()
                        .map(|s| {
                            let st = s["status"].as_str().unwrap_or("pending");
                            if !crate::tools::is_complete_step_status(st) {
                                json!({"title": s["title"].as_str().unwrap_or(""), "status": "failed"})
                            } else {
                                s.clone()
                            }
                        })
                        .collect();
                    if let Ok(payload) = serde_json::to_string(&settled) {
                        if let Err(e) = tx.execute(
                            "INSERT INTO plan_steps (conversation_id, steps_json, updated_at) VALUES (?1, ?2, ?3)
                             ON CONFLICT(conversation_id) DO UPDATE SET steps_json = excluded.steps_json, updated_at = excluded.updated_at",
                            params![cid, payload, now],
                        ) {
                            tracing::warn!("failed settling plan_steps for {cid}: {e}");
                        } else {
                            report.settled_plans.push(cid);
                        }
                    }
                }
            }
        }

        if let Err(e) = tx.execute(
            "UPDATE messages SET status = 'interrupted' WHERE status IN ('running', 'streaming')",
            [],
        ) {
            tracing::warn!("failed updating interrupted messages: {e}");
        }
        if let Err(e) = tx.execute(
            "UPDATE subagent_runs SET status = 'error', error = 'Interrupted by server restart', finished_at = ?1, updated_at = ?1 WHERE status IN ('running', 'queued')",
            params![now],
        ) {
            tracing::warn!("failed updating orphaned subagent_runs: {e}");
        }
        if let Err(e) = tx.execute(
            "UPDATE workflows SET status = 'failed', updated_at = ?1 WHERE status = 'running'",
            params![now],
        ) {
            tracing::warn!("failed updating orphaned workflows: {e}");
        }
        let _ = tx.commit();
        report
    }
}

fn plan_steps_get_inner(conn: &Connection, cid: &str) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare("SELECT steps_json FROM plan_steps WHERE conversation_id = ?1")?;
    let raw: String = stmt
        .query_row(params![cid], |r| r.get::<_, String>(0))
        .unwrap_or_else(|_| "[]".to_string());
    Ok(serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default())
}

fn settle_message_steps_segment(conn: &Connection, mid: &str) -> rusqlite::Result<()> {
    let raw: String = conn.query_row(
        "SELECT segments_json FROM messages WHERE id = ?1",
        params![mid],
        |r| r.get::<_, String>(0),
    )?;
    let Ok(Value::Array(mut segs)) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    let mut changed = false;
    for seg in segs.iter_mut() {
        if seg.get("type").and_then(|v| v.as_str()) == Some("steps") {
            if let Some(rows) = seg.get_mut("steps").and_then(|v| v.as_array_mut()) {
                for row in rows.iter_mut() {
                    let st = row
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pending");
                    if !crate::tools::is_complete_step_status(st) {
                        row["status"] = json!("failed");
                        changed = true;
                    }
                }
            }
        }
    }
    if changed {
        conn.execute(
            "UPDATE messages SET segments_json = ?1 WHERE id = ?2",
            params![
                serde_json::to_string(&segs).unwrap_or_else(|_| "[]".to_string()),
                mid
            ],
        )?;
    }
    Ok(())
}
