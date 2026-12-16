//! MCP stdio/HTTP JSON-RPC client with per-turn tool discovery and dispatch.
//!
//! Ported from agy-local-web `src/mcp/client.rs` with Windows adaptations:
//! - stdio child processes are NOT put in their own process group (no
//!   `setpgid` on Windows); cleanup relies on `kill_on_drop` + explicit kill.
//! - The discovery cache is process-global (static), keyed by server id with
//!   a config fingerprint so edits invalidate entries automatically.
//! - Server rows come from the win repo's SQL-backed `mcp_servers` table
//!   (`Database::list_mcp_servers`), not the web repo's settings-JSON registry.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::db::Database;
use crate::util::lock_unpoison;

/// Active MCP tool handle used during an agent turn.
#[derive(Debug, Clone)]
pub struct McpToolSpec {
    pub exposed_name: String,
    pub remote_name: String,
    pub server: Value,
    pub openai_schema: Value,
}

#[derive(Debug, Clone)]
struct RawToolMeta {
    remote_name: String,
    description: String,
    params: Value,
}

const MCP_DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(60);
const MCP_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(10);
const MAX_MCP_MSG_BYTES: usize = 2 * 1024 * 1024;
type PerServerCache = Mutex<HashMap<String, (Instant, bool, String, Vec<RawToolMeta>)>>;
static MCP_DISCOVERY_CACHE: OnceLock<PerServerCache> = OnceLock::new();
static MCP_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn mcp_http_client() -> &'static reqwest::Client {
    MCP_HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Env vars forwarded to stdio MCP children after `env_clear()`. Fail-closed:
/// anything not on this list (including credentials in the parent process) is
/// stripped. Server-specific `env` entries from the registry are added back
/// explicitly below. Windows keeps the POSIX list for cross-platform configs
/// plus the Windows-native equivalents.
const SAFE_STDIO_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "TEMP",
    "TMP",
    "TZ",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "PYTHONPATH",
    "VIRTUAL_ENV",
];

fn mcp_discovery_cache() -> &'static PerServerCache {
    MCP_DISCOVERY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Drop every cached discovery result (called after registry mutations so the
/// next turn re-probes changed servers immediately).
pub fn invalidate_mcp_discovery_cache() {
    if let Some(c) = MCP_DISCOVERY_CACHE.get() {
        lock_unpoison(c).clear();
    }
}

fn initialize_payload() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "agy-local-win", "version": env!("CARGO_PKG_VERSION")}
        }
    })
}

fn action_payload(request_payload: Option<(&str, Value)>) -> Value {
    let (method, params) = match request_payload {
        Some((tname, targs)) => ("tools/call", json!({"name": tname, "arguments": targs})),
        None => ("tools/list", json!({})),
    };
    json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params})
}

/// Best-effort cleanup of a stdio MCP child after the request completes.
/// On Windows there is no process-group kill; `kill_on_drop(true)` plus an
/// explicit `kill()` covers the common case (grandchildren spawned by the
/// child may outlive it — acceptable for locally configured servers).
async fn reap_child(mut child: tokio::process::Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn query_stdio_mcp(server: &Value, request_payload: Option<(&str, Value)>) -> Result<Value> {
    let cmd_str = server["command"].as_str().unwrap_or("");
    if cmd_str.is_empty() {
        anyhow::bail!("MCP server missing command");
    }
    let args: Vec<String> = server["args"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut cmd = Command::new(cmd_str);
    cmd.env_clear();
    for key in SAFE_STDIO_ENV_ALLOWLIST {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(env_obj) = server["env"].as_object() {
        for (k, v) in env_obj {
            if let Some(vs) = v.as_str() {
                cmd.env(k, vs);
            }
        }
    }
    let mut child = cmd.spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdin missing"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdout missing"))?;
    let mut lines = BufReader::new(stdout).lines();

    if let Err(e) = stdin
        .write_all(format!("{}\n", initialize_payload()).as_bytes())
        .await
    {
        reap_child(child).await;
        return Err(e.into());
    }
    let _ = stdin.flush().await;
    let init_res = tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(Some(ln)) = lines.next_line().await {
            if ln.len() > MAX_MCP_MSG_BYTES {
                anyhow::bail!(
                    "MCP initialize response exceeded {} bytes",
                    MAX_MCP_MSG_BYTES
                );
            }
            if let Ok(v) = serde_json::from_str::<Value>(&ln) {
                if v["id"].as_i64() == Some(1) {
                    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                        anyhow::bail!("MCP initialize error: {}", err);
                    }
                    return Ok(());
                }
            }
        }
        anyhow::bail!("MCP stdio closed during initialize")
    })
    .await;
    match init_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            reap_child(child).await;
            return Err(e);
        }
        Err(_) => {
            reap_child(child).await;
            anyhow::bail!("MCP stdio initialize timeout");
        }
    }

    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
    let write_res: anyhow::Result<()> = async {
        stdin
            .write_all(format!("{}\n", notif).as_bytes())
            .await?;
        stdin
            .write_all(
                format!("{}\n", action_payload(request_payload))
                    .as_bytes(),
            )
            .await?;
        stdin.flush().await?;
        Ok(())
    }
    .await;
    if let Err(e) = write_res {
        reap_child(child).await;
        return Err(e);
    }

    let result = tokio::time::timeout(Duration::from_secs(30), async {
        while let Ok(Some(ln)) = lines.next_line().await {
            if ln.len() > MAX_MCP_MSG_BYTES {
                anyhow::bail!("MCP stdio response exceeded {} bytes", MAX_MCP_MSG_BYTES);
            }
            if let Ok(v) = serde_json::from_str::<Value>(&ln) {
                if v["id"].as_i64() == Some(2) {
                    return Ok(v);
                }
            }
        }
        anyhow::bail!("MCP stdio closed without response")
    })
    .await;
    reap_child(child).await;
    match result {
        Ok(inner) => inner,
        Err(_) => anyhow::bail!("MCP stdio timeout"),
    }
}

