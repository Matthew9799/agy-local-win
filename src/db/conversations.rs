use anyhow::Result;
use rusqlite::params;
use serde_json::Value;

use super::row_map::row_to_conv;
use super::{hex12, now_ts, Conversation, Database};

const CONV_SELECT_COLS: &str = "id, title, workspace, backend, proxy_mode, model, persona_id, reasoning_level,
    lightweight, allow_all_tools, allow_outside_reads, review_file_edits, pinned,
    summary, summary_updated_at, resume_note, created_at, updated_at, mcp_servers_json";

impl Database {
    #[allow(clippy::too_many_arguments)]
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
        self.create_conversation_full(
            title,
            workspace,
            backend,
            "direct",
            model,
            persona_id,
            reasoning_level,
            true,
            allow_all_tools,
            allow_outside_reads,
            review_file_edits,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_conversation_full(
        &self,
        title: &str,
        workspace: &str,
        backend: &str,
        proxy_mode: &str,
        model: &str,
        persona_id: &str,
        reasoning_level: &str,
        lightweight: bool,
        allow_all_tools: bool,
        allow_outside_reads: bool,
        review_file_edits: bool,
        mcp_servers: &[String],
    ) -> Result<Conversation> {
        let id = hex12();
        let ts = now_ts();
        let mcp_json = serde_json::to_string(mcp_servers).unwrap_or_else(|_| "[]".to_string());
        let conn = self.conn();
        conn.execute(
            "INSERT INTO conversations
             (id, title, workspace, backend, proxy_mode, model, persona_id, reasoning_level, lightweight, allow_all_tools, allow_outside_reads, review_file_edits, pinned, summary, summary_updated_at, resume_note, mcp_servers_json, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,0,'',0,'',?13,?14,?14)",
            params![
                id,
                title,
                workspace,
                backend,
                proxy_mode,
                model,
                persona_id,
                reasoning_level,
                lightweight as i64,
                allow_all_tools as i64,
                allow_outside_reads as i64,
                review_file_edits as i64,
                mcp_json,
                ts
            ],
        )?;
        Ok(Conversation {
            id,
            title: title.to_string(),
            workspace: workspace.to_string(),
            backend: backend.to_string(),
            proxy_mode: proxy_mode.to_string(),
            model: model.to_string(),
            persona_id: persona_id.to_string(),
            reasoning_level: reasoning_level.to_string(),
            lightweight,
            allow_all_tools,
            allow_outside_reads,
            review_file_edits,
            pinned: false,
            summary: String::new(),
            summary_updated_at: 0.0,
            resume_note: String::new(),
            mcp_servers: mcp_servers.to_vec(),
            created_at: ts,
            updated_at: ts,
        })
    }

    pub fn list_conversations(&self, query: Option<&str>) -> Vec<Conversation> {
        let conn = self.conn();
        let q = query.map(|s| s.trim()).unwrap_or("");
        if q.is_empty() {
            let sql = format!(
                "SELECT {} FROM conversations
                 WHERE title NOT LIKE '[Subagent] %'
                   AND id NOT IN (SELECT child_conversation_id FROM subagent_runs WHERE child_conversation_id != '')
                 ORDER BY pinned DESC, updated_at DESC LIMIT 250",
                CONV_SELECT_COLS
            );
            let Ok(mut stmt) = conn.prepare(&sql) else {
                return Vec::new();
            };
            stmt.query_map([], row_to_conv)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        } else {
            let sql = "SELECT DISTINCT c.id, c.title, c.workspace, c.backend, c.proxy_mode, c.model, c.persona_id, c.reasoning_level,
                              c.lightweight, c.allow_all_tools, c.allow_outside_reads, c.review_file_edits, c.pinned,
                              c.summary, c.summary_updated_at, c.resume_note, c.created_at, c.updated_at, c.mcp_servers_json
                       FROM conversations c
                       LEFT JOIN messages m ON m.conversation_id = c.id AND m.hidden = 0
                       WHERE c.title NOT LIKE '[Subagent] %'
                         AND c.id NOT IN (SELECT child_conversation_id FROM subagent_runs WHERE child_conversation_id != '')
                         AND (c.title LIKE ?1 ESCAPE '\\' OR c.summary LIKE ?1 ESCAPE '\\' OR c.workspace LIKE ?1 ESCAPE '\\' OR m.content LIKE ?1 ESCAPE '\\')
                       ORDER BY c.pinned DESC, c.updated_at DESC LIMIT 250";
            let Ok(mut stmt) = conn.prepare(sql) else {
                return Vec::new();
            };
            let escaped = q
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let like = format!("%{}%", escaped);
            stmt.query_map(params![like], row_to_conv)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        }
    }

    pub fn get_conversation(&self, id: &str) -> Option<Conversation> {
        let conn = self.conn();
        let sql = format!("SELECT {} FROM conversations WHERE id = ?1", CONV_SELECT_COLS);
        conn.query_row(&sql, params![id], row_to_conv).ok()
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
        let conn = self.conn();
        let ts = now_ts();
        if let Some(t) = title {
            conn.execute(
                "UPDATE conversations SET title = ?1, updated_at = ?2 WHERE id = ?3",
                params![t, ts, id],
            )?;
        }
        if let Some(p) = pinned {
            conn.execute(
                "UPDATE conversations SET pinned = ?1, updated_at = ?2 WHERE id = ?3",
                params![p as i64, ts, id],
            )?;
        }
        if let Some(w) = workspace {
            conn.execute(
                "UPDATE conversations SET workspace = ?1, updated_at = ?2 WHERE id = ?3",
                params![w, ts, id],
            )?;
        }
        if let Some(m) = model {
            conn.execute(
                "UPDATE conversations SET model = ?1, updated_at = ?2 WHERE id = ?3",
                params![m, ts, id],
            )?;
        }
        if let Some(b) = backend {
            conn.execute(
                "UPDATE conversations SET backend = ?1, updated_at = ?2 WHERE id = ?3",
                params![b, ts, id],
            )?;
        }
        if let Some(pid) = persona_id {
            conn.execute(
                "UPDATE conversations SET persona_id = ?1, updated_at = ?2 WHERE id = ?3",
                params![pid, ts, id],
            )?;
        }
        if let Some(rl) = reasoning_level {
            conn.execute(
                "UPDATE conversations SET reasoning_level = ?1, updated_at = ?2 WHERE id = ?3",
                params![rl, ts, id],
            )?;
        }
        if let Some(v) = allow_all_tools {
            conn.execute(
                "UPDATE conversations SET allow_all_tools = ?1, updated_at = ?2 WHERE id = ?3",
                params![v as i64, ts, id],
            )?;
        }
        if let Some(v) = allow_outside_reads {
            conn.execute(
                "UPDATE conversations SET allow_outside_reads = ?1, updated_at = ?2 WHERE id = ?3",
                params![v as i64, ts, id],
            )?;
        }
        if let Some(v) = review_file_edits {
            conn.execute(
                "UPDATE conversations SET review_file_edits = ?1, updated_at = ?2 WHERE id = ?3",
                params![v as i64, ts, id],
            )?;
        }
        Ok(())
    }

    pub fn update_conversation_mcp_servers(&self, id: &str, mcp_servers: &[String]) -> Result<()> {
        let conn = self.conn();
        let js = serde_json::to_string(mcp_servers).unwrap_or_else(|_| "[]".to_string());
        conn.execute(
            "UPDATE conversations SET mcp_servers_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![js, now_ts(), id],
        )?;
        Ok(())
    }

    pub fn set_conversation_summary(&self, id: &str, summary: &str) -> Result<()> {
        let conn = self.conn();
        let ts = now_ts();
        conn.execute(
            "UPDATE conversations SET summary = ?1, summary_updated_at = ?2 WHERE id = ?3",
            params![summary, ts, id],
        )?;
        Ok(())
    }

    pub fn set_resume_note(&self, id: &str, note: &str) -> Result<()> {
        let trimmed = note.trim();
        let total = trimmed.chars().count();
        let clean: String = if total > 64000 {
            trimmed.chars().skip(total - 64000).collect()
        } else {
            trimmed.to_string()
        };
        let conn = self.conn();
        conn.execute(
            "UPDATE conversations SET resume_note = ?1 WHERE id = ?2",
            params![clean, id],
        )?;
        Ok(())
    }

    pub fn delete_conversation(&self, id: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut cids_to_del = vec![id.to_string()];
        let mut idx = 0;
        while idx < cids_to_del.len() && cids_to_del.len() < 512 {
            let cur = cids_to_del[idx].clone();
            idx += 1;
            if let Ok(mut stmt) = tx.prepare(
                "SELECT DISTINCT child_conversation_id FROM subagent_runs WHERE parent_conversation_id = ?1 AND child_conversation_id != ''",
            ) {
                if let Ok(rows) = stmt.query_map(params![cur], |r| r.get::<_, String>(0)) {
                    for child in rows.flatten() {
                        if !cids_to_del.contains(&child) {
                            cids_to_del.push(child);
                        }
                    }
                }
            }
        }
        for target in &cids_to_del {
            let _ = tx.execute(
                "DELETE FROM workflow_steps WHERE workflow_id IN (SELECT id FROM workflows WHERE conversation_id = ?1)",
                params![target],
            );
            let _ = tx.execute("DELETE FROM workflows WHERE conversation_id = ?1", params![target]);
            let _ = tx.execute("DELETE FROM plan_steps WHERE conversation_id = ?1", params![target]);
            let _ = tx.execute(
                "DELETE FROM subagent_runs WHERE parent_conversation_id = ?1 OR child_conversation_id = ?1",
                params![target],
            );
            let _ = tx.execute(
                "DELETE FROM settings WHERE key IN (?1, ?2, ?3)",
                params![
                    format!("compaction_anchor:{}", target),
                    format!("live_transcript:{}", target),
                    format!("deferred_tools:{}", target)
                ],
            );
        }
        for target in cids_to_del.iter().rev() {
            let _ = tx.execute("DELETE FROM conversations WHERE id = ?1", params![target]);
        }
        tx.commit()?;
        Ok(())
    }

    pub fn fork_conversation(&self, cid: &str) -> Result<Option<Conversation>> {
        let Some(orig) = self.get_conversation(cid) else {
            return Ok(None);
        };
        let msgs = self.get_messages(cid);
        let new_conv = self.create_conversation_full(
            &format!("{} (Fork)", orig.title),
            &orig.workspace,
            &orig.backend,
            &orig.proxy_mode,
            &orig.model,
            &orig.persona_id,
            &orig.reasoning_level,
            orig.lightweight,
            orig.allow_all_tools,
            orig.allow_outside_reads,
            orig.review_file_edits,
            &orig.mcp_servers,
        )?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for m in msgs {
            let mid = hex12();
            tx.execute(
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
                    m.hidden as i64,
                    "done",
                    m.created_at
                ],
            )?;
        }
        tx.commit()?;
        Ok(Some(new_conv))
    }

