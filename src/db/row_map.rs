use rusqlite::{types::ValueRef, Connection, Row};
use serde_json::{json, Value};

use super::{Conversation, Message};

pub(super) fn col_to_json(row: &Row<'_>, idx: usize) -> Value {
    match row.get_ref(idx) {
        Ok(ValueRef::Null) => Value::Null,
        Ok(ValueRef::Integer(i)) => json!(i),
        Ok(ValueRef::Real(f)) => json!(f),
        Ok(ValueRef::Text(b)) => json!(String::from_utf8_lossy(b).to_string()),
        Ok(ValueRef::Blob(b)) => json!(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b
        )),
        Err(_) => Value::Null,
    }
}

pub(super) fn row_to_map(row: &Row<'_>) -> rusqlite::Result<serde_json::Map<String, Value>> {
    let mut map = serde_json::Map::new();
    let count = row.as_ref().column_count();
    for i in 0..count {
        if let Ok(name) = row.as_ref().column_name(i) {
            map.insert(name.to_string(), col_to_json(row, i));
        }
    }
    Ok(map)
}

pub(super) fn row_to_object(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(Value::Object(row_to_map(row)?))
}

pub(super) fn normalize_bool_field(
    map: &mut serde_json::Map<String, Value>,
    key: &str,
    default: bool,
) {
    if let Some(v) = map.get(key) {
        let b = v
            .as_bool()
            .or_else(|| v.as_i64().map(|n| n != 0))
            .unwrap_or(default);
        map.insert(key.to_string(), json!(b));
    }
}

pub(super) fn row_to_subagent_run(row: &Row<'_>) -> rusqlite::Result<Value> {
    let mut map = row_to_map(row)?;
    normalize_bool_field(&mut map, "read_only", false);
    Ok(Value::Object(map))
}

pub(super) fn row_to_conv(row: &Row<'_>) -> rusqlite::Result<Conversation> {
    let mcp_raw: String = row.get(18).unwrap_or_else(|_| "[]".to_string());
    let mcp_servers: Vec<String> = serde_json::from_str(&mcp_raw).unwrap_or_default();
    Ok(Conversation {
        id: row.get(0)?,
        title: row.get(1)?,
        workspace: row.get(2)?,
        backend: row.get(3)?,
        proxy_mode: row.get(4)?,
        model: row.get(5)?,
        persona_id: row.get(6)?,
        reasoning_level: row.get(7)?,
        lightweight: row.get::<_, i64>(8)? != 0,
        allow_all_tools: row.get::<_, i64>(9)? != 0,
        allow_outside_reads: row.get::<_, i64>(10)? != 0,
        review_file_edits: row.get::<_, i64>(11)? != 0,
        pinned: row.get::<_, i64>(12)? != 0,
        summary: row.get(13)?,
        summary_updated_at: row.get(14)?,
        resume_note: row.get(15)?,
        mcp_servers,
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
    })
}

pub(super) fn row_to_msg(row: &Row<'_>) -> rusqlite::Result<Message> {
    let tools_s: String = row.get(5)?;
    let seg_s: String = row.get(6)?;
    let usage_s: String = row.get(7)?;
    let fc_s: String = row.get(8)?;
    Ok(Message {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        role: row.get(2)?,
        content: row.get(3)?,
        thoughts: row.get(4)?,
        tools: serde_json::from_str(&tools_s).unwrap_or_else(|_| serde_json::json!([])),
        segments: serde_json::from_str(&seg_s).unwrap_or_else(|_| serde_json::json!([])),
        usage: serde_json::from_str(&usage_s).unwrap_or_else(|_| serde_json::json!({})),
        file_changes: serde_json::from_str(&fc_s).unwrap_or_else(|_| serde_json::json!([])),
        status: row.get(9)?,
        created_at: row.get(10)?,
        hidden: row.get::<_, i64>(11).unwrap_or(0) != 0,
    })
}

pub(super) struct SqlUpdateBuilder {
    fields: Vec<String>,
    vals: Vec<rusqlite::types::Value>,
}

impl SqlUpdateBuilder {
    pub(super) fn new() -> Self {
        Self {
            fields: Vec::new(),
            vals: Vec::new(),
        }
    }

    #[allow(dead_code)]
    pub(super) fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    pub(super) fn push_str(&mut self, col: &str, s: impl Into<String>) {
        self.fields.push(format!("{col} = ?"));
        self.vals.push(rusqlite::types::Value::Text(s.into()));
    }

    pub(super) fn push_i64(&mut self, col: &str, n: i64) {
        self.fields.push(format!("{col} = ?"));
        self.vals.push(rusqlite::types::Value::Integer(n));
    }

    pub(super) fn push_real(&mut self, col: &str, f: f64) {
        self.fields.push(format!("{col} = ?"));
        self.vals.push(rusqlite::types::Value::Real(f));
    }

    pub(super) fn execute(
        mut self,
        conn: &Connection,
        table: &str,
        where_clause: &str,
        where_vals: impl IntoIterator<Item = rusqlite::types::Value>,
    ) -> rusqlite::Result<usize> {
        self.vals.extend(where_vals);
        let sql = format!(
            "UPDATE {table} SET {} WHERE {where_clause}",
            self.fields.join(", ")
        );
        conn.execute(&sql, rusqlite::params_from_iter(self.vals))
    }
}
