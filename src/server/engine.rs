//! Win-native desktop engine, hardware detection, optimizer, Strata, GGUF model manager, and server probe helpers.

use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::{AppConfig, EngineConfig};
use crate::engine::clean_model_display_name;
use crate::hardware::HardwareProfile;
use crate::models;
use crate::optimizer;

use super::common::{api_err, ApiErr, AuthSession};
use super::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/status", get(api_status))
        .route("/api/hardware", get(api_hardware))
        .route("/api/optimize", get(api_optimize).post(api_optimize_apply))
        .route("/api/engine/status", get(api_engine_status))
        .route(
            "/api/engine/config",
            get(api_engine_config).put(api_engine_config_update),
        )
        .route("/api/engine/install", post(api_engine_install))
        .route("/api/engine/start", post(api_engine_start))
        .route("/api/engine/stop", post(api_engine_stop))
        .route("/api/engine/restart", post(api_engine_restart))
        .route("/api/engine/devices", get(api_engine_devices))
        .route("/api/llama-slots/status", get(api_llama_slots_status))
        .route("/api/llama-slots/bake", post(api_llama_slots_bake))
        .route("/api/llama-slots/ensure", post(api_llama_slots_ensure))
        .route("/api/strata/wake", post(api_strata_wake))
        .route("/api/strata/load", post(api_engine_start))
        .route("/api/strata/unload", post(api_engine_stop))
        .route("/api/models", get(api_models_list))
        .route("/api/models/presets", get(api_models_presets))
        .route("/api/models/search", get(api_models_search))
        .route("/api/models/repo-files", get(api_models_repo_files))
        .route("/api/models/download", post(api_models_download))
        .route("/api/models/downloads", get(api_models_downloads))
        .route("/api/models/select", post(api_models_select))
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct ServerProbeResult {
    pub reachable: bool,
    pub auth_error: bool,
    pub http_status: u16,
    pub models: Vec<String>,
    pub model_alias: String,
    pub context_native: Option<u64>,
    pub latency_ms: u64,
    pub error: Option<String>,
}

pub(super) fn provider_label_for_type(ptype: &str) -> &'static str {
    match ptype.trim().to_ascii_lowercase().as_str() {
        "llama_cpp" => "llama.cpp (llama-server)",
        "ollama" => "Ollama",
        "lm_studio" => "LM Studio",
        "openai_compat" => "OpenAI-Compatible",
        "strata" => "Strata Engine",
        "openai" => "OpenAI",
        "anthropic" => "Anthropic",
        "gemini" => "Google Gemini",
        "openrouter" => "OpenRouter",
        "deepseek" => "DeepSeek",
        "custom" => "Custom",
        _ => "LLM Provider",
    }
}

pub(super) fn provider_presets_json(cfg: &AppConfig) -> Value {
    json!([
        {
            "type": "llama_cpp",
            "label": "Local Built-in Engine (llama.cpp)",
            "base_url": cfg.llama_base_url(),
            "needs_key": false
        },
        {
            "type": "lm_studio",
            "label": "LM Studio",
            "base_url": "http://127.0.0.1:1234",
            "needs_key": false
        },
        {
            "type": "ollama",
            "label": "Ollama",
            "base_url": "http://127.0.0.1:11434",
            "needs_key": false
        },
        {
            "type": "openai",
            "label": "OpenAI",
            "base_url": "https://api.openai.com/v1",
            "needs_key": true
        },
        {
            "type": "openrouter",
            "label": "OpenRouter",
            "base_url": "https://openrouter.ai/api/v1",
            "needs_key": true
        },
        {
            "type": "deepseek",
            "label": "DeepSeek",
            "base_url": "https://api.deepseek.com",
            "needs_key": true
        },
        {
            "type": "openai_compat",
            "label": "OpenAI-Compatible",
            "base_url": "http://127.0.0.1:8080/v1",
            "needs_key": false
        },
        {
            "type": "gemini",
            "label": "Google Gemini",
            "base_url": "https://generativelanguage.googleapis.com/v1beta/openai",
            "needs_key": true
        }
    ])
}