async fn query_http_mcp(server: &Value, request_payload: Option<(&str, Value)>) -> Result<Value> {
    let url = server["url"].as_str().unwrap_or("").trim();
    if url.is_empty() {
        anyhow::bail!("MCP HTTP server missing URL");
    }
    let parsed_url = reqwest::Url::parse(url)?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        anyhow::bail!("MCP HTTP server requires http:// or https:// URL");
    }
    let http = mcp_http_client();

    let init_resp = http
        .post(url)
        .timeout(Duration::from_secs(10))
        .header("Accept", "application/json, text/event-stream")
        .json(&initialize_payload())
        .send()
        .await?;
    if !init_resp.status().is_success() {
        anyhow::bail!("MCP HTTP initialize failed (HTTP {})", init_resp.status());
    }
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
    let mut notif_req = http
        .post(url)
        .timeout(Duration::from_secs(5))
        .header("Accept", "application/json, text/event-stream")
        .json(&notif);
    if let Some(ref sid) = session_id {
        notif_req = notif_req.header("Mcp-Session-Id", sid);
    }
    let _ = notif_req.send().await;

    let mut post = http
        .post(url)
        .timeout(Duration::from_secs(30))
        .header("Accept", "application/json, text/event-stream")
        .json(&action_payload(request_payload));
    if let Some(ref sid) = session_id {
        post = post.header("Mcp-Session-Id", sid);
    }
    let mut resp = post.send().await?;
    if !resp.status().is_success() {
        if let Some(ref sid) = session_id {
            let _ = http
                .delete(url)
                .timeout(Duration::from_secs(3))
                .header("Mcp-Session-Id", sid)
                .send()
                .await;
        }
        anyhow::bail!("MCP HTTP error (HTTP {})", resp.status());
    }
    if resp.content_length().unwrap_or(0) > MAX_MCP_MSG_BYTES as u64 {
        anyhow::bail!("MCP HTTP response too large");
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len().saturating_add(chunk.len()) > MAX_MCP_MSG_BYTES {
            anyhow::bail!("MCP HTTP response exceeded {} bytes", MAX_MCP_MSG_BYTES);
        }
        body.extend_from_slice(&chunk);
    }
    if let Some(ref sid) = session_id {
        let _ = http
            .delete(url)
            .timeout(Duration::from_secs(3))
            .header("Mcp-Session-Id", sid)
            .send()
            .await;
    }

    let text = String::from_utf8_lossy(&body);
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        return Ok(v);
    }
    // Streamable-HTTP fallback: parse `data:` SSE frames for the id=2 response.
    let mut event_data = Vec::new();
    let mut parsed_fallback = None;
    for raw_ln in text.lines() {
        let ln = raw_ln.trim_end_matches('\r');
        if ln.is_empty() {
            if !event_data.is_empty() {
                let payload = event_data.join("\n");
                event_data.clear();
                if let Ok(v) = serde_json::from_str::<Value>(payload.trim()) {
                    if v["id"].as_i64() == Some(2) {
                        return Ok(v);
                    }
                    if (v.get("result").is_some() || v.get("error").is_some())
                        && parsed_fallback.is_none()
                    {
                        parsed_fallback = Some(v);
                    }
                }
            }
        } else if let Some(d) = ln.strip_prefix("data:") {
            event_data.push(d.trim_start());
        }
    }
    if !event_data.is_empty() {
        let payload = event_data.join("\n");
        if let Ok(v) = serde_json::from_str::<Value>(payload.trim()) {
            if v["id"].as_i64() == Some(2) {
                return Ok(v);
            }
            if (v.get("result").is_some() || v.get("error").is_some()) && parsed_fallback.is_none()
            {
                parsed_fallback = Some(v);
            }
        }
    }
    if let Some(v) = parsed_fallback {
        return Ok(v);
    }
    anyhow::bail!("Unparseable MCP HTTP response")
}

