use anyhow::Result;
use rusqlite::params;

use super::{hex10, hex12, now_ts, Database};

impl Database {
    // ---- Templates ----
    pub fn list_templates(&self) -> Vec<serde_json::Value> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT id, name, description, prompt FROM templates ORDER BY created_at DESC")
            .unwrap();
        stmt.query_map([], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "description": r.get::<_, String>(2)?,
                "prompt": r.get::<_, String>(3)?,
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn create_template(
        &self,
        name: &str,
        description: &str,
        prompt: &str,
    ) -> Result<serde_json::Value> {
        let id = hex10();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO templates (id, name, description, prompt, created_at) VALUES (?1,?2,?3,?4,?5)",
            params![id, name, description, prompt, now_ts()],
        )?;
        Ok(serde_json::json!({"id": id, "name": name, "description": description, "prompt": prompt}))
    }

    pub fn delete_template(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let n = conn.execute("DELETE FROM templates WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---- Personas ----
    pub fn list_personas(&self) -> Vec<serde_json::Value> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT id, name, description, system_prompt, is_default FROM personas ORDER BY is_default DESC, created_at ASC")
            .unwrap();
        stmt.query_map([], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "description": r.get::<_, String>(2)?,
                "system_prompt": r.get::<_, String>(3)?,
                "is_default": r.get::<_, i64>(4)? != 0,
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn get_persona(&self, id: &str) -> Option<serde_json::Value> {
        let conn = self.conn();
        conn.query_row(
            "SELECT id, name, description, system_prompt, is_default FROM personas WHERE id = ?1",
            params![id],
            |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "name": r.get::<_, String>(1)?,
                    "description": r.get::<_, String>(2)?,
                    "system_prompt": r.get::<_, String>(3)?,
                    "is_default": r.get::<_, i64>(4)? != 0,
                }))
            },
        )
        .ok()
    }

    pub fn create_persona(
        &self,
        name: &str,
        description: &str,
        system_prompt: &str,
    ) -> Result<serde_json::Value> {
        let id = hex10();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO personas (id, name, description, system_prompt, is_default, created_at) VALUES (?1,?2,?3,?4,0,?5)",
            params![id, name, description, system_prompt, now_ts()],
        )?;
        Ok(serde_json::json!({"id": id, "name": name, "description": description, "system_prompt": system_prompt, "is_default": false}))
    }

    pub fn delete_persona(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let n = conn.execute("DELETE FROM personas WHERE id = ?1 AND is_default = 0", params![id])?;
        Ok(n > 0)
    }

    // ---- Artifacts ----
    pub fn list_artifacts(&self, conversation_id: Option<&str>) -> Vec<serde_json::Value> {
        let conn = self.conn();
        if let Some(cid) = conversation_id.filter(|s| !s.is_empty()) {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, title, kind, content, language, file_path, created_at FROM artifacts WHERE conversation_id = ?1 ORDER BY created_at DESC LIMIT 100")
                .unwrap();
            stmt.query_map(params![cid], |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "conversation_id": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "kind": r.get::<_, String>(3)?,
                    "content": r.get::<_, String>(4)?,
                    "language": r.get::<_, String>(5)?,
                    "file_path": r.get::<_, String>(6)?,
                    "created_at": r.get::<_, f64>(7)?,
                }))
            })
            .unwrap()
            .flatten()
            .collect()
        } else {
            let mut stmt = conn
                .prepare("SELECT id, conversation_id, title, kind, content, language, file_path, created_at FROM artifacts ORDER BY created_at DESC LIMIT 100")
                .unwrap();
            stmt.query_map([], |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "conversation_id": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "kind": r.get::<_, String>(3)?,
                    "content": r.get::<_, String>(4)?,
                    "language": r.get::<_, String>(5)?,
                    "file_path": r.get::<_, String>(6)?,
                    "created_at": r.get::<_, f64>(7)?,
                }))
            })
            .unwrap()
            .flatten()
            .collect()
        }
    }

    pub fn create_artifact(
        &self,
        conversation_id: &str,
        title: &str,
        kind: &str,
        content: &str,
        language: &str,
        file_path: &str,
    ) -> Result<serde_json::Value> {
        let id = hex12();
        let ts = now_ts();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO artifacts (id, conversation_id, title, kind, content, language, file_path, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![id, conversation_id, title, kind, content, language, file_path, ts],
        )?;
        Ok(serde_json::json!({
            "id": id,
            "conversation_id": conversation_id,
            "title": title,
            "kind": kind,
            "content": content,
            "language": language,
            "file_path": file_path,
            "created_at": ts,
        }))
    }

    pub fn delete_artifact(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let n = conn.execute("DELETE FROM artifacts WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---- MCP Servers ----
    pub fn list_mcp_servers(&self) -> Vec<serde_json::Value> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT id, name, transport, command, args_json, url, env_json, enabled, source, COALESCE(description,''), COALESCE(source_path,'') FROM mcp_servers ORDER BY created_at DESC")
            .unwrap();
        stmt.query_map([], |r| {
            let args_s: String = r.get(4)?;
            let env_s: String = r.get(6)?;
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "transport": r.get::<_, String>(2)?,
                "command": r.get::<_, String>(3)?,
                "args": serde_json::from_str::<serde_json::Value>(&args_s).unwrap_or_else(|_| serde_json::json!([])),
                "url": r.get::<_, String>(5)?,
                "env": serde_json::from_str::<serde_json::Value>(&env_s).unwrap_or_else(|_| serde_json::json!({})),
                "enabled": r.get::<_, i64>(7)? != 0,
                "source": r.get::<_, String>(8)?,
                "description": r.get::<_, String>(9)?,
                "source_path": r.get::<_, String>(10)?,
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn upsert_mcp_server(&self, item: &serde_json::Value) -> Result<serde_json::Value> {
        let id = item["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(hex10);
        let name = item["name"].as_str().unwrap_or(&id);
        let transport = item["transport"].as_str().unwrap_or("stdio");
        let command = item["command"].as_str().unwrap_or("");
        let args = item
            .get("args")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([]));
        let url = item["url"].as_str().unwrap_or("");
        let env = item
            .get("env")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let enabled = item["enabled"].as_bool().unwrap_or(true);
        let source = item["source"].as_str().unwrap_or("manual");
        let description = item["description"].as_str().unwrap_or("");
        let source_path = item["source_path"].as_str().unwrap_or("");

        let conn = self.conn();
        conn.execute(
            "INSERT INTO mcp_servers (id, name, transport, command, args_json, url, env_json, enabled, source, description, source_path, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, transport=excluded.transport, command=excluded.command, args_json=excluded.args_json, url=excluded.url, env_json=excluded.env_json, enabled=excluded.enabled, description=excluded.description, source_path=excluded.source_path",
            params![
                id,
                name,
                transport,
                command,
                serde_json::to_string(&args)?,
                url,
                serde_json::to_string(&env)?,
                enabled as i64,
                source,
                description,
                source_path,
                now_ts()
            ],
        )?;
        crate::mcp::invalidate_mcp_discovery_cache();
        Ok(serde_json::json!({
            "id": id,
            "name": name,
            "transport": transport,
            "command": command,
            "args": args,
            "url": url,
            "env": env,
            "enabled": enabled,
            "source": source,
            "description": description,
            "source_path": source_path
        }))
    }

    pub fn toggle_mcp_server(&self, id: &str, enabled: bool) -> Result<bool> {
        let conn = self.conn();
        let n = conn.execute(
            "UPDATE mcp_servers SET enabled = ?1 WHERE id = ?2",
            params![enabled as i64, id],
        )?;
        crate::mcp::invalidate_mcp_discovery_cache();
        Ok(n > 0)
    }

    pub fn delete_mcp_server(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let n = conn.execute("DELETE FROM mcp_servers WHERE id = ?1", params![id])?;
        crate::mcp::invalidate_mcp_discovery_cache();
        Ok(n > 0)
    }
}