/// Format a model ID or filesystem path for display without leaking Windows/POSIX paths or `.gguf`.
pub(super) fn format_display_model_if_path(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let looks_like_file_path = t.contains('\\')
        || t.starts_with('/')
        || (t.len() >= 3 && t.as_bytes()[1] == b':')
        || t.to_ascii_lowercase().ends_with(".gguf");
    if looks_like_file_path {
        clean_model_display_name(t)
    } else {
        t.to_string()
    }
}

pub async fn probe_server_models_and_meta(
    base_url: &str,
    api_key: &str,
    ptype: &str,
    timeout_ms: u64,
) -> ServerProbeResult {
    let t0 = std::time::Instant::now();
    let mut res = ServerProbeResult::default();
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        res.error = Some("Base URL is empty".to_string());
        return res;
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms.clamp(300, 15_000)))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            res.error = Some(e.to_string());
            return res;
        }
    };

    let ptype_low = ptype.trim().to_ascii_lowercase();
    let endpoint = if ptype_low == "gemini" {
        match reqwest::Url::parse_with_params(
            "https://generativelanguage.googleapis.com/v1beta/models",
            &[("key", api_key)],
        ) {
            Ok(u) => u.to_string(),
            Err(e) => {
                res.error = Some(e.to_string());
                return res;
            }
        }
    } else if ptype_low == "ollama" {
        format!("{trimmed}/api/tags")
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/models")
    } else {
        format!("{trimmed}/v1/models")
    };

    let mut req = client.get(&endpoint);
    if !api_key.trim().is_empty() && ptype_low != "gemini" {
        req = req.bearer_auth(api_key.trim());
    }

    let mut resp_opt = req.send().await.ok();
    if resp_opt
        .as_ref()
        .map(|r| !r.status().is_success() && r.status().as_u16() != 401 && r.status().as_u16() != 403)
        .unwrap_or(true)
        && ptype_low != "gemini"
        && ptype_low != "ollama"
        && !trimmed.ends_with("/v1")
    {
        let fallback_url = format!("{trimmed}/models");
        let mut req2 = client.get(&fallback_url);
        if !api_key.trim().is_empty() {
            req2 = req2.bearer_auth(api_key.trim());
        }
        if let Ok(r2) = req2.send().await {
            resp_opt = Some(r2);
        }
    }

    let Some(resp) = resp_opt else {
        res.latency_ms = t0.elapsed().as_millis() as u64;
        res.error = Some("Endpoint unreachable".to_string());
        return res;
    };

    res.http_status = resp.status().as_u16();
    res.latency_ms = t0.elapsed().as_millis() as u64;
    if res.http_status == 401 || res.http_status == 403 {
        res.reachable = true;
        res.auth_error = true;
        res.error = Some(format!("Authentication failed (HTTP {})", res.http_status));
        return res;
    }
    if !resp.status().is_success() {
        res.error = Some(format!("HTTP {}", res.http_status));
        return res;
    }
    res.reachable = true;

    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if let Some(arr) = body
        .get("data")
        .or_else(|| body.get("models"))
        .and_then(|v| v.as_array())
    {
        for item in arr {
            let raw_id = item["id"]
                .as_str()
                .or_else(|| item["name"].as_str())
                .or_else(|| item["model"].as_str())
                .unwrap_or("");
            let cleaned = format_display_model_if_path(raw_id);
            if !cleaned.is_empty() && !res.models.contains(&cleaned) {
                res.models.push(cleaned);
            }
            if res.context_native.is_none() {
                res.context_native = item["meta"]["n_ctx_train"]
                    .as_u64()
                    .or_else(|| item["context_length"].as_u64())
                    .or_else(|| item["max_context_length"].as_u64())
                    .or_else(|| item["inputTokenLimit"].as_u64());
            }
        }
    }
    if res.model_alias.is_empty() {
        if let Some(first) = res.models.first() {
            res.model_alias = first.clone();
        }
    }

    if res.context_native.is_none() && (ptype_low == "llama_cpp" || ptype_low == "strata" || ptype_low.is_empty()) {
        let base_root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
        let props_url = format!("{base_root}/props");
        let mut preq = client.get(&props_url);
        if !api_key.trim().is_empty() {
            preq = preq.bearer_auth(api_key.trim());
        }
        if let Ok(pr) = preq.send().await {
            if pr.status().is_success() {
                if let Ok(pv) = pr.json::<Value>().await {
                    res.context_native = pv["default_generation_settings"]["n_ctx"]
                        .as_u64()
                        .or_else(|| pv["n_ctx"].as_u64());
                }
            }
        }
    }

    res
}

