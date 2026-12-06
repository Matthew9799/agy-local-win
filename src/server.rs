use crate::agent::AgentRuntime;
use crate::auth::{
    extract_cookie, generate_session_token, hash_token, is_setup_complete, setup_initial_user,
    verify_password, SESSION_COOKIE_NAME,
};
use crate::config::{AppConfig, EngineConfig};
use crate::db::Database;
use crate::engine::EngineManager;
use crate::hardware::HardwareProfile;
use crate::models::{list_hf_repo_files, list_local_models, rdna35_presets, search_hf_gguf, ModelDownloader};
use crate::optimizer::{recommend_engine_config, run_live_benchmark};
use anyhow::Result;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post, put},
    Json, Router,
};
use futures_util::stream::Stream;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::{oneshot, Mutex};

#[derive(RustEmbed)]
#[folder = "static/"]
struct EmbeddedStatic;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Mutex<AppConfig>>,
    pub db: Arc<Database>,
    pub engine: Arc<EngineManager>,
    pub downloader: Arc<ModelDownloader>,
    pub agent: Arc<AgentRuntime>,
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(api_health))
        .route("/api/auth/me", get(api_auth_me))
        .route("/api/auth/setup", post(api_auth_setup))
        .route("/api/auth/login", post(api_auth_login))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/config", get(api_config))
        .route("/api/status", get(api_status))
        .route("/api/hardware", get(api_hardware))
        // Built-in llama.cpp Engine & Self-Optimizer
        .route("/api/engine/status", get(api_engine_status))
        .route("/api/engine/install", post(api_engine_install))
        .route("/api/engine/start", post(api_engine_start))
        .route("/api/engine/stop", post(api_engine_stop))
        .route("/api/engine/config", put(api_engine_update_config))
        .route("/api/optimize", post(api_optimize))
        .route("/api/optimize/benchmark", post(api_optimize_benchmark))
        // Model Hub & Resumable GGUF Downloader
        .route("/api/models/presets", get(api_models_presets))
        .route("/api/models/local", get(api_models_local))
        .route("/api/models/search", get(api_models_search))
        .route("/api/models/files", get(api_models_files))
        .route("/api/models/download", post(api_models_download))
        .route("/api/models/downloads", get(api_models_downloads))
        .route("/api/models/select", post(api_models_select))
        // Conversations & Streaming Chat (full agy-local-web parity)
        .route("/api/conversations", get(api_conv_list).post(api_conv_create))
        .route("/api/conversations/:cid", get(api_conv_get).patch(api_conv_patch).delete(api_conv_delete))
        .route("/api/conversations/:cid/chat", post(api_conv_chat))
        .route("/api/conversations/:cid/context", get(api_conv_context))
        .route("/api/conversations/:cid/approvals", get(api_conv_approvals))
        .route("/api/subagents/settings", get(api_subagent_settings_get).put(api_subagent_settings_put))
        .route("/api/subagents", get(api_subagents_list))
        // Embedded Obsidian Antigravity Web UI
        .route("/", get(serve_index))
        .route("/sw.js", get(serve_sw))
        .route("/static/*path", get(serve_static))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

async fn security_headers(req: axum::extract::Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self' ws: wss:; frame-ancestors 'none';",
        ),
    );
    resp
}

fn require_user(headers: &HeaderMap, db: &Database) -> Result<String, StatusCode> {
    let cookie_hdr = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
    let raw = extract_cookie(cookie_hdr, SESSION_COOKIE_NAME).ok_or(StatusCode::UNAUTHORIZED)?;
    let th = hash_token(&raw);
    db.validate_session(&th).ok_or(StatusCode::UNAUTHORIZED)
}

async fn api_health(State(st): State<AppState>) -> Json<Value> {
    let active = st.agent.active_turns.lock().await.len();
    Json(json!({
        "ok": true,
        "service": "agy-local-win",
        "version": env!("CARGO_PKG_VERSION"),
        "active_turns": active
    }))
}

async fn api_auth_me(State(st): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let setup = is_setup_complete(&st.db);
    if !setup {
        return Json(json!({ "authenticated": false, "needs_setup": true }));
    }
    match require_user(&headers, &st.db) {
        Ok(u) => Json(json!({ "authenticated": true, "username": u, "needs_setup": false })),
        Err(_) => Json(json!({ "authenticated": false, "needs_setup": false })),
    }
}

#[derive(Deserialize)]
struct AuthBody {
    username: Option<String>,
    password: String,
}

