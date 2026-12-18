//! LLM connection/profile settings, application configuration, redaction, and MCP server registry routes.

use std::net::IpAddr;
use std::path::PathBuf;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::config::AppConfig;
use crate::engine::ReasoningCapabilities;

use super::common::{api_err, ApiErr, AuthSession};
use super::engine::{
    probe_server_models_and_meta, provider_label_for_type, provider_presets_json,
};
use super::AppState;

const MASKED_SECRET: &str = "••••";

const MUTABLE_SETTINGS_KEYS: &[&str] = &[
    "idle_unload_minutes",
    "gemini_api_key",
    "auto_resume_enabled",
    "subagents_enabled",
    "native_subagents_enabled",
    "subagents_orchestrator_only",
    "subagents_max_parallel",
    "mandatory_notes_enabled",
    "default_workspace",
    "mcp_scan_dirs",
    "compaction_token_threshold",
    "theme",
    "push_enabled",
    "extra_file_roots",
];

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/config", get(api_config))
        .route("/api/settings", get(api_settings_get).patch(api_settings_patch))
        .route(
            "/api/settings/auto-resume",
            get(api_auto_resume_get).patch(api_auto_resume_patch),
        )
        .route(
            "/api/settings/connection",
            get(api_connection_get).put(api_connection_put),
        )
        .route("/api/settings/connection/test", post(api_connection_test))
        .route(
            "/api/settings/profiles",
            get(api_profiles_list).post(api_profiles_save),
        )
        .route("/api/settings/profiles/{pid}", delete(api_profiles_delete))
        .route(
            "/api/settings/profiles/{pid}/activate",
            post(api_profiles_activate),
        )
        .route("/api/mcp/servers", get(api_mcp_list).post(api_mcp_upsert))
        .route(
            "/api/mcp/servers/{sid}",
            patch(api_mcp_patch).delete(api_mcp_delete),
        )
        .route("/api/mcp/import-json", post(api_mcp_import))
        .route("/api/mcp/scan-dirs", put(api_mcp_scan_dirs_put))
        .route("/api/mcp/scan", post(api_mcp_scan))
}

fn is_sensitive_key_name(k: &str) -> bool {
    let low = k.to_ascii_lowercase();
    ["auth", "key", "token", "secret", "cookie", "pass"]
        .iter()
        .any(|p| low.contains(p))
}

fn redact_extra_headers(hdrs: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = hdrs.as_object() {
        for (k, v) in obj {
            out.insert(
                k.clone(),
                json!(if is_sensitive_key_name(k) {
                    "***".to_string()
                } else {
                    v.as_str().unwrap_or("").to_string()
                }),
            );
        }
    }
    Value::Object(out)
}

pub(crate) fn redact_mcp_server(mut srv: Value) -> Value {
    if let Some(env_obj) = srv.get_mut("env").and_then(|v| v.as_object_mut()) {
        for (k, v) in env_obj.iter_mut() {
            if is_sensitive_key_name(k) && !v.as_str().unwrap_or("").is_empty() {
                *v = json!(MASKED_SECRET);
            }
        }
    }
    srv
}

fn restore_masked_mcp_env(srv: &mut Value, prev: Option<&Value>) {
    let Some(prev_env) = prev.and_then(|p| p.get("env")).and_then(|v| v.as_object()) else {
        return;
    };
    if let Some(env_obj) = srv.get_mut("env").and_then(|v| v.as_object_mut()) {
        for (k, v) in env_obj.iter_mut() {
            if matches!(v.as_str(), Some(MASKED_SECRET | "***")) {
                if let Some(orig) = prev_env.get(k) {
                    *v = orig.clone();
                } else {
                    *v = json!("");
                }
            }
        }
    }
}