fn normalize_url_base(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

pub(super) async fn build_status_payload(st: &AppState) -> Value {
    let eng = st.engine.status().await;
    let cfg = st.cfg.lock().await.clone();
    let conn = st.db.get_setting("llm_connection");
    let conn_type = conn
        .as_ref()
        .and_then(|c| c["type"].as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("llama_cpp")
        .to_string();
    let conn_url = conn
        .as_ref()
        .and_then(|c| c["base_url"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let conn_key = conn
        .as_ref()
        .and_then(|c| c["api_key"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let conn_model = conn
        .as_ref()
        .and_then(|c| c["model"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let local_base = cfg.llama_base_url();
    let target_url = if conn_url.is_empty() {
        local_base.as_str()
    } else {
        conn_url.as_str()
    };
    let is_remote = conn_type != "llama_cpp"
        || (!conn_url.is_empty()
            && normalize_url_base(&conn_url) != normalize_url_base(&local_base));

    let probe = probe_server_models_and_meta(
        target_url,
        if is_remote { &conn_key } else { "" },
        &conn_type,
        1500,
    )
    .await;

    let mut models = probe.models;
    if !is_remote
        && models.is_empty()
        && (eng.healthy || probe.reachable)
        && !eng.model_name.is_empty()
    {
        models.push(eng.model_name.clone());
    }

    let resolved_model = if is_remote {
        let clean_conn_model = format_display_model_if_path(&conn_model);
        if !clean_conn_model.is_empty()
            && clean_conn_model != "auto"
            && (models.is_empty() || models.contains(&clean_conn_model))
        {
            clean_conn_model
        } else {
            models.first().cloned().unwrap_or_default()
        }
    } else if eng.healthy || probe.reachable {
        if !eng.model_name.is_empty() {
            eng.model_name.clone()
        } else {
            models.first().cloned().unwrap_or_default()
        }
    } else if !eng.model_name.is_empty() {
        eng.model_name.clone()
    } else {
        format_display_model_if_path(&conn_model)
    };

    let healthy = if is_remote {
        probe.reachable && !probe.auth_error
    } else {
        eng.healthy || probe.reachable
    };
    let label = if is_remote {
        provider_label_for_type(&conn_type).to_string()
    } else if !eng.model_name.is_empty() {
        eng.model_name.clone()
    } else {
        "Local Built-in Engine".to_string()
    };

    let caps = if healthy {
        st.engine
            .probe_reasoning_capabilities(
                Some(target_url),
                if is_remote && !conn_key.is_empty() {
                    Some(conn_key.as_str())
                } else {
                    None
                },
            )
            .await
    } else {
        crate::engine::ReasoningCapabilities::default()
    };

    let idle_unload = st
        .db
        .get_setting("idle_unload_minutes")
        .and_then(|v| v.as_u64())
        .unwrap_or(cfg.engine.idle_unload_minutes as u64);

    // Full adapter list (iGPU/dGPU aware) so the UI can pick the --device target.
    let gpus = match tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(HardwareProfile::detect),
    )
    .await
    {
        Ok(Ok(hw)) => hw.gpus,
        _ => Vec::new(),
    };

    json!({
        "ok": healthy,
        // Frontend contract aliases: the UI keys its status dot/text on these.
        "desktop_reachable": healthy,
        "host": target_url.trim_start_matches("http://").trim_start_matches("https://"),
        "provider_type": conn_type,
        "provider_label": label,
        "label": label,
        "gpus": gpus,
        "model": resolved_model,
        "models": models,
        "loaded": if is_remote { healthy } else { eng.healthy },
        "running": if is_remote { healthy } else { eng.running },
        "healthy": healthy,
        "installed": eng.installed,
        "backend": eng.backend,
        "base_url": target_url,
        "ctx_size": probe.context_native.unwrap_or(eng.ctx_size as u64),
        "context_window": probe.context_native.unwrap_or(eng.ctx_size as u64),
        "reasoning_levels": caps.reasoning_levels,
        "default_reasoning_level": caps.default_reasoning_level,
        "idle_unload_minutes": idle_unload,
        "llama_slots": {
            "slot_caching": cfg.engine.slot_caching,
            "golden_prefill": cfg.engine.golden_prefill,
            "golden_blocking": cfg.engine.golden_blocking,
            "cache_ram_mib": cfg.engine.cache_ram_mib,
        },
        "engine": eng,
        "version": env!("CARGO_PKG_VERSION"),
    })
}

async fn api_status(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    Json(build_status_payload(&st).await)
}

async fn api_hardware(_auth: AuthSession) -> Result<Json<Value>, ApiErr> {
    let hw = tokio::task::spawn_blocking(HardwareProfile::detect)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!(hw)))
}

async fn api_optimize(_auth: AuthSession, State(st): State<AppState>) -> Result<Json<Value>, ApiErr> {
    let cfg = st.cfg.lock().await.clone();
    let report = tokio::task::spawn_blocking(move || {
        let hw = HardwareProfile::detect();
        let m_gib = if cfg.engine.model_path.is_empty() {
            19.2
        } else {
            std::fs::metadata(&cfg.engine.model_path)
                .map(|m| (m.len() as f64) / (1024.0 * 1024.0 * 1024.0))
                .unwrap_or(19.2)
        };
        optimizer::recommend_engine_config(&hw, m_gib, &cfg.engine)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!(report)))
}

async fn api_optimize_apply(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let cfg_snap = st.cfg.lock().await.clone();
    let report = tokio::task::spawn_blocking(move || {
        let hw = HardwareProfile::detect();
        let m_gib = if cfg_snap.engine.model_path.is_empty() {
            19.2
        } else {
            std::fs::metadata(&cfg_snap.engine.model_path)
                .map(|m| (m.len() as f64) / (1024.0 * 1024.0 * 1024.0))
                .unwrap_or(19.2)
        };
        optimizer::recommend_engine_config(&hw, m_gib, &cfg_snap.engine)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    {
        let mut cfg = st.cfg.lock().await;
        if let Err(e) = cfg.reload_from_disk() {
            tracing::warn!("engine apply-recommendation: config reload from disk failed: {e}");
        }
        let mut rec = report.recommended.clone();
        if rec.model_path.trim().is_empty() && !cfg.engine.model_path.trim().is_empty() {
            rec.model_path = cfg.engine.model_path.clone();
        }
        if rec.binary_path.trim().is_empty() && !cfg.engine.binary_path.trim().is_empty() {
            rec.binary_path = cfg.engine.binary_path.clone();
        }
        if rec.rocm_deps_dir.trim().is_empty() {
            rec.rocm_deps_dir = cfg.rocm_deps_dir().to_string_lossy().to_string();
        }
        cfg.engine = rec;
        if let Err(e) = cfg.save() {
            tracing::error!("engine apply-recommendation: failed to persist config: {e}");
        }
    }

    if st.engine.status().await.running {
        if let Err(e) = st.engine.restart().await {
            tracing::warn!("engine apply-recommendation: restart after config change failed: {e}");
        }
    }
    Ok(Json(json!({ "ok": true, "report": report, "recommended": report.recommended })))
}

async fn api_engine_status(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let status = st.engine.status().await;
    let cfg = st.cfg.lock().await.clone();
    let db_idle = st
        .db
        .get_setting("idle_unload_minutes")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);
    let mut val = json!(status);
    if let Some(o) = val.as_object_mut() {
        o.insert(
            "config_path".to_string(),
            json!(cfg.config_path().display().to_string()),
        );
        o.insert(
            "idle_unload_minutes".to_string(),
            json!(db_idle.unwrap_or(cfg.engine.idle_unload_minutes)),
        );
        o.insert("lazy_load".to_string(), json!(cfg.engine.lazy_load));
    }
    Json(val)
}

async fn api_engine_config(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let mut cfg = st.cfg.lock().await;
    if let Err(e) = cfg.reload_from_disk() {
        tracing::warn!("engine config read: reload from disk failed: {e}");
    }
    Json(json!({
        "engine": cfg.engine,
        "config_path": cfg.config_path(),
    }))
}

async fn api_engine_config_update(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let was_running = st.engine.status().await.running;
    let updated_engine = {
        let mut cfg = st.cfg.lock().await;
        if let Err(e) = cfg.reload_from_disk() {
            tracing::warn!("engine config update: reload from disk failed: {e}");
        }
        let eng_val = body.get("engine").unwrap_or(&body);
        if let Ok(mut parsed) = serde_json::from_value::<EngineConfig>(eng_val.clone()) {
            if parsed.rocm_deps_dir.trim().is_empty() {
                parsed.rocm_deps_dir = cfg.rocm_deps_dir().to_string_lossy().to_string();
            }
            cfg.engine = parsed;
        }
        cfg.save()
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if let Err(e) = st.db.set_setting("idle_unload_minutes", &json!(cfg.engine.idle_unload_minutes)) {
            tracing::warn!("engine config update: failed to persist idle_unload_minutes: {e}");
        }
        cfg.engine.clone()
    };
    let mut restarted = false;
    if was_running {
        restarted = st.engine.restart().await.is_ok();
    }
    Ok(Json(json!({
        "ok": true,
        "engine": updated_engine,
        "restarted": restarted,
    })))
}

#[derive(Deserialize)]
struct InstallReq {
    #[serde(default = "def_auto")]
    backend: String,
}
fn def_auto() -> String {
    "auto".to_string()
}

async fn api_engine_install(
    _auth: AuthSession,
    State(st): State<AppState>,
    body: Option<Json<InstallReq>>,
) -> Result<Json<Value>, ApiErr> {
    let backend = body.map(|b| b.backend.clone()).unwrap_or_else(def_auto);
    let bin = st
        .engine
        .install_latest(&backend)
        .await
        .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "binary_path": bin })))
}

async fn api_engine_start(_auth: AuthSession, State(st): State<AppState>) -> Result<Json<Value>, ApiErr> {
    st.engine
        .start()
        .await
        .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "status": st.engine.status().await })))
}