async fn api_auth_setup(State(st): State<AppState>, Json(body): Json<AuthBody>) -> impl IntoResponse {
    if is_setup_complete(&st.db) {
        return (StatusCode::CONFLICT, Json(json!({ "detail": "Already configured" }))).into_response();
    }
    let uname = body.username.unwrap_or_else(|| "admin".to_string());
    if let Err(e) = setup_initial_user(&st.db, &uname, &body.password) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "detail": e.to_string() }))).into_response();
    }
    let (raw, th) = generate_session_token();
    let _ = st.db.create_session(&th, &uname);
    let mut resp = Json(json!({ "ok": true, "username": uname })).into_response();
    let cookie = format!("{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000", SESSION_COOKIE_NAME, raw);
    resp.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    resp
}

async fn api_auth_login(State(st): State<AppState>, Json(body): Json<AuthBody>) -> impl IntoResponse {
    let stored_hash = st
        .db
        .get_setting("auth_password_hash")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    let stored_user = st
        .db
        .get_setting("auth_username")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "admin".to_string());

    if stored_hash.is_empty() || !verify_password(&body.password, &stored_hash) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "detail": "Invalid credentials" }))).into_response();
    }
    let (raw, th) = generate_session_token();
    let _ = st.db.create_session(&th, &stored_user);
    let mut resp = Json(json!({ "ok": true, "username": stored_user })).into_response();
    let cookie = format!("{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000", SESSION_COOKIE_NAME, raw);
    resp.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    resp
}

async fn api_auth_logout(State(st): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(raw) = extract_cookie(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()), SESSION_COOKIE_NAME) {
        let _ = st.db.revoke_session(&hash_token(&raw));
    }
    let mut resp = Json(json!({ "ok": true })).into_response();
    let cookie = format!("{}=; Path=/; HttpOnly; Max-Age=0", SESSION_COOKIE_NAME);
    resp.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    resp
}

async fn api_config(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let cfg = st.cfg.lock().await.clone();
    Ok(Json(json!({
        "default_workspace": cfg.default_workspace,
        "workspaces": [cfg.default_workspace],
        "personas": [{ "id": "default", "name": "Default Assistant" }],
        "mcp_servers": [],
        "provider": { "type": "llama_cpp", "label": format!("llama.cpp ({})", cfg.engine.backend) },
        "engine": cfg.engine,
    })))
}

async fn api_status(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let est = st.engine.status().await;
    Ok(Json(json!({
        "desktop_reachable": est.healthy,
        "loaded": est.healthy,
        "model": if est.model_name.is_empty() { "No model loaded" } else { &est.model_name },
        "provider_label": format!("llama.cpp · {}", est.backend),
        "context_native": est.ctx_size,
        "engine": est,
    })))
}

async fn api_hardware(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    Ok(Json(serde_json::to_value(HardwareProfile::detect()).unwrap_or_default()))
}

async fn api_engine_status(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    Ok(Json(serde_json::to_value(st.engine.status().await).unwrap_or_default()))
}

#[derive(Deserialize)]
struct InstallReq {
    backend: Option<String>,
}

async fn api_engine_install(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<InstallReq>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_user(&headers, &st.db).map_err(|s| (s, Json(json!({ "detail": "Unauthorized" }))))?;
    let backend = match body.backend.as_deref() {
        Some("auto") | None => HardwareProfile::detect().recommended_backend,
        Some(b) => b.to_string(),
    };
    let bin = st
        .engine
        .install_latest(&backend)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({ "detail": e.to_string() }))))?;
    Ok(Json(json!({ "ok": true, "backend": backend, "binary_path": bin })))
}

async fn api_engine_start(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_user(&headers, &st.db).map_err(|s| (s, Json(json!({ "detail": "Unauthorized" }))))?;
    st.engine
        .start()
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({ "detail": e.to_string() }))))?;
    Ok(Json(json!({ "ok": true, "status": st.engine.status().await })))
}

async fn api_engine_stop(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_user(&headers, &st.db).map_err(|s| (s, Json(json!({ "detail": "Unauthorized" }))))?;
    let _ = st.engine.stop().await;
    Ok(Json(json!({ "ok": true })))
}

async fn api_engine_update_config(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(ec): Json<EngineConfig>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let mut cfg = st.cfg.lock().await;
    cfg.engine = ec;
    let _ = cfg.save();
    Ok(Json(json!({ "ok": true, "engine": cfg.engine })))
}

#[derive(Deserialize)]
struct OptimizeReq {
    model_size_gib: Option<f64>,
    apply: Option<bool>,
}