fn is_disallowed_ip(ip: IpAddr, block_private: bool) -> bool {
    let c = ip.to_canonical();
    match c {
        IpAddr::V4(v4) => {
            if v4.is_link_local() || v4.is_unspecified() {
                return true;
            }
            if block_private && (v4.is_loopback() || v4.is_private() || v4.is_multicast()) {
                return true;
            }
            false
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_ula = (segs[0] & 0xfe00) == 0xfc00;
            if is_link_local || v6.is_unspecified() {
                return true;
            }
            if block_private && (v6.is_loopback() || is_ula || v6.is_multicast()) {
                return true;
            }
            false
        }
    }
}

pub(crate) fn validate_outbound_url(
    raw: &str,
    require_https: bool,
    block_private: bool,
) -> Result<(), ApiErr> {
    let parsed = reqwest::Url::parse(raw.trim())
        .map_err(|_| api_err(StatusCode::BAD_REQUEST, "Invalid URL"))?;
    let scheme = parsed.scheme();
    if require_https {
        if scheme != "https" {
            return Err(api_err(StatusCode::BAD_REQUEST, "HTTPS URL is required"));
        }
    } else if scheme != "http" && scheme != "https" {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "URL must use http or https scheme",
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(api_err(StatusCode::BAD_REQUEST, "URL missing host"));
    };
    let host_low = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if block_private
        && (host_low == "localhost"
            || host_low.ends_with(".localhost")
            || host_low.ends_with(".local"))
    {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Refusing local/private endpoint URL",
        ));
    }
    if let Ok(ip) = host_low.parse::<IpAddr>() {
        if is_disallowed_ip(ip, block_private) {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "Endpoint IP address is not allowed",
            ));
        }
    }
    Ok(())
}

fn url_origin(raw: &str) -> Option<(String, String, u16)> {
    let u = reqwest::Url::parse(raw.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let port = u.port_or_known_default()?;
    Some((u.scheme().to_ascii_lowercase(), host, port))
}

fn restore_masked_headers(new_val: &mut Value, prev_headers: &Value, same_origin: bool) {
    let Some(obj) = new_val.as_object_mut() else {
        return;
    };
    let prev_obj = prev_headers.as_object();
    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        let is_masked = matches!(
            obj.get(&k).and_then(|v| v.as_str()),
            Some("***" | MASKED_SECRET)
        );
        if is_masked {
            if same_origin {
                if let Some(orig) = prev_obj.and_then(|p| p.get(&k)) {
                    obj.insert(k, orig.clone());
                    continue;
                }
            }
            obj.remove(&k);
        }
    }
}

pub(crate) fn redact_connection_secrets(mut conn: Value) -> Value {
    let ptype = conn["type"].as_str().unwrap_or("llama_cpp").to_string();
    let top_has = conn["has_api_key"].as_bool().unwrap_or(false)
        || !conn["api_key"].as_str().unwrap_or("").trim().is_empty();
    if let Some(obj) = conn.as_object_mut() {
        obj.remove("api_key");
        obj.insert("has_api_key".to_string(), json!(top_has));
        obj.entry("label".to_string())
            .or_insert_with(|| json!(provider_label_for_type(&ptype)));
        if let Some(eh) = obj.get("extra_headers").filter(|v| v.is_object()) {
            let red = redact_extra_headers(eh);
            obj.insert("extra_headers".to_string(), red);
        }
        if let Some(nested) = obj.get("connection").cloned() {
            let nested_red = redact_connection_secrets(nested);
            let nested_has = nested_red["has_api_key"].as_bool().unwrap_or(false);
            obj.insert("connection".to_string(), nested_red);
            if nested_has {
                obj.insert("has_api_key".to_string(), json!(true));
            }
        }
    }
    conn
}

pub(crate) fn redact_profile(prof: Value) -> Value {
    redact_connection_secrets(prof)
}

pub(crate) fn validate_mutable_settings_keys(
    obj: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    for k in obj.keys() {
        if !MUTABLE_SETTINGS_KEYS.contains(&k.as_str()) {
            return Err(format!("Setting '{k}' cannot be modified via /api/settings"));
        }
    }
    Ok(())
}