async fn api_engine_stop(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    if let Err(e) = st.engine.stop().await {
        tracing::warn!("engine stop failed: {e}");
    }
    Json(json!({ "ok": true, "status": st.engine.status().await }))
}

async fn api_engine_restart(_auth: AuthSession, State(st): State<AppState>) -> Result<Json<Value>, ApiErr> {
    st.engine
        .restart()
        .await
        .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "status": st.engine.status().await })))
}

/// Real, backend-valid `--device` identifiers from the installed llama-server
/// (`--list-devices`). Windows positional indexes are NOT valid device names.
async fn api_engine_devices(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    match st.engine.list_devices().await {
        Ok(devices) => Ok(Json(json!({ "ok": true, "devices": devices }))),
        Err(e) => Ok(Json(json!({ "ok": false, "devices": [], "error": e.to_string() }))),
    }
}

/// v2.6.0: llama.cpp slot-caching status (settings, slot-cache dir state,
/// golden-file presence, server /slots capability probe).
async fn api_llama_slots_status(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Json<Value> {
    let cfg = st.cfg.lock().await.clone();
    let client = reqwest::Client::new();
    let mut val = crate::llama_slots::slot_cache_status(&st.db, &client, &cfg).await;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("slot_caching".to_string(), json!(cfg.engine.slot_caching));
        obj.insert("golden_prefill".to_string(), json!(cfg.engine.golden_prefill));
        obj.insert("cache_ram_mib".to_string(), json!(cfg.engine.cache_ram_mib));
    }
    Json(val)
}

