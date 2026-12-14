use anyhow::Result;
use rusqlite::params;

use super::row_map::row_to_msg;
use super::{hex12, now_ts, Database, Message};

const MSG_SELECT_COLS: &str = "id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, file_changes_json, status, created_at, hidden";

impl Database {
    pub fn add_message(
        &self,
        conversation_id: &str,
        role: &str,
        content: &str,
        status: &str,
    ) -> Result<Message> {
        self.add_message_with_flags(conversation_id, role, content, status, false)
    }

    pub fn add_message_with_flags(
        &self,
        conversation_id: &str,
        role: &str,
        content: &str,
        status: &str,
        hidden: bool,
    ) -> Result<Message> {
        let id = hex12();
        let ts = now_ts();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, file_changes_json, hidden, status, created_at)
             VALUES (?1,?2,?3,?4,'','[]','[]','{}','[]',?5,?6,?7)",
            params![id, conversation_id, role, content, hidden as i64, status, ts],
        )?;
        tx.execute(
            "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
            params![ts, conversation_id],
        )?;
        tx.commit()?;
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

    #[allow(clippy::too_many_arguments)]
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
        let conn = self.conn();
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

    pub fn get_messages(&self, conversation_id: &str) -> Vec<Message> {
        let conn = self.conn();
        let sql = format!(
            "SELECT {} FROM messages WHERE conversation_id = ?1 ORDER BY created_at ASC, rowid ASC",
            MSG_SELECT_COLS
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return Vec::new();
        };
        stmt.query_map(params![conversation_id], row_to_msg)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn get_visible_messages(&self, conversation_id: &str) -> Vec<Message> {
        self.get_messages(conversation_id)
            .into_iter()
            .filter(|m| !m.hidden)
            .collect()
    }

    pub fn get_message(&self, message_id: &str) -> Option<Message> {
        let conn = self.conn();
        let sql = format!("SELECT {} FROM messages WHERE id = ?1", MSG_SELECT_COLS);
        conn.query_row(&sql, params![message_id], row_to_msg).ok()
    }

    pub fn last_user_message_ts(&self, cid: &str) -> Option<f64> {
        let conn = self.conn();
        conn.query_row(
            "SELECT MAX(created_at) FROM messages WHERE conversation_id = ?1 AND role = 'user'",
            params![cid],
            |r| r.get::<_, Option<f64>>(0),
        )
        .ok()
        .flatten()
    }

    pub fn regenerate_prepare(&self, cid: &str) -> Result<Option<String>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let last_user: Option<(String, String, f64, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT id, content, created_at, rowid FROM messages
                 WHERE conversation_id = ?1 AND hidden = 0 AND role = 'user'
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
            )?;
            let mut rows = stmt.query_map(params![cid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            rows.next().transpose()?
        };
        let Some((_uid, prompt, cutoff_ts, cutoff_rid)) = last_user else {
            return Ok(None);
        };
        tx.execute(
            "DELETE FROM messages WHERE conversation_id = ?1 AND (created_at > ?2 OR (created_at = ?2 AND rowid >= ?3))",
            params![cid, cutoff_ts, cutoff_rid],
        )?;
        let _ = tx.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![format!("live_transcript:{}", cid)],
        );
        tx.commit()?;
        Ok(Some(prompt))
    }
}