fn default_connection_view(cfg: &AppConfig) -> Value {
    json!({
        "type": "llama_cpp",
        "label": provider_label_for_type("llama_cpp"),
        "base_url": cfg.llama_base_url(),
        "model": "auto",
        "has_api_key": false,
    })
}

async fn api_config(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let cfg = st.cfg.lock().await.clone();
    let def_ws = cfg.default_workspace.to_string_lossy().to_string();
    let gemini_set = !st
        .db
        .get_setting("gemini_api_key")
        .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
        .unwrap_or(false);
    let mcp_servers: Vec<Value> = st
        .db
        .list_mcp_servers()
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    let idle_unload = st
        .db
        .get_setting("idle_unload_minutes")
        .and_then(|v| v.as_u64())
        .unwrap_or(cfg.engine.idle_unload_minutes as u64);
    Json(json!({
        "app": "agy-local-win",
        "version": env!("CARGO_PKG_VERSION"),
        "default_workspace": def_ws,
        "workspaces": [def_ws],
        "personas": st.db.list_personas(),
        "templates": st.db.list_templates(),
        "mcp_servers": mcp_servers,
        "idle_unload_minutes": idle_unload,
        "mandatory_notes_enabled": st.agent.mandatory_notes_enabled(),
        "gemini_configured": !gemini_set,
        "host_exec": true,
        "native_desktop": cfg!(windows) && cfg.desktop_window,
    }))
}

async fn api_settings_get(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let cfg = st.cfg.lock().await.clone();
    let gem_set = st
        .db
        .get_setting("gemini_api_key")
        .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
        .unwrap_or(false);
    Json(json!({
        "idle_unload_minutes": st
            .db
            .get_setting("idle_unload_minutes")
            .unwrap_or(json!(cfg.engine.idle_unload_minutes)),
        "auto_resume_enabled": st
            .db
            .get_setting("auto_resume_enabled")
            .unwrap_or(json!(cfg.auto_resume)),
        "gemini_api_key_set": gem_set,
        "subagents_enabled": st.agent.subagents_enabled(),
        "native_subagents_enabled": st.agent.native_subagents_enabled(),
        "subagents_orchestrator_only": st.agent.orchestrator_only_enabled(),
        "subagents_max_parallel": st.agent.subagents_max_parallel(),
        "mandatory_notes_enabled": st.agent.mandatory_notes_enabled(),
    }))
}

async fn api_settings_patch(
    auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    if let Some(obj) = body.as_object() {
        validate_mutable_settings_keys(obj).map_err(|e| api_err(StatusCode::BAD_REQUEST, e))?;
        for (k, v) in obj {
            if let Err(e) = st.db.set_setting(k, v) {
                tracing::warn!("settings patch: failed to persist setting '{k}': {e}");
            }
        }
        if let Some(mins) = obj.get("idle_unload_minutes").and_then(|v| v.as_u64()) {
            let mut cfg = st.cfg.lock().await;
            cfg.engine.idle_unload_minutes = mins as u32;
            if let Err(e) = cfg.save() {
                tracing::warn!("settings patch: failed to persist idle_unload_minutes to config.json: {e}");
            }
        }
        if let Some(ar) = obj.get("auto_resume_enabled").and_then(|v| v.as_bool()) {
            let mut cfg = st.cfg.lock().await;
            cfg.auto_resume = ar;
            if let Err(e) = cfg.save() {
                tracing::warn!("settings patch: failed to persist auto_resume to config.json: {e}");
            }
        }
    }
    Ok(api_settings_get(auth, State(st)).await)
}