/// v2.6.0: force a golden-prefill bake now (Settings button / first-run warm).
async fn api_llama_slots_bake(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Json<Value> {
    let cfg = st.cfg.lock().await.clone();
    let client = reqwest::Client::new();
    let res = crate::llama_slots::bake_golden_slot(&st.db, &client, &cfg).await;
    Json(res)
}

/// v2.7.0: blocking pre-flight for the UI. Called when the user focuses the
/// composer / before enabling Send: runs the golden bake/restore (with live
/// progress in the settings blob) and returns its result so the chat can show
/// a progress banner instead of racing the first message against a cold slot.
/// Idempotent — a no-op once the slot is warm this run, and re-bakes
/// automatically when the static-prefix hash changed (MCP list edits, persona
/// changes, mandatory-notes toggle flips).
async fn api_llama_slots_ensure(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Json<Value> {
    let cfg = st.cfg.lock().await.clone();
    let client = reqwest::Client::new();
    let res = crate::llama_slots::ensure_golden_prefill_blocking(&st.db, &client, &cfg).await;
    Json(res)
}
async fn api_strata_wake(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let mac = st
        .db
        .get_setting("llm_connection")
        .and_then(|c| c["strata_mac"].as_str().map(str::to_string))
        .unwrap_or_default();
    let clean_hex: String = mac
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect();
    if clean_hex.len() == 12 {
        let mut mac_bytes = [0u8; 6];
        for i in 0..6 {
            mac_bytes[i] = u8::from_str_radix(&clean_hex[i * 2..i * 2 + 2], 16).unwrap_or(0);
        }
        let mut pkt = vec![0xFFu8; 6];
        for _ in 0..16 {
            pkt.extend_from_slice(&mac_bytes);
        }
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            let _ = sock.set_broadcast(true);
            let _ = sock.send_to(&pkt, "255.255.255.255:9");
        }
        return Json(json!({ "ok": true, "wol_sent": true, "mac": mac }));
    }
    Json(json!({ "ok": true, "wol_sent": false, "detail": "No Strata MAC configured; local engine ready." }))
}

async fn api_models_list(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let (models_dir, active) = {
        let cfg = st.cfg.lock().await;
        (cfg.models_dir(), cfg.engine.model_path.clone())
    };
    let models = models::list_local_models(&models_dir);
    let downloads = st.downloader.list().await;
    Json(json!({
        "models": models,
        "downloads": downloads,
        "active_model_path": active,
    }))
}

async fn api_models_presets(_auth: AuthSession) -> Json<Value> {
    Json(json!({ "presets": models::rdna35_presets() }))
}

#[derive(Deserialize)]
struct HfSearchQuery {
    q: String,
}

async fn api_models_search(
    _auth: AuthSession,
    Query(q): Query<HfSearchQuery>,
) -> Result<Json<Value>, ApiErr> {
    let repos = models::search_hf_gguf(&q.q)
        .await
        .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({ "repos": repos })))
}