async fn api_optimize(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<OptimizeReq>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let hw = HardwareProfile::detect();
    let mut cfg = st.cfg.lock().await;
    let model_gib = body.model_size_gib.unwrap_or_else(|| {
        std::fs::metadata(&cfg.engine.model_path)
            .map(|m| m.len() as f64 / (1024.0 * 1024.0 * 1024.0))
            .unwrap_or(19.2)
    });
    let report = recommend_engine_config(&hw, model_gib, &cfg.engine);
    if body.apply.unwrap_or(false) {
        cfg.engine = report.recommended.clone();
        let _ = cfg.save();
    }
    Ok(Json(serde_json::to_value(report).unwrap_or_default()))
}

async fn api_optimize_benchmark(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_user(&headers, &st.db).map_err(|s| (s, Json(json!({ "detail": "Unauthorized" }))))?;
    let base_url = st.cfg.lock().await.llama_base_url();
    let bench = run_live_benchmark(&base_url, "")
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({ "detail": e.to_string() }))))?;
    Ok(Json(serde_json::to_value(bench).unwrap_or_default()))
}

async fn api_models_presets(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    Ok(Json(json!({ "presets": rdna35_presets() })))
}

async fn api_models_local(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let dir = st.cfg.lock().await.models_dir();
    Ok(Json(json!({ "models": list_local_models(&dir) })))
}

async fn api_models_search(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_user(&headers, &st.db).map_err(|s| (s, Json(json!({ "detail": "Unauthorized" }))))?;
    let query = q.get("q").cloned().unwrap_or_else(|| "Qwen3-30B-A3B".to_string());
    let hits = search_hf_gguf(&query)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({ "detail": e.to_string() }))))?;
    Ok(Json(json!({ "repos": hits })))
}

async fn api_models_files(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_user(&headers, &st.db).map_err(|s| (s, Json(json!({ "detail": "Unauthorized" }))))?;
    let repo = q.get("repo").cloned().unwrap_or_default();
    let files = list_hf_repo_files(&repo)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({ "detail": e.to_string() }))))?;
    Ok(Json(json!({ "files": files })))
}

#[derive(Deserialize)]
struct DownloadReq {
    repo_id: String,
    filename: String,
    hf_token: Option<String>,
}

async fn api_models_download(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<DownloadReq>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_user(&headers, &st.db).map_err(|s| (s, Json(json!({ "detail": "Unauthorized" }))))?;
    let dir = st.cfg.lock().await.models_dir();
    let prog = st
        .downloader
        .start_download(dir, body.repo_id, body.filename, body.hf_token)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({ "detail": e.to_string() }))))?;
    Ok(Json(serde_json::to_value(prog).unwrap_or_default()))
}

async fn api_models_downloads(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    Ok(Json(json!({ "downloads": st.downloader.list().await })))
}

#[derive(Deserialize)]
struct SelectModelReq {
    path: String,
    auto_optimize: Option<bool>,
}

async fn api_models_select(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SelectModelReq>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let mut cfg = st.cfg.lock().await;
    cfg.engine.model_path = body.path.clone();
    if body.auto_optimize.unwrap_or(true) {
        let hw = HardwareProfile::detect();
        let sz = std::fs::metadata(&body.path)
            .map(|m| m.len() as f64 / (1024.0 * 1024.0 * 1024.0))
            .unwrap_or(19.2);
        let rep = recommend_engine_config(&hw, sz, &cfg.engine);
        cfg.engine = rep.recommended;
        cfg.engine.model_path = body.path;
    }
    let _ = cfg.save();
    Ok(Json(json!({ "ok": true, "engine": cfg.engine })))
}

async fn api_conv_list(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let list = st
        .db
        .list_conversations(q.get("q").map(|s| s.as_str()))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({ "conversations": list })))
}

#[derive(Deserialize)]
struct CreateConvReq {
    title: Option<String>,
    workspace: Option<String>,
    model: Option<String>,
}

async fn api_conv_create(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateConvReq>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let def_ws = st.cfg.lock().await.default_workspace.to_string_lossy().to_string();
    let conv = st
        .db
        .create_conversation(
            body.title.as_deref().unwrap_or(""),
            body.workspace.as_deref().unwrap_or(&def_ws),
            body.model.as_deref().unwrap_or("auto"),
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({ "conversation": conv })))
}

async fn api_conv_get(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(cid): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let conv = st.db.get_conversation(&cid).ok_or(StatusCode::NOT_FOUND)?;
    let msgs = st.db.list_messages(&cid, 100).unwrap_or_default();
    let running = st.agent.active_turns.lock().await.contains_key(&cid);
    Ok(Json(json!({
        "conversation": conv,
        "messages": msgs,
        "total_messages": msgs.len(),
        "running": running,
        "queue": [],
    })))
}