async fn api_auto_resume_get(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let cfg_ar = st.cfg.lock().await.auto_resume;
    let enabled = st
        .db
        .get_setting("auto_resume_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(cfg_ar);
    Json(json!({ "enabled": enabled }))
}

async fn api_auto_resume_patch(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let enabled = body["enabled"].as_bool().unwrap_or(true);
    if let Err(e) = st.db.set_setting("auto_resume_enabled", &json!(enabled)) {
        tracing::warn!("auto_resume patch: failed to persist auto_resume_enabled: {e}");
    }
    {
        let mut cfg = st.cfg.lock().await;
        cfg.auto_resume = enabled;
        if let Err(e) = cfg.save() {
            tracing::warn!("auto_resume patch: failed to persist auto_resume to config.json: {e}");
        }
    }
    Json(json!({ "ok": true, "enabled": enabled }))
}

async fn api_connection_get(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let cfg = st.cfg.lock().await.clone();
    let conn = st
        .db
        .get_setting("llm_connection")
        .map(redact_connection_secrets)
        .unwrap_or_else(|| default_connection_view(&cfg));
    let gemini_set = st
        .db
        .get_setting("gemini_api_key")
        .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
        .unwrap_or(false);
    Json(json!({
        "connection": conn.clone(),
        "saved": conn,
        "presets": provider_presets_json(&cfg),
        "gemini_api_key_set": gemini_set,
    }))
}

async fn api_connection_put(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let cfg = st.cfg.lock().await.clone();
    let mut obj = body.as_object().cloned().unwrap_or_default();
    let new_base = obj
        .get("base_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !new_base.is_empty() {
        validate_outbound_url(&new_base, false, false)?;
    }

    let existing = st.db.get_setting("llm_connection");
    let prev_base = existing
        .as_ref()
        .and_then(|c| c["base_url"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let same_origin = if new_base.is_empty() || prev_base.is_empty() {
        true
    } else {
        url_origin(&new_base) == url_origin(&prev_base)
    };

    let clear_key = obj
        .remove("clear_api_key")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let key_sent = obj.get("api_key").and_then(|v| v.as_str()).map(str::trim);
    let omitted_or_masked = !obj.contains_key("api_key")
        || matches!(key_sent, Some("" | MASKED_SECRET))
        || obj.get("api_key").map(|v| v.is_null()).unwrap_or(false);

    let resolved_key = if clear_key {
        String::new()
    } else if omitted_or_masked {
        if same_origin {
            existing
                .as_ref()
                .and_then(|c| c["api_key"].as_str())
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        }
    } else {
        key_sent.unwrap_or("").to_string()
    };

    if let Some(eh) = obj.get_mut("extra_headers") {
        let prev_eh = existing
            .as_ref()
            .and_then(|p| p.get("extra_headers"))
            .cloned()
            .unwrap_or(Value::Null);
        restore_masked_headers(eh, &prev_eh, same_origin);
    }

    let ptype = obj
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("llama_cpp")
        .to_string();
    obj.insert("api_key".to_string(), json!(resolved_key));
    obj.insert("has_api_key".to_string(), json!(!resolved_key.is_empty()));
    obj.insert("label".to_string(), json!(provider_label_for_type(&ptype)));

    let val = Value::Object(obj);
    if let Err(e) = st.db.set_setting("llm_connection", &val) {
        tracing::warn!("connection save: failed to persist llm_connection: {e}");
    }
    if ptype == "gemini" && !resolved_key.is_empty() {
        if let Err(e) = st.db.set_setting("gemini_api_key", &json!(resolved_key)) {
            tracing::warn!("connection save: failed to persist gemini_api_key: {e}");
        }
    }

    let probe_url = if new_base.is_empty() {
        cfg.llama_base_url()
    } else {
        new_base
    };
    let probe = probe_server_models_and_meta(&probe_url, &resolved_key, &ptype, 2500).await;
    Ok(Json(json!({
        "ok": true,
        "connection": redact_connection_secrets(val),
        "models": probe.models,
    })))
}

async fn api_connection_test(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let cfg = st.cfg.lock().await.clone();
    let saved = st.db.get_setting("llm_connection");
    let ptype = body["type"]
        .as_str()
        .or_else(|| saved.as_ref().and_then(|s| s["type"].as_str()))
        .unwrap_or("llama_cpp");
    let mut base_url = body["base_url"]
        .as_str()
        .or_else(|| saved.as_ref().and_then(|s| s["base_url"].as_str()))
        .unwrap_or("")
        .trim()
        .to_string();
    if base_url.is_empty() {
        if ptype == "strata" {
            let sh = body["strata_host"]
                .as_str()
                .unwrap_or("127.0.0.1")
                .trim();
            let sp = body["strata_port"].as_u64().unwrap_or(1234);
            base_url = format!("http://{sh}:{sp}");
        } else {
            base_url = cfg.llama_base_url();
        }
    }
    validate_outbound_url(&base_url, false, false)?;

    let incoming_key = body["api_key"].as_str().unwrap_or("").trim();
    let saved_base = saved
        .as_ref()
        .and_then(|s| s["base_url"].as_str())
        .unwrap_or("");
    let same_origin =
        saved_base.is_empty() || url_origin(&base_url) == url_origin(saved_base);
    let api_key = if !incoming_key.is_empty() && incoming_key != MASKED_SECRET {
        incoming_key.to_string()
    } else if same_origin {
        saved
            .as_ref()
            .and_then(|s| s["api_key"].as_str())
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    };

    let probe = probe_server_models_and_meta(&base_url, &api_key, ptype, 5000).await;
    let caps = if probe.reachable {
        st.engine
            .probe_reasoning_capabilities(
                Some(&base_url),
                if api_key.is_empty() {
                    None
                } else {
                    Some(api_key.as_str())
                },
            )
            .await
    } else {
        ReasoningCapabilities::default()
    };

    Ok(Json(json!({
        "ok": probe.reachable && !probe.auth_error,
        "auth_error": probe.auth_error,
        "http_status": probe.http_status,
        "models": probe.models,
        "model_alias": probe.model_alias,
        "context_native": probe.context_native,
        "context_window": probe.context_native,
        "default_ctx": cfg.engine.ctx_size,
        "reasoning_levels": caps.reasoning_levels,
        "default_reasoning_level": caps.default_reasoning_level,
        "latency_ms": probe.latency_ms,
        "error": probe.error,
    })))
}

async fn api_profiles_list(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let profiles: Vec<Value> = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .map(redact_profile)
        .collect();
    Json(json!({ "profiles": profiles }))
}

async fn api_profiles_save(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(mut body): Json<Value>,
) -> Json<Value> {
    let mut profiles: Vec<Value> = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let pid = body["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(crate::db::hex10);
    let name = body["name"].as_str().unwrap_or("Profile").to_string();
    let existing_prof = profiles
        .iter()
        .find(|p| p["id"].as_str() == Some(&pid))
        .cloned();
    let stored_conn = st.db.get_setting("llm_connection");

    let restore_key = |field_key: Option<&str>, nested: bool| -> Option<Value> {
        if matches!(field_key, Some(MASKED_SECRET)) {
            if let Some(ref ep) = existing_prof {
                let k = if nested {
                    &ep["connection"]["api_key"]
                } else {
                    &ep["api_key"]
                };
                if k.as_str().map(|s| !s.is_empty()).unwrap_or(false) {
                    return Some(k.clone());
                }
            }
            if let Some(ref sc) = stored_conn {
                if sc["api_key"].as_str().map(|s| !s.is_empty()).unwrap_or(false) {
                    return Some(sc["api_key"].clone());
                }
            }
        }
        None
    };

    let top_restored = restore_key(body.get("api_key").and_then(|v| v.as_str()), false);
    let nested_restored = restore_key(
        body.get("connection")
            .and_then(|c| c.get("api_key"))
            .and_then(|v| v.as_str()),
        true,
    );

    if let Some(o) = body.as_object_mut() {
        o.insert("id".to_string(), json!(pid));
        o.insert("name".to_string(), json!(name));
        if let Some(k) = top_restored {
            o.insert("api_key".to_string(), k);
        } else if o.get("api_key").and_then(|v| v.as_str()) == Some(MASKED_SECRET) {
            o.remove("api_key");
        }
        if let Some(conn_obj) = o.get_mut("connection").and_then(|v| v.as_object_mut()) {
            if let Some(k) = nested_restored {
                conn_obj.insert("api_key".to_string(), k);
            } else if conn_obj.get("api_key").and_then(|v| v.as_str()) == Some(MASKED_SECRET) {
                conn_obj.remove("api_key");
            }
            if let Some(eh) = conn_obj.get_mut("extra_headers") {
                let prev_eh = existing_prof
                    .as_ref()
                    .and_then(|ep| ep.get("connection").and_then(|c| c.get("extra_headers")))
                    .or_else(|| stored_conn.as_ref().and_then(|sc| sc.get("extra_headers")))
                    .cloned()
                    .unwrap_or(Value::Null);
                restore_masked_headers(eh, &prev_eh, true);
            }
        }
    }

    if let Some(pos) = profiles.iter().position(|p| p["id"].as_str() == Some(&pid)) {
        profiles[pos] = body.clone();
    } else {
        profiles.push(body.clone());
    }
    if let Err(e) = st.db.set_setting("llm_profiles", &json!(profiles)) {
        tracing::warn!("profile upsert: failed to persist llm_profiles: {e}");
    }
    let safe_profile = redact_profile(body);
    let safe_profiles: Vec<Value> = profiles.into_iter().map(redact_profile).collect();
    Json(json!({
        "ok": true,
        "profile": safe_profile,
        "profiles": safe_profiles,
    }))
}

async fn api_profiles_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let mut profiles: Vec<Value> = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let before = profiles.len();
    profiles.retain(|p| p["id"].as_str() != Some(&pid));
    if profiles.len() == before {
        return Err(api_err(StatusCode::NOT_FOUND, "Profile not found"));
    }
    if let Err(e) = st.db.set_setting("llm_profiles", &json!(profiles)) {
        tracing::warn!("profile delete: failed to persist llm_profiles: {e}");
    }
    let safe_profiles: Vec<Value> = profiles.into_iter().map(redact_profile).collect();
    Ok(Json(json!({ "ok": true, "profiles": safe_profiles })))
}

async fn api_profiles_activate(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let profiles: Vec<Value> = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let Some(prof) = profiles.into_iter().find(|p| p["id"].as_str() == Some(&pid)) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Profile not found"));
    };
    let conn = prof.get("connection").cloned().unwrap_or(prof);
    if let Err(e) = st.db.set_setting("llm_connection", &conn) {
        tracing::warn!("profile activate: failed to persist llm_connection: {e}");
    }
    Ok(Json(json!({
        "ok": true,
        "connection": redact_connection_secrets(conn),
    })))
}

async fn api_mcp_list(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let servers: Vec<Value> = st
        .db
        .list_mcp_servers()
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    let scan_dirs = st
        .db
        .get_setting("mcp_scan_dirs")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    Json(json!({ "servers": servers, "scan_dirs": scan_dirs }))
}

async fn api_mcp_upsert(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(mut body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    if let Some(sid) = body["id"].as_str().map(str::to_string) {
        let prev = st
            .db
            .list_mcp_servers()
            .into_iter()
            .find(|s| s["id"].as_str() == Some(&sid));
        restore_masked_mcp_env(&mut body, prev.as_ref());
    }
    let srv = st
        .db
        .upsert_mcp_server(&body)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    let servers: Vec<Value> = st
        .db
        .list_mcp_servers()
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    Ok(Json(json!({
        "ok": true,
        "server": redact_mcp_server(srv),
        "servers": servers,
    })))
}

async fn api_mcp_patch(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let existing = st
        .db
        .list_mcp_servers()
        .into_iter()
        .find(|s| s["id"].as_str() == Some(&sid));
    let Some(mut prev) = existing else {
        return Err(api_err(StatusCode::NOT_FOUND, "MCP server not found"));
    };

    if let Some(obj) = body.as_object() {
        if obj.len() == 1 && obj.contains_key("enabled") {
            let enabled = obj["enabled"].as_bool().unwrap_or(true);
            if let Err(e) = st.db.toggle_mcp_server(&sid, enabled) {
                tracing::warn!("mcp patch: failed to toggle MCP server {sid}: {e}");
            }
        } else {
            let prev_snap = prev.clone();
            if let Some(dst) = prev.as_object_mut() {
                for (k, v) in obj {
                    if k != "id" {
                        dst.insert(k.clone(), v.clone());
                    }
                }
            }
            restore_masked_mcp_env(&mut prev, Some(&prev_snap));
            if let Err(e) = st.db.upsert_mcp_server(&prev) {
                tracing::warn!("mcp patch: failed to upsert MCP server {sid}: {e}");
            }
        }
    }

    let servers: Vec<Value> = st
        .db
        .list_mcp_servers()
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    let updated = servers
        .iter()
        .find(|s| s["id"].as_str() == Some(&sid))
        .cloned()
        .unwrap_or_else(|| redact_mcp_server(prev));
    Ok(Json(json!({
        "ok": true,
        "server": updated,
        "servers": servers,
    })))
}

async fn api_mcp_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st
        .db
        .delete_mcp_server(&sid)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err(api_err(StatusCode::NOT_FOUND, "MCP server not found"));
    }
    let servers: Vec<Value> = st
        .db
        .list_mcp_servers()
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    Ok(Json(json!({ "ok": true, "servers": servers })))
}

async fn api_mcp_import(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let auto_enable = body["auto_enable"].as_bool().unwrap_or(true);
    let parsed: Value = if let Some(txt) = body["json_text"].as_str() {
        serde_json::from_str::<Value>(txt)
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, format!("Invalid JSON: {e}")))?
    } else {
        body
    };

    let mut imported = Vec::new();
    if let Some(obj) = parsed
        .get("mcpServers")
        .or_else(|| parsed.get("servers"))
        .and_then(|v| v.as_object())
    {
        for (k, v) in obj {
            let mut item = v.clone();
            if let Some(io) = item.as_object_mut() {
                io.insert("id".to_string(), json!(k));
                io.entry("name".to_string()).or_insert_with(|| json!(k));
                io.insert("enabled".to_string(), json!(auto_enable));
                if !io.contains_key("transport") {
                    let tr = if io.get("url").and_then(|u| u.as_str()).is_some() {
                        "http"
                    } else {
                        "stdio"
                    };
                    io.insert("transport".to_string(), json!(tr));
                }
            }
            if let Ok(saved) = st.db.upsert_mcp_server(&item) {
                imported.push(redact_mcp_server(saved));
            }
        }
    } else if let Some(arr) = parsed
        .get("servers")
        .and_then(|v| v.as_array())
        .or_else(|| parsed.as_array())
    {
        for v in arr {
            let mut item = v.clone();
            if let Some(io) = item.as_object_mut() {
                io.insert("enabled".to_string(), json!(auto_enable));
            }
            if let Ok(saved) = st.db.upsert_mcp_server(&item) {
                imported.push(redact_mcp_server(saved));
            }
        }
    }

    let servers: Vec<Value> = st
        .db
        .list_mcp_servers()
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    Ok(Json(json!({
        "ok": true,
        "imported": imported,
        "imported_count": imported.len(),
        "servers": servers,
    })))
}