    pub fn build_conversation_context_snippet(&self, cid: &str, max_chars: usize) -> Option<Value> {
        let conv = self.get_conversation(cid)?;
        let mut header_parts = Vec::new();
        if !conv.summary.trim().is_empty() {
            header_parts.push(format!("Summary: {}", conv.summary.trim()));
        }
        if !conv.resume_note.trim().is_empty() {
            header_parts.push(format!(
                "Resume note: {}",
                conv.resume_note.trim().chars().take(1200).collect::<String>()
            ));
        }
        let header = header_parts.join("\n\n");
        let msg_budget = if header.is_empty() {
            max_chars
        } else {
            max_chars.saturating_sub(header.chars().count() + 2)
        };
        let msgs: Vec<(String, String)> = {
            let conn = self.conn();
            let Ok(mut stmt) = conn.prepare(
                "SELECT role, content FROM messages WHERE conversation_id = ?1 AND hidden = 0 AND role IN ('user', 'assistant') ORDER BY created_at DESC, rowid DESC",
            ) else {
                return None;
            };
            stmt.query_map(params![cid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
        };
        let msg_count = msgs.len();
        let mut blocks = Vec::new();
        let mut used = 0usize;
        for (role, content) in msgs.into_iter().take(24) {
            let tag = if role == "user" { "User" } else { "Assistant" };
            let txt: String = content.chars().take(1200).collect();
            if txt.trim().is_empty() {
                continue;
            }
            let block = format!("{}: {}", tag, txt);
            let sep = if blocks.is_empty() { 0 } else { 2 };
            let blen = block.chars().count() + sep;
            if used + blen > msg_budget && !blocks.is_empty() {
                break;
            }
            blocks.push(block);
            used += blen;
        }
        blocks.reverse();
        let mut lines = Vec::new();
        if !header.is_empty() {
            lines.push(header);
        }
        lines.extend(blocks);
        let joined: String = lines.join("\n\n").chars().take(max_chars).collect();
        Some(serde_json::json!({
            "id": conv.id,
            "title": conv.title,
            "workspace": conv.workspace,
            "message_count": msg_count,
            "snippet": joined,
        }))
    }
}