fn mcp_server_fingerprint(srv: &Value) -> String {
    json!({
        "id": srv["id"],
        "enabled": srv["enabled"],
        "transport": srv["transport"],
        "url": srv["url"],
        "command": srv["command"],
        "args": srv["args"],
        "env": srv["env"],
    })
    .to_string()
}

async fn probe_single_server(srv: &Value) -> Option<Vec<RawToolMeta>> {
    let transport = srv["transport"].as_str().unwrap_or("stdio");
    let resp = if transport == "http" {
        query_http_mcp(srv, None).await.ok()?
    } else {
        query_stdio_mcp(srv, None).await.ok()?
    };
    let tools = resp["result"]["tools"].as_array()?;
    let mut out = Vec::with_capacity(tools.len());
    for t in tools {
        let Some(remote_name) = t["name"].as_str() else {
            continue;
        };
        let description = t["description"].as_str().unwrap_or("").to_string();
        let params = if t["inputSchema"].is_object() {
            t["inputSchema"].clone()
        } else {
            json!({"type": "object", "properties": {}})
        };
        out.push(RawToolMeta {
            remote_name: remote_name.to_string(),
            description,
            params,
        });
    }
    Some(out)
}

/// Discover the OpenAI tool specs of every enabled MCP server (plus any
/// conversation-pinned ids in `extra_ids`), with a per-server TTL cache
/// (60s positive / 10s negative, fingerprint-invalidated on server edits).
/// Exposed names are de-collided against the builtin tool names and across
/// servers (`{server_id}_{name}`, then `{base}_{n}`).
pub async fn discover_enabled_mcp_tools(db: &Database, extra_ids: &[String]) -> Vec<McpToolSpec> {
    let extra_set: HashSet<&str> = extra_ids.iter().map(|s| s.as_str()).collect();
    let servers: Vec<Value> = db
        .list_mcp_servers()
        .into_iter()
        .filter(|s| {
            s["enabled"].as_bool().unwrap_or(false)
                || s["id"]
                    .as_str()
                    .map(|id| extra_set.contains(id))
                    .unwrap_or(false)
        })
        .collect();
    if servers.is_empty() {
        return Vec::new();
    }

    let mut per_server_raw: Vec<Option<Vec<RawToolMeta>>> = vec![None; servers.len()];
    let mut to_probe: Vec<(usize, String, String, Value)> = Vec::new();
    {
        let cache = lock_unpoison(mcp_discovery_cache());
        for (idx, srv) in servers.iter().enumerate() {
            let sid = srv["id"].as_str().unwrap_or("mcp").to_string();
            let fp = mcp_server_fingerprint(srv);
            if let Some((ts, ok, cached_fp, metas)) = cache.get(&sid) {
                let ttl = if *ok {
                    MCP_DISCOVERY_CACHE_TTL
                } else {
                    MCP_NEGATIVE_CACHE_TTL
                };
                if cached_fp == &fp && ts.elapsed() < ttl {
                    per_server_raw[idx] = Some(metas.clone());
                    continue;
                }
            }
            to_probe.push((idx, sid, fp, srv.clone()));
        }
    }

    if !to_probe.is_empty() {
        let probe_futs = to_probe
            .iter()
            .map(|(_, _, _, srv)| probe_single_server(srv));
        let results = futures_util::future::join_all(probe_futs).await;
        let mut cache = lock_unpoison(mcp_discovery_cache());
        let now = Instant::now();
        for ((idx, sid, fp, _), res_opt) in to_probe.into_iter().zip(results) {
            if let Some(metas) = res_opt {
                cache.insert(sid, (now, true, fp, metas.clone()));
                per_server_raw[idx] = Some(metas);
            } else {
                cache.insert(sid, (now, false, fp, Vec::new()));
            }
        }
    }

    let mut specs = Vec::new();
    // Names the win runtime owns; an MCP tool may never shadow them.
    let mut seen_names: HashSet<String> = [
        "read_file",
        "view_file",
        "list_directory",
        "list_dir",
        "find_file",
        "find_by_name",
        "search_directory",
        "grep_search",
        "edit_file",
        "replace_file_content",
        "create_file",
        "write_to_file",
        "delete_file",
        "remove_file",
        "run_command",
        "command_status",
        "send_command_input",
        "update_steps",
        "get_steps",
        "share_file",
        "ask_user",
        "invoke_subagent",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for (srv, metas_opt) in servers.into_iter().zip(per_server_raw) {
        let Some(metas) = metas_opt else {
            continue;
        };
        let sid = srv["id"].as_str().unwrap_or("mcp").to_string();
        for meta in metas {
            let mut exposed = if seen_names.contains(&meta.remote_name) {
                format!("{}_{}", sid, meta.remote_name)
            } else {
                meta.remote_name.clone()
            };
            if seen_names.contains(&exposed) {
                let base = exposed.clone();
                let mut n = 2usize;
                while seen_names.contains(&format!("{base}_{n}")) {
                    n += 1;
                }
                exposed = format!("{base}_{n}");
            }
            seen_names.insert(exposed.clone());
            specs.push(McpToolSpec {
                exposed_name: exposed.clone(),
                remote_name: meta.remote_name,
                server: srv.clone(),
                openai_schema: json!({
                    "type": "function",
                    "function": {
                        "name": exposed,
                        "description": meta.description,
                        "parameters": meta.params,
                    }
                }),
            });
        }
    }
    specs
}

/// Execute one MCP tool call and render the result as the tool output string
/// fed back to the model. Errors are returned as `Error: MCP: ...` text (never
/// panicked), truncated to 48k chars like every other tool result.
pub async fn call_mcp_tool(spec: &McpToolSpec, args: Value) -> String {
    let transport = spec.server["transport"].as_str().unwrap_or("stdio");
    let resp_res = if transport == "http" {
        query_http_mcp(&spec.server, Some((&spec.remote_name, args))).await
    } else {
        query_stdio_mcp(&spec.server, Some((&spec.remote_name, args))).await
    };
    let raw_out = match resp_res {
        Ok(v) => {
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                format!("Error: MCP: {}", err)
            } else {
                let is_err = v["result"]["isError"].as_bool() == Some(true);
                let body = if let Some(arr) = v["result"]["content"].as_array() {
                    let parts: Vec<String> = arr
                        .iter()
                        .filter_map(|item| {
                            item["text"]
                                .as_str()
                                .map(String::from)
                                .or_else(|| Some(item.to_string()))
                        })
                        .collect();
                    if !parts.is_empty() {
                        parts.join("\n")
                    } else {
                        serde_json::to_string_pretty(&v["result"]).unwrap_or_else(|_| v.to_string())
                    }
                } else {
                    serde_json::to_string_pretty(&v["result"]).unwrap_or_else(|_| v.to_string())
                };
                if is_err && !body.starts_with("Error") {
                    format!("Error: MCP: {}", body)
                } else {
                    body
                }
            }
        }
        Err(e) => format!("Error: MCP: {}", e),
    };
    crate::tools::truncate_chars(&raw_out, 48_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_changes_with_server_config() {
        let a = json!({"id": "s1", "enabled": true, "transport": "stdio", "url": "", "command": "npx", "args": ["x"], "env": {}});
        let b = json!({"id": "s1", "enabled": true, "transport": "stdio", "url": "", "command": "npx", "args": ["y"], "env": {}});
        assert_ne!(mcp_server_fingerprint(&a), mcp_server_fingerprint(&b));
        assert_eq!(
            mcp_server_fingerprint(&a),
            mcp_server_fingerprint(&a.clone())
        );
    }

    #[tokio::test]
    async fn discover_empty_db_returns_no_specs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = Database::open(&tmp.path().join("mcp.db")).unwrap();
        let specs = discover_enabled_mcp_tools(&db, &[]).await;
        assert!(specs.is_empty());
    }

    #[tokio::test]
    async fn call_mcp_tool_missing_command_is_error_string() {
        let spec = McpToolSpec {
            exposed_name: "t".into(),
            remote_name: "t".into(),
            server: json!({"id": "s", "transport": "stdio", "command": ""}),
            openai_schema: json!({}),
        };
        let out = call_mcp_tool(&spec, json!({})).await;
        assert!(out.starts_with("Error: MCP:"), "{out}");
    }
}