async fn api_mcp_scan_dirs_put(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let dirs: Vec<String> = body["dirs"]
        .as_array()
        .or_else(|| body["scan_dirs"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if let Err(e) = st.db.set_setting("mcp_scan_dirs", &json!(dirs)) {
        tracing::warn!("mcp scan dirs: failed to persist mcp_scan_dirs: {e}");
    }
    Json(json!({ "ok": true, "scan_dirs": dirs }))
}

async fn api_mcp_scan(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let def_ws = st.cfg.lock().await.default_workspace.clone();
    let mut candidates: Vec<PathBuf> = vec![def_ws.join(".mcp.json")];
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let hp = PathBuf::from(&home);
        candidates.push(hp.join(".cursor").join("mcp.json"));
        candidates.push(hp.join(".config").join("Claude").join("claude_desktop_config.json"));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        candidates.push(
            PathBuf::from(appdata)
                .join("Claude")
                .join("claude_desktop_config.json"),
        );
    }
    if let Some(dirs) = st
        .db
        .get_setting("mcp_scan_dirs")
        .and_then(|v| v.as_array().cloned())
    {
        for d in dirs {
            if let Some(s) = d.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let p = PathBuf::from(s);
                if p.is_file() {
                    candidates.push(p);
                } else if p.is_dir() {
                    candidates.push(p.join("mcp.json"));
                    candidates.push(p.join(".mcp.json"));
                }
            }
        }
    }

    let mut discovered = Vec::new();
    for p in candidates {
        if !p.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(obj) = val.get("mcpServers").and_then(|v| v.as_object()) {
            for (k, v) in obj {
                let mut item = v.clone();
                if let Some(io) = item.as_object_mut() {
                    io.insert("id".to_string(), json!(k));
                    io.entry("name".to_string()).or_insert_with(|| json!(k));
                }
                if let Ok(saved) = st.db.upsert_mcp_server(&item) {
                    discovered.push(redact_mcp_server(saved));
                }
            }
        }
    }

    let servers: Vec<Value> = st
        .db
        .list_mcp_servers()
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    Json(json!({
        "ok": true,
        "discovered": discovered,
        "servers": servers,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{redact_connection_secrets, redact_profile, validate_mutable_settings_keys};

    #[test]
    fn mutable_settings_allowlist_blocks_internal_keys() {
        let ok_map = json!({
            "theme": "obsidian",
            "native_subagents_enabled": true,
            "subagents_orchestrator_only": true,
            "auto_resume_enabled": false
        });
        assert!(validate_mutable_settings_keys(ok_map.as_object().unwrap()).is_ok());

        let bad_map = json!({ "auth_password_hash": "pwned" });
        assert!(validate_mutable_settings_keys(bad_map.as_object().unwrap()).is_err());
    }

    #[test]
    fn redacts_top_level_and_nested_profile_keys() {
        let prof = json!({
            "id": "p1",
            "name": "OpenRouter",
            "api_key": "sk-secret",
            "connection": {
                "api_key": "sk-nested",
                "extra_headers": { "Authorization": "Bearer abc", "X-Title": "Agy" }
            }
        });
        let safe = redact_profile(prof);
        assert!(safe.get("api_key").is_none());
        assert_eq!(safe["has_api_key"], json!(true));
        assert!(safe["connection"].get("api_key").is_none());
        assert_eq!(safe["connection"]["extra_headers"]["Authorization"], json!("***"));
        assert_eq!(safe["connection"]["extra_headers"]["X-Title"], json!("Agy"));

        let top_conn = json!({
            "type": "openai",
            "api_key": "sk-top",
            "extra_headers": { "X-API-Key": "secret", "X-Env": "dev" }
        });
        let red_conn = redact_connection_secrets(top_conn);
        assert!(red_conn.get("api_key").is_none());
        assert_eq!(red_conn["has_api_key"], json!(true));
        assert_eq!(red_conn["extra_headers"]["X-API-Key"], json!("***"));
        assert_eq!(red_conn["extra_headers"]["X-Env"], json!("dev"));
    }
}