#[derive(Deserialize)]
struct HfRepoQuery {
    repo: String,
}

async fn api_models_repo_files(
    _auth: AuthSession,
    Query(q): Query<HfRepoQuery>,
) -> Result<Json<Value>, ApiErr> {
    let files = models::list_hf_repo_files(&q.repo)
        .await
        .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({ "files": files })))
}

#[derive(Deserialize)]
struct DownloadModelReq {
    repo_id: String,
    filename: String,
}

async fn api_models_download(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(req): Json<DownloadModelReq>,
) -> Result<Json<Value>, ApiErr> {
    let models_dir = st.cfg.lock().await.models_dir();
    let dl = st
        .downloader
        .start_download(models_dir, req.repo_id, req.filename, None)
        .await
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "download": dl })))
}

async fn api_models_downloads(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "downloads": st.downloader.list().await }))
}

#[derive(Deserialize)]
struct SelectModelReq {
    path: String,
    #[serde(default)]
    load: bool,
}

async fn api_models_select(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(req): Json<SelectModelReq>,
) -> Result<Json<Value>, ApiErr> {
    {
        let mut cfg = st.cfg.lock().await;
        if let Err(e) = cfg.reload_from_disk() {
            tracing::warn!("model select: reload from disk failed: {e}");
        }
        cfg.engine.model_path = req.path.clone();
        cfg.save()
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    if req.load {
        let was_running = st.engine.status().await.running;
        if was_running {
            st.engine
                .restart()
                .await
                .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
        } else {
            st.engine
                .start()
                .await
                .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
        }
    }
    Ok(Json(json!({
        "ok": true,
        "model_path": req.path,
        "status": st.engine.status().await,
    })))
}