#[derive(Deserialize)]
struct PatchConvReq {
    title: Option<String>,
    pinned: Option<bool>,
}

async fn api_conv_patch(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(cid): Path<String>,
    Json(body): Json<PatchConvReq>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    if let Some(t) = body.title {
        let _ = st.db.update_conversation_title(&cid, &t);
    }
    if let Some(p) = body.pinned {
        let _ = st.db.update_conversation_pinned(&cid, p);
    }
    let conv = st.db.get_conversation(&cid).ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(json!({ "conversation": conv })))
}

async fn api_conv_delete(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(cid): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let _ = st.db.delete_conversation(&cid);
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ChatReq {
    prompt: String,
}

async fn api_conv_chat(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(cid): Path<String>,
    Json(body): Json<ChatReq>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let mut rx = st
        .agent
        .start_turn(cid, body.prompt)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    let stream = async_stream::stream! {
        while let Ok(ev) = rx.recv().await {
            let is_terminal = ev.event == "done" || ev.event == "error" || ev.event == "cancelled";
            let data = serde_json::to_string(&ev.data).unwrap_or_else(|_| "{}".to_string());
            yield Ok(Event::default().event(ev.event).data(data));
            if is_terminal {
                break;
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

async fn api_conv_context(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(_cid): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let ctx = st.cfg.lock().await.engine.ctx_size;
    Ok(Json(json!({ "prompt_tokens": 0, "context_native": ctx, "percent": 0.0 })))
}

async fn api_conv_approvals(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(_cid): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    Ok(Json(json!({ "approvals": [] })))
}

async fn api_subagent_settings_get(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let max_p = st.db.get_setting("subagents_max_parallel").and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(Json(json!({
        "enabled": false,
        "max_parallel": max_p,
        "active": 0,
        "native_enabled": false,
        "orchestrator_only": false
    })))
}

async fn api_subagent_settings_put(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    let max_p = body["max_parallel"].as_u64().unwrap_or(0).min(8);
    let _ = st.db.set_setting("subagents_max_parallel", &json!(max_p));
    Ok(Json(json!({
        "ok": true,
        "enabled": max_p > 0,
        "max_parallel": max_p,
        "active": 0,
        "native_enabled": max_p > 0,
        "orchestrator_only": false
    })))
}

async fn api_subagents_list(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let _ = require_user(&headers, &st.db)?;
    Ok(Json(json!({ "runs": [] })))
}

async fn serve_index() -> impl IntoResponse {
    serve_embedded("index.html")
}

async fn serve_sw() -> impl IntoResponse {
    serve_embedded("sw.js")
}

async fn serve_static(Path(path): Path<String>) -> impl IntoResponse {
    serve_embedded(path.trim_start_matches('/'))
}

fn serve_embedded(path: &str) -> Response {
    match EmbeddedStatic::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            (
                [(header::CONTENT_TYPE, mime.as_ref().to_string())],
                content.data.into_owned(),
            )
                .into_response()
        }
        None => (StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

pub async fn serve_forever(
    cfg_override: Option<AppConfig>,
    shutdown_rx: Option<oneshot::Receiver<()>>,
) -> Result<()> {
    let cfg = match cfg_override {
        Some(c) => c,
        None => AppConfig::load_or_create(None)?,
    };
    let bind_addr = format!("{}:{}", cfg.host, cfg.port);
    let db = Arc::new(Database::open(&cfg.db_path())?);
    let cfg_arc = Arc::new(Mutex::new(cfg.clone()));
    let engine = Arc::new(EngineManager::new(cfg_arc.clone()));
    let downloader = Arc::new(ModelDownloader::new());
    let agent = Arc::new(AgentRuntime::new(db.clone(), cfg_arc.clone()));

    if cfg.engine.auto_start && !cfg.engine.model_path.is_empty() {
        if let Err(e) = engine.start().await {
            tracing::warn!("llama-server auto-start skipped: {}", e);
        }
    }

    let state = AppState {
        cfg: cfg_arc,
        db,
        engine: engine.clone(),
        downloader,
        agent,
    };

    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    tracing::info!("Antigravity Local (Rust) listening on http://{}", bind_addr);

    if let Some(rx) = shutdown_rx {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await?;
    } else {
        axum::serve(listener, app).await?;
    }

    let _ = engine.stop().await;
    Ok(())
}
