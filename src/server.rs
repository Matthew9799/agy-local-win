use crate::agent::{normalize_url_cmp, AgentRuntime, SseFrame};
use crate::auth::{
    extract_cookie, generate_session_token, hash_password, hash_token, is_setup_complete,
    setup_initial_user, verify_password, SESSION_COOKIE_NAME,
};
use crate::config::AppConfig;
use crate::db::Database;
use crate::engine::{clean_model_display_name, EngineManager, ReasoningCapabilities};
use crate::extract::extract_document_text;
use crate::hardware::HardwareProfile;
use crate::models::{list_local_models, rdna35_presets, ModelDownloader};
use crate::optimizer::recommend_engine_config;
use crate::skills;
use anyhow::Result;
use axum::body::Body;
use axum::extract::ws::{Message as WsMessage, WebSocket};
use axum::extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::Router;
use chrono::{Datelike, Local, Timelike};
use futures_util::Stream;
use regex::Regex;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sysinfo::System;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Mutex};
use tower_http::cors::CorsLayer;

#[derive(RustEmbed)]
#[folder = "static/"]
struct StaticAssets;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Mutex<AppConfig>>,
    pub db: Arc<Database>,
    pub engine: Arc<EngineManager>,
    pub downloader: Arc<ModelDownloader>,
    pub agent: Arc<AgentRuntime>,
}

fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// v2.2.14 (ported from agy-local-web v5.3.7 leak fix): prune uploaded files
/// not touched in 7 days. Uploads accumulated forever in data/uploads.
fn prune_old_uploads(cfg: &Arc<Mutex<AppConfig>>) {
    const UPLOAD_MAX_AGE_SECS: f64 = 7.0 * 86400.0;
    let dir = match cfg.try_lock() {
        Ok(c) => c.uploads_dir(),
        Err(_) => return,
    };
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let cutoff = epoch_now() - UPLOAD_MAX_AGE_SECS;
    for e in rd.flatten() {
        if let Ok(md) = e.metadata() {
            if let Ok(mt) = md.modified() {
                if let Ok(ts) = mt.duration_since(UNIX_EPOCH) {
                    if ts.as_secs_f64() < cutoff {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
    }
}

pub fn build_state(cfg: AppConfig) -> Result<AppState> {
    let db = Arc::new(Database::open(&cfg.db_path())?);
    let cfg_arc = Arc::new(Mutex::new(cfg));
    let engine = Arc::new(EngineManager::new(cfg_arc.clone()));
    let models = Arc::new(ModelDownloader::new());
    let agent = AgentRuntime::new(db.clone(), cfg_arc.clone(), engine.clone());
    Ok(AppState {
        cfg: cfg_arc,
        db,
        engine,
        downloader: models,
        agent,
    })
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/favicon.ico", get(serve_favicon))
        .route("/apple-touch-icon.png", get(serve_apple_icon))
        .route("/apple-touch-icon-precomposed.png", get(serve_apple_icon))
        .route("/sw.js", get(serve_sw))
        .route("/static/*path", get(serve_static_asset))
        .route("/models/*path", get(serve_model_icon))
        // Core & Build
        .route("/api/health", get(api_health))
        .route("/api/build", get(api_build))
        // Auth & Security
        .route("/api/auth/me", get(api_auth_me))
        .route("/api/auth/login", post(api_auth_login))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/auth/passkey/login/options", post(api_not_configured))
        .route("/api/auth/passkey/login/verify", post(api_not_configured))
        .route("/api/auth/passkey/register/options", post(api_not_configured))
        .route("/api/auth/passkey/register/verify", post(api_not_configured))
        .route("/api/security/passkeys", get(api_list_passkeys))
        .route("/api/security/passkeys/:id", delete(api_ok_true))
        .route("/api/security/sessions", get(api_security_sessions))
        .route("/api/security/sessions/:id", delete(api_security_revoke_session))
        .route("/api/security/sessions/revoke-others", post(api_security_revoke_others))
        .route("/api/security/password", post(api_security_change_password))
        .route("/api/security/totp/setup", post(api_not_configured))
        .route("/api/security/totp/enable", post(api_not_configured))
        .route("/api/security/totp/disable", post(api_ok_true))
        // Push stubs (desktop webview uses native notifications)
        .route("/api/push/vapid-public-key", get(api_push_key))
        .route("/api/push/subscribe", post(api_ok_true))
        .route("/api/push/unsubscribe", post(api_ok_true))
        .route("/api/push/test", post(api_ok_true))
        // Status, Hardware, Engine, Models & Config
        .route("/api/status", get(api_status))
        .route("/api/config", get(api_config))
        .route("/api/hardware", get(api_hardware))
        .route("/api/optimize", get(api_optimize).post(api_optimize_apply))
        .route("/api/engine/status", get(api_engine_status))
        .route("/api/engine/config", get(api_engine_config).put(api_engine_config_update))
        .route("/api/engine/install", post(api_engine_install))
        .route("/api/engine/start", post(api_engine_start))
        .route("/api/engine/stop", post(api_engine_stop))
        .route("/api/engine/restart", post(api_engine_restart))
        // Legacy / Web parity strata lifecycle endpoints mapped to managed llama-server
        .route("/api/strata/wake", post(api_engine_wake))
        .route("/api/strata/load", post(api_engine_start))
        .route("/api/strata/unload", post(api_engine_stop))
        // Models
        .route("/api/models", get(api_models_list))
        .route("/api/models/presets", get(api_models_presets))
        .route("/api/models/search", get(api_models_search))
        .route("/api/models/repo-files", get(api_models_repo_files))
        .route("/api/models/download", post(api_models_download))
        .route("/api/models/downloads", get(api_models_downloads))
        .route("/api/models/select", post(api_models_select))
        // Settings & Connection Profiles
        .route("/api/settings", get(api_settings_get).patch(api_settings_patch))
        .route("/api/settings/auto-resume", get(api_auto_resume_get).patch(api_auto_resume_patch))
        .route("/api/settings/connection", get(api_connection_get).put(api_connection_put))
        .route("/api/settings/connection/test", post(api_connection_test))
        .route("/api/settings/profiles", get(api_profiles_list).post(api_profiles_save))
        .route("/api/settings/profiles/:pid", delete(api_profiles_delete))
        .route("/api/settings/profiles/:pid/activate", post(api_profiles_activate))
        // MCP Registry
        .route("/api/mcp/servers", get(api_mcp_list).post(api_mcp_upsert))
        .route("/api/mcp/servers/:sid", patch(api_mcp_toggle).delete(api_mcp_delete))
        .route("/api/mcp/import-json", post(api_mcp_import))
        .route("/api/mcp/scan-dirs", put(api_ok_true))
        .route("/api/mcp/scan", post(api_mcp_scan))
        // Personas, Templates, Artifacts
        .route("/api/personas", get(api_personas_list).post(api_personas_create))
        .route("/api/personas/:pid", delete(api_personas_delete))
        .route("/api/templates", get(api_templates_list).post(api_templates_create))
        .route("/api/templates/:tid", delete(api_templates_delete))
        .route("/api/artifacts", get(api_artifacts_list).post(api_artifacts_create))
        .route("/api/artifacts/:aid", delete(api_artifacts_delete))
        // Shared Skills
        .route("/api/skills", get(api_skills_list).post(api_skills_upsert))
        .route("/api/skills/:name", patch(api_skills_patch).delete(api_skills_delete))
        // Uploads & Document Extraction / Preview
        .route("/api/uploads", post(api_upload_file).layer(DefaultBodyLimit::max(35 * 1024 * 1024)))
        .route("/api/uploads/:fname", get(api_serve_upload))
        .route("/api/uploads/:fname/preview", get(api_preview_upload))
        // Conversations & Chat Streaming
        .route("/api/conversations", get(api_conversations_list).post(api_conversations_create))
        .route("/api/conversations/:cid", get(api_conversation_get).patch(api_conversation_patch).delete(api_conversation_delete))
        .route("/api/conversations/:cid/chat", post(api_chat_stream))
        .route("/api/conversations/:cid/stream", get(api_reconnect_stream))
        .route("/api/conversations/:cid/context", get(api_conversation_context))
        .route("/api/conversations/:cid/context-snippet", get(api_conversation_context_snippet))
        .route("/api/conversations/:cid/cancel", post(api_chat_cancel))
        .route("/api/conversations/:cid/queue", delete(api_chat_clear_queue))
        .route("/api/conversations/:cid/fork", post(api_conversation_fork))
        .route("/api/conversations/:cid/regenerate", post(api_conversation_regenerate))
        .route("/api/conversations/:cid/export", get(api_conversation_export))
        .route("/api/conversations/:cid/summary", post(api_conversation_summary))
        .route("/api/conversations/:cid/resume-note", get(api_resume_note_get).put(api_resume_note_put).delete(api_resume_note_delete))
        .route("/api/conversations/:cid/approvals", get(api_approvals_list))
        .route("/api/approvals/:aid", post(api_approvals_resolve))
        .route("/api/messages/:mid/tool/:tid", get(api_full_tool_output))
        // Subagents & Workflows
        .route("/api/subagents/settings", get(api_subagent_settings_get).put(api_subagent_settings_put))
        .route("/api/subagents", get(api_subagents_list))
        .route("/api/conversations/:cid/subagents", post(api_subagent_launch))
        .route("/api/conversations/:cid/subagents/batch", post(api_subagent_batch))
        .route("/api/subagents/batches", get(api_subagent_batches))
        .route("/api/subagents/batches/:bid", get(api_subagent_batch_get))
        .route("/api/subagents/batches/:bid/cancel", post(api_ok_true))
        .route("/api/subagents/batches/:bid/retry-failed", post(api_ok_true))
        .route("/api/subagents/:rid", get(api_subagent_get))
        .route("/api/subagents/:rid/steer", post(api_subagent_steer))
        .route("/api/subagents/:rid/retry", post(api_subagent_retry))
        .route("/api/subagents/:rid/cancel", post(api_subagent_cancel))
        .route("/api/subagents/:rid/synthesize", post(api_subagent_synthesize))
        .route("/api/conversations/:cid/workflows", post(api_workflow_start))
        .route("/api/workflows", get(api_workflows_list))
        .route("/api/workflows/:wid", get(api_workflow_get).delete(api_ok_true))
        .route("/api/workflows/:wid/cancel", post(api_ok_true))
        .route("/api/workflows/:wid/steps/:sno/steer", post(api_ok_true))
        .route("/api/workflows/:wid/steps/:sno/retry", post(api_ok_true))
        .route("/api/workflow-templates", get(api_wf_templates_list).post(api_wf_templates_create))
        .route("/api/workflow-templates/:tid", get(api_wf_template_get).patch(api_ok_true).delete(api_wf_template_delete))
        .route("/api/workflow-templates/:tid/launch", post(api_wf_template_launch))
        // Automations / Schedules
        .route("/api/automations", get(api_automations_get))
        .route("/api/automations/runs", get(api_automation_runs_get))
        .route("/api/schedules", get(api_schedules_list).post(api_schedules_create))
        .route("/api/schedules/:sid", patch(api_schedules_patch).delete(api_schedules_delete))
        .route("/api/schedules/:sid/run", post(api_schedules_run_now))
        // Workspace Files, Git Diff, Logs, Ops & Terminal
        .route("/api/files", get(api_files_list))
        .route("/api/files/read", get(api_files_read))
        .route("/api/files/write", put(api_files_write))
        .route("/api/git/diff", get(api_git_diff))
        .route("/api/logs/sources", get(api_logs_sources))
        .route("/api/logs/stream", get(api_logs_stream))
        .route("/api/docker/containers", get(api_docker_containers))
        .route("/api/docker/containers/:name/restart", post(api_docker_restart))
        .route("/api/ops/summary", get(api_ops_summary))
        .route("/api/ops/fail2ban/unban", post(api_ok_true))
        .route("/api/ops/run-script", post(api_ok_true))
        .route("/api/ops/self-update", post(api_ok_true))
        .route("/api/backup/export", get(api_backup_export))
        // v2.2.2 (ported from agy-local-web v5.1.4): agent file-tool backup sets.
        .route("/api/ops/file-backups", get(api_file_backup_status))
        .route("/api/ops/file-backups/sweep", post(api_file_backup_sweep))
        .route("/api/terminal/run", post(api_terminal_run))
        .route("/api/terminal/ws", get(api_terminal_ws))
        .fallback(get(serve_static_fallback))
        .layer(CorsLayer::permissive())
        .layer(middleware::from_fn(security_headers_mw))
        .with_state(state)
}

/// v2.2.14 (ported from agy-local-web v5.3.7): restore the security headers
/// the desktop app never emitted. There is no inline <script> anywhere in the
/// frontend, but index.html uses inline `style=` attributes, so style keeps
/// 'unsafe-inline' while scripts stay 'self'-only. The upload PDF preview is a
/// same-origin iframe; the terminal is a same-origin WebSocket.
async fn security_headers_mw(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    h.insert("referrer-policy", HeaderValue::from_static("strict-origin-when-cross-origin"));
    h.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data:; frame-src 'self'; connect-src 'self' ws: wss:; \
             worker-src 'self'; base-uri 'self'; form-action 'self'; object-src 'none'"
        ),
    );
    resp
}

pub async fn serve_desktop(
    mut cfg: AppConfig,
    tx_url: std::sync::mpsc::Sender<String>,
    rx_shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    let bind_addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(_) => tokio::net::TcpListener::bind("127.0.0.1:0").await?,
    };
    let actual_port = listener.local_addr()?.port();
    cfg.port = actual_port;
    let url = format!("http://127.0.0.1:{}/", actual_port);
    let state = build_state(cfg)?;
    let _ = tx_url.send(url);
    run_with_listener(state, listener, Some(rx_shutdown)).await
}

pub async fn serve_forever(cfg_opt: Option<AppConfig>, shutdown_rx: Option<oneshot::Receiver<()>>) -> Result<()> {
    let cfg = match cfg_opt {
        Some(c) => c,
        None => AppConfig::load_or_create(None)?,
    };
    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let state = build_state(cfg)?;
    run_with_listener(state, listener, shutdown_rx).await
}

async fn run_with_listener(
    state: AppState,
    listener: tokio::net::TcpListener,
    shutdown_rx: Option<oneshot::Receiver<()>>,
) -> Result<()> {
    let addr = listener.local_addr()?;
    tracing::info!("Antigravity Local Server v{} listening on http://{}", env!("CARGO_PKG_VERSION"), addr);

    // Honor auto_start if configured, otherwise leave unloaded until first message (lazy loading)
    {
        let c = state.cfg.lock().await.clone();
        if c.engine.auto_start {
            if let Err(e) = state.engine.start().await {
                tracing::warn!("Initial llama-server start deferred: {}", e);
            }
        }
    }

    // Recover orphaned turns after restart
    {
        let agent = state.agent.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            agent.auto_resume_interrupted().await;
        });
    }

    // Background 30-second supervisor: enforces 30-min idle unload + runs due cron automations
    let bg_state = state.clone();
    let bg_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        let mut maintenance_counter: u32 = 0;
        loop {
            interval.tick().await;
            let db_idle = bg_state
                .db
                .get_setting("idle_unload_minutes")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            bg_state.engine.check_idle_unload(db_idle).await;
            tick_due_schedules(&bg_state).await;
            // v2.2.14 (ported from agy-local-web v5.3.7 leak fix): bound the
            // in-memory caches every tick (cheap), and run the uploads prune
            // every 10th tick (~5 minutes) like the web repo's maintenance loop.
            bg_state.agent.sweep_finished_turns();
            bg_state.agent.shell_pool.sweep_bg_tasks();
            maintenance_counter = maintenance_counter.wrapping_add(1);
            if maintenance_counter % 10 == 0 {
                prune_old_uploads(&bg_state.cfg);
                // v2.2.14 (port of web v5.3.7): revoked/expired sessions rows
                // accumulated forever — prune them on the same ~5min cadence.
                bg_state.db.prune_expired_sessions();
            }
        }
    });

    let app = build_router(state.clone());
    let shutdown_engine = state.engine.clone();
    let (tx_stopped, mut rx_stopped) = tokio::sync::oneshot::channel::<()>();
    let srv_fut = axum::serve(listener, app).with_graceful_shutdown(async move {
        if let Some(rx) = shutdown_rx {
            let _ = rx.await;
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
        // Immediately stop llama-server before waiting on open WebView2/SSE keep-alive sockets
        let _ = shutdown_engine.stop().await;
        let _ = tx_stopped.send(());
    });
    tokio::select! {
        res = srv_fut => {
            if let Err(e) = res {
                tracing::warn!("Server error: {}", e);
            }
        }
        _ = async {
            let _ = (&mut rx_stopped).await;
            tokio::time::sleep(Duration::from_millis(800)).await;
        } => {
            tracing::info!("Shutdown drain timeout elapsed; forcing clean exit.");
        }
    }

    bg_task.abort();
    tracing::info!("Shutting down managed llama-server cleanly...");
    let _ = state.engine.stop().await;
    Ok(())
}

async fn tick_due_schedules(st: &AppState) {
    let now = epoch_now();
    for sched in st.db.list_schedules() {
        if !sched["enabled"].as_bool().unwrap_or(false) {
            continue;
        }
        let next_at = sched["next_run_at"].as_f64().unwrap_or(0.0);
        if next_at > 0.0 && next_at <= now {
            let st_clone = st.clone();
            let sched_clone = sched.clone();
            // v2.2.14 (ported from agy-local-web v5.3.7): skip schedules whose
            // trigger is currently in flight, and always advance next_run_at so
            // a failing cron expression can't re-spawn every 30s tick.
            if let Some(sid) = sched["id"].as_str() {
                if schedule_inflight(sid) {
                    continue;
                }
            }
            if let Some(sid) = sched["id"].as_str() {
                if let Some(cron) = sched["cron_expr"].as_str() {
                    if let Ok(nxt) = compute_next_cron_run(cron) {
                        let _ = st.db.update_schedule(sid, &json!({"next_run_at": nxt, "last_run_at": now}));
                    } else {
                        // Unparseable cron: park it an hour out instead of
                        // re-firing this schedule on every tick.
                        let _ = st.db.update_schedule(sid, &json!({"next_run_at": now + 3600.0, "last_run_at": now}));
                    }
                }
            }
            tokio::spawn(async move {
                execute_schedule(&st_clone, &sched_clone).await;
            });
        }
    }
}

/// v2.2.14 (ported from agy-local-web v5.3.7): in-flight marker for schedule
/// triggers so a manual "run now" and a due cron tick can't double-fire the
/// same schedule while its turn is still running.
static SCHED_INFLIGHT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

struct ClaimGuard(String);
impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = SCHED_INFLIGHT.lock() {
            g.remove(&self.0);
        }
    }
}

/// True when the schedule's trigger is currently executing (skip re-trigger).
pub fn schedule_inflight(sid: &str) -> bool {
    SCHED_INFLIGHT.lock().map(|g| g.contains(sid)).unwrap_or(false)
}

async fn execute_schedule(st: &AppState, sched: &Value) {
    let sid = sched["id"].as_str().unwrap_or("");
    {
        let mut guard = match SCHED_INFLIGHT.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if !guard.insert(sid.to_string()) {
            return;
        }
    }
    // Release the claim on return (RAII — also covers early returns).
    let _claim = ClaimGuard(sid.to_string());
    let name = sched["name"].as_str().unwrap_or("Automation");
    let prompt = sched["prompt"].as_str().unwrap_or("");
    let ws = sched["workspace"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            st.cfg
                .try_lock()
                .map(|c| c.default_workspace.to_string_lossy().to_string())
                .unwrap_or_default()
        });
    let Ok(conv) = st.db.create_conversation(&format!("[Auto] {}", name), &ws, "primary", "auto", "default", "", false, true, false) else {
        return;
    };
    let Ok(run_id) = st.db.create_schedule_run(sid, &conv.id) else {
        return;
    };
    match st.agent.start_turn(&conv.id, prompt, false).await {
        Ok(_) => {
            loop {
                tokio::time::sleep(Duration::from_millis(300)).await;
                if !st.agent.is_running(&conv.id).await {
                    break;
                }
            }
            let msgs = st.db.get_visible_messages(&conv.id);
            let summary = msgs
                .iter()
                .rev()
                .find(|m| m.role == "assistant")
                .map(|m| m.content.chars().take(400).collect::<String>())
                .unwrap_or_default();
            let _ = st.db.finish_schedule_run(&run_id, "done", &summary, "");
        }
        Err(e) => {
            let _ = st.db.finish_schedule_run(&run_id, "error", "", &e.to_string());
        }
    }
}

// ---------- Static Asset Handlers ----------
fn embed_file(rel_path: &str, cache_ctrl: &str) -> Response {
    let clean = rel_path.trim_start_matches('/');
    match StaticAssets::get(clean) {
        Some(file) => {
            let mime = mime_guess::from_path(clean).first_or_octet_stream();
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime.as_ref())
                .header(header::CACHE_CONTROL, cache_ctrl)
                .body(Body::from(file.data.to_vec()))
                .unwrap()
        }
        None => (StatusCode::NOT_FOUND, "Asset not found").into_response(),
    }
}

async fn serve_index() -> impl IntoResponse {
    embed_file("index.html", "no-store")
}
async fn serve_favicon() -> impl IntoResponse {
    embed_file("favicon.ico", "public, max-age=3600")
}
async fn serve_apple_icon() -> impl IntoResponse {
    embed_file("apple-touch-icon.png", "public, max-age=3600")
}
async fn serve_sw() -> impl IntoResponse {
    embed_file("sw.js", "no-store")
}
async fn serve_static_asset(AxumPath(path): AxumPath<String>) -> impl IntoResponse {
    let clean = path.trim_start_matches('/');
    let ctrl = if clean.ends_with(".svg") || clean.ends_with(".png") {
        "public, max-age=86400"
    } else {
        "no-store"
    };
    embed_file(clean, ctrl)
}
async fn serve_model_icon(AxumPath(path): AxumPath<String>) -> impl IntoResponse {
    let clean = format!("models/{}", path.trim_start_matches('/'));
    embed_file(&clean, "public, max-age=86400")
}
async fn serve_static_fallback(uri: axum::http::Uri) -> impl IntoResponse {
    let clean = uri.path().trim_start_matches('/');
    if clean.starts_with("api/") {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "API endpoint not found"}))).into_response();
    }
    if StaticAssets::get(clean).is_some() {
        return embed_file(clean, "no-store");
    }
    embed_file("index.html", "no-store")
}

// ---------- Auth Helpers ----------
fn session_hash_from_headers(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
    let raw = extract_cookie(cookie, SESSION_COOKIE_NAME)?;
    Some(hash_token(&raw))
}

fn require_user(state: &AppState, headers: &HeaderMap) -> Result<(String, String), (StatusCode, Json<Value>)> {
    let Some(token_hash) = session_hash_from_headers(headers) else {
        return Err((StatusCode::UNAUTHORIZED, Json(json!({"detail": "Authentication required"}))));
    };
    let Some(user) = state.db.verify_session(&token_hash) else {
        return Err((StatusCode::UNAUTHORIZED, Json(json!({"detail": "Session expired"}))));
    };
    Ok((user, token_hash))
}

// ---------- Core / Build / Security ----------
async fn api_health() -> impl IntoResponse {
    Json(json!({"ok": true, "app": "agy-local-win", "version": env!("CARGO_PKG_VERSION")}))
}

async fn api_build() -> impl IntoResponse {
    let build_id = StaticAssets::get("BUILD_ID")
        .map(|f| String::from_utf8_lossy(&f.data).trim().to_string())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    Json(json!({"build_id": build_id, "version": env!("CARGO_PKG_VERSION")}))
}

async fn api_auth_me(State(st): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    let setup_complete = is_setup_complete(&st.db);
    if !setup_complete {
        return Json(json!({"authenticated": false, "needs_setup": true, "user": null}));
    }
    match require_user(&st, &headers) {
        Ok((user, _)) => Json(json!({"authenticated": true, "needs_setup": false, "user": {"username": user}})),
        Err(_) => Json(json!({"authenticated": false, "needs_setup": false, "user": null})),
    }
}

#[derive(Deserialize)]
struct LoginReq {
    username: Option<String>,
    password: String,
}

async fn api_auth_login(State(st): State<AppState>, Json(req): Json<LoginReq>) -> Response {
    let uname = req.username.as_deref().unwrap_or("admin").trim().to_string();
    let uname_eff = if uname.is_empty() { "admin".to_string() } else { uname };

    if !is_setup_complete(&st.db) {
        if let Err(e) = setup_initial_user(&st.db, &uname_eff, &req.password) {
            return (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response();
        }
    } else {
        let saved_user = st.db.get_setting("auth_username").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        let saved_hash = st.db.get_setting("auth_password_hash").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        if (!saved_user.is_empty() && !uname_eff.eq_ignore_ascii_case(&saved_user) && uname_eff != "admin")
            || !verify_password(&req.password, &saved_hash)
        {
            return (StatusCode::UNAUTHORIZED, Json(json!({"detail": "Invalid username or password"}))).into_response();
        }
    }

    let (raw, thash) = generate_session_token();
    if let Err(e) = st.db.create_session(&thash, &uname_eff) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))).into_response();
    }
    let cookie_val = format!("{session}={raw}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000{secure}", session = SESSION_COOKIE_NAME, secure = if force_secure_cookies() { "; Secure" } else { "" });
    let mut resp = Json(json!({"ok": true, "username": uname_eff})).into_response();
    resp.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie_val).unwrap());
    resp
}

/// Audit M2 (v2.1.0, ported from agy-local-web v5.1.1): server-side flag to mark
/// session cookies Secure when terminating TLS at a reverse proxy. The win app
/// does not derive Secure from client-supplied headers, so it is not vulnerable
/// to the X-Forwarded-Proto spoofing; this flag exists for parity + HTTPS deploys.
fn force_secure_cookies() -> bool {
    matches!(
        std::env::var("AGY_FORCE_SECURE_COOKIE").unwrap_or_default().trim(),
        "1" | "true" | "yes" | "on"
    )
}

async fn api_auth_logout(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(thash) = session_hash_from_headers(&headers) {
        let _ = st.db.revoke_session(&thash);
    }
    let clear = format!("{}=; Path=/; HttpOnly; Max-Age=0", SESSION_COOKIE_NAME);
    let mut resp = Json(json!({"ok": true})).into_response();
    resp.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&clear).unwrap());
    resp
}

async fn api_not_configured() -> impl IntoResponse {
    (StatusCode::NOT_IMPLEMENTED, Json(json!({"detail": "Hardware passkeys/TOTP disabled in local desktop mode"})))
}

async fn api_list_passkeys() -> impl IntoResponse {
    Json(json!({"passkeys": []}))
}

async fn api_ok_true() -> impl IntoResponse {
    Json(json!({"ok": true}))
}

async fn api_push_key() -> impl IntoResponse {
    Json(json!({"publicKey": ""}))
}

async fn api_security_sessions(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Ok((_, thash)) = require_user(&st, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    Json(json!({"sessions": st.db.list_sessions(Some(&thash))})).into_response()
}

async fn api_security_revoke_session(State(st): State<AppState>, headers: HeaderMap, AxumPath(sid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.revoke_session_prefix(&sid);
    Json(json!({"ok": true})).into_response()
}

async fn api_security_revoke_others(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Ok((_, thash)) = require_user(&st, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let _ = st.db.revoke_other_sessions(&thash);
    Json(json!({"ok": true})).into_response()
}

#[derive(Deserialize)]
struct ChangePassReq {
    current_password: String,
    new_password: String,
}

async fn api_security_change_password(State(st): State<AppState>, headers: HeaderMap, Json(req): Json<ChangePassReq>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let saved_hash = st.db.get_setting("auth_password_hash").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
    if !verify_password(&req.current_password, &saved_hash) {
        return (StatusCode::BAD_REQUEST, Json(json!({"detail": "Current password incorrect"}))).into_response();
    }
    if req.new_password.len() < 6 {
        return (StatusCode::BAD_REQUEST, Json(json!({"detail": "Password must be at least 6 characters"}))).into_response();
    }
    let Ok(new_phc) = hash_password(&req.new_password) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let _ = st.db.set_setting("auth_password_hash", &json!(new_phc));
    Json(json!({"ok": true})).into_response()
}

// ---------- Status, Config, Engine & Hardware ----------
fn provider_label_for_type(ptype: &str) -> &'static str {
    match ptype.trim().to_lowercase().as_str() {
        "llama_cpp" => "llama.cpp (llama-server)",
        "ollama" => "Ollama",
        "lm_studio" => "LM Studio",
        "openai_compat" => "OpenAI-Compatible",
        "strata" => "Strata Engine",
        "gemini" => "Google Gemini Cloud",
        _ => "Custom Endpoint",
    }
}

fn provider_presets_json(cfg: &AppConfig) -> Value {
    json!({
        "llama_cpp": {"label": "Built-in llama.cpp", "default_base_url": cfg.llama_base_url(), "default_model": "auto"},
        "ollama": {"label": "Ollama Local", "default_base_url": "http://127.0.0.1:11434/v1", "default_model": "auto"},
        "lm_studio": {"label": "LM Studio", "default_base_url": "http://127.0.0.1:1234/v1", "default_model": "auto"},
        "openai_compat": {"label": "OpenAI-Compatible Server", "default_base_url": "https://api.openai.com/v1", "default_model": "auto"},
    })
}

fn redact_connection(mut conn: Value) -> Value {
    let ptype = conn["type"].as_str().unwrap_or("llama_cpp").to_string();
    let has_key = conn["has_api_key"].as_bool().unwrap_or(false)
        || !conn["api_key"].as_str().unwrap_or("").trim().is_empty();
    if let Some(obj) = conn.as_object_mut() {
        obj.remove("api_key");
        obj.insert("has_api_key".to_string(), json!(has_key));
        obj.entry("label".to_string()).or_insert_with(|| json!(provider_label_for_type(&ptype)));
    }
    conn
}

/// Format a model ID or filesystem path for display without leaking Windows/POSIX paths or `.gguf`.
fn format_display_model_if_path(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let looks_like_file_path = t.contains('\\')
        || t.starts_with('/')
        || (t.len() >= 3 && t.as_bytes()[1] == b':')
        || t.to_lowercase().ends_with(".gguf");
    if looks_like_file_path {
        clean_model_display_name(t)
    } else {
        t.to_string()
    }
}

#[derive(Debug, Clone, Default)]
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
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    let models_url = if trimmed.ends_with("/v1") {
        format!("{}/models", trimmed)
    } else {
        format!("{}/v1/models", root)
    };

    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_millis(timeout_ms)).build() else {
        res.error = Some("HTTP client init failed".to_string());
        return res;
    };

    let send_get = |url: String| {
        let mut r = client.get(&url);
        if !api_key.trim().is_empty() {
            r = r.bearer_auth(api_key.trim());
        }
        r.send()
    };

    // 1. OpenAI-compatible GET /v1/models (or /models)
    match send_get(models_url.clone()).await {
        Ok(resp) => {
            res.http_status = resp.status().as_u16();
            if res.http_status == 401 || res.http_status == 403 {
                res.auth_error = true;
                res.error = Some(format!("Authentication rejected (HTTP {})", res.http_status));
            } else if resp.status().is_success() {
                res.reachable = true;
                if let Ok(v) = resp.json::<Value>().await {
                    let arr_opt = v["data"].as_array().or_else(|| v.as_array());
                    if let Some(arr) = arr_opt {
                        for item in arr {
                            let mid_raw = item["id"]
                                .as_str()
                                .or_else(|| item["model"].as_str())
                                .or_else(|| item["name"].as_str())
                                .unwrap_or("")
                                .trim();
                            if !mid_raw.is_empty() {
                                let clean = format_display_model_if_path(mid_raw);
                                if !clean.is_empty() && !res.models.contains(&clean) {
                                    res.models.push(clean);
                                }
                            }
                            if res.context_native.is_none() {
                                let ctx = item["context_length"]
                                    .as_u64()
                                    .or_else(|| item["max_model_len"].as_u64())
                                    .or_else(|| item["meta"]["n_ctx_train"].as_u64());
                                if ctx.unwrap_or(0) > 0 {
                                    res.context_native = ctx;
                                }
                            }
                        }
                    }
                }
            } else {
                res.error = Some(format!("HTTP {}", res.http_status));
            }
        }
        Err(e) => {
            res.error = Some(e.to_string());
        }
    }

    // Fallback to literal {trimmed}/models if base did not end with /v1 and /v1/models did not succeed
    if !res.reachable && !res.auth_error && !trimmed.ends_with("/v1") {
        let fallback_url = format!("{}/models", trimmed);
        if let Ok(resp) = send_get(fallback_url).await {
            if resp.status().is_success() {
                res.reachable = true;
                res.http_status = resp.status().as_u16();
                res.error = None;
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(arr) = v["data"].as_array() {
                        for item in arr {
                            if let Some(mid) = item["id"].as_str().filter(|s| !s.trim().is_empty()) {
                                let clean = format_display_model_if_path(mid);
                                if !clean.is_empty() && !res.models.contains(&clean) {
                                    res.models.push(clean);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. llama.cpp /props (gives exact n_ctx and model_alias / model_path)
    if !res.auth_error && (ptype == "llama_cpp" || ptype == "auto" || ptype == "openai_compat" || res.models.is_empty()) {
        let props_url = format!("{}/props", root);
        if let Ok(resp) = send_get(props_url).await {
            if resp.status().is_success() {
                res.reachable = true;
                if res.http_status == 0 {
                    res.http_status = 200;
                }
                res.error = None;
                if let Ok(pdata) = resp.json::<Value>().await {
                    let n_ctx = pdata["default_generation_settings"]["n_ctx"]
                        .as_u64()
                        .or_else(|| pdata["n_ctx"].as_u64());
                    if n_ctx.unwrap_or(0) > 0 {
                        res.context_native = n_ctx;
                    }
                    let raw_alias = pdata["model_alias"]
                        .as_str()
                        .or_else(|| pdata["model_path"].as_str())
                        .unwrap_or("");
                    let alias = format_display_model_if_path(raw_alias);
                    if !alias.is_empty() {
                        res.model_alias = alias.clone();
                        if !res.models.contains(&alias) {
                            res.models.insert(0, alias);
                        }
                    }
                }
            }
        }
    }

    // 3. Ollama /api/tags fallback
    if res.models.is_empty() && !res.auth_error {
        let tags_url = format!("{}/api/tags", root);
        if let Ok(resp) = send_get(tags_url).await {
            if resp.status().is_success() {
                res.reachable = true;
                res.http_status = 200;
                res.error = None;
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(arr) = v["models"].as_array() {
                        for item in arr {
                            if let Some(nm) = item["name"].as_str().or_else(|| item["model"].as_str()).filter(|s| !s.is_empty()) {
                                let clean = format_display_model_if_path(nm);
                                if !clean.is_empty() && !res.models.contains(&clean) {
                                    res.models.push(clean);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Health fallback so reachable llama-server without /models response still reports OK
    if !res.reachable && !res.auth_error {
        let health_url = format!("{}/health", root);
        if let Ok(resp) = send_get(health_url).await {
            if resp.status().is_success() {
                res.reachable = true;
                res.http_status = resp.status().as_u16();
                res.error = None;
            }
        }
    }

    res.latency_ms = t0.elapsed().as_millis() as u64;
    res
}

async fn api_status(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cfg = st.cfg.lock().await.clone();
    let local_base = cfg.llama_base_url();
    let eng = st.engine.status().await;
    let hw = HardwareProfile::detect();
    let conn = st.db.get_setting("llm_connection");
    let conn_type = conn.as_ref().and_then(|c| c["type"].as_str()).unwrap_or("llama_cpp").to_string();
    let conn_url = conn.as_ref().and_then(|c| c["base_url"].as_str()).unwrap_or("").trim().to_string();
    let conn_key = conn.as_ref().and_then(|c| c["api_key"].as_str()).unwrap_or("").to_string();
    let conn_model = conn.as_ref().and_then(|c| c["model"].as_str()).unwrap_or("").to_string();

    let is_remote = !conn_url.is_empty()
        && (conn_type != "llama_cpp" || normalize_url_cmp(&conn_url) != normalize_url_cmp(&local_base));
    let target_url = if is_remote { conn_url.as_str() } else { local_base.as_str() };
    let (eff_base, eff_key) = if is_remote {
        (Some(conn_url.as_str()), Some(conn_key.as_str()))
    } else {
        (None, None)
    };

    let probe = probe_server_models_and_meta(target_url, if is_remote { &conn_key } else { "" }, &conn_type, 1500).await;
    let mut models = probe.models;
    if !is_remote && models.is_empty() && (eng.healthy || probe.reachable) && !eng.model_name.is_empty() {
        models.push(eng.model_name.clone());
    }

    let resolved_model = if is_remote {
        let clean_conn_model = format_display_model_if_path(&conn_model);
        if !clean_conn_model.is_empty() && clean_conn_model != "auto" && (models.is_empty() || models.contains(&clean_conn_model)) {
            clean_conn_model
        } else {
            models.first().cloned().unwrap_or_default()
        }
    } else if !models.is_empty() {
        models[0].clone()
    } else if !probe.model_alias.is_empty() {
        probe.model_alias.clone()
    } else if eng.healthy && !eng.model_name.is_empty() {
        eng.model_name.clone()
    } else {
        String::new()
    };
    let caps: ReasoningCapabilities = st.engine.probe_reasoning_capabilities(eff_base, eff_key).await;
    let idle_unload_minutes = st
        .db
        .get_setting("idle_unload_minutes")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .unwrap_or(eng.idle_unload_minutes);
    let ctx_native = probe.context_native.unwrap_or(eng.ctx_size as u64);

    Json(json!({
        "provider_type": conn_type,
        "provider_label": if is_remote { provider_label_for_type(&conn_type) } else { "Built-in llama.cpp (Windows/Desktop)" },
        "desktop_reachable": if is_remote { probe.reachable } else { eng.healthy || probe.reachable || eng.installed },
        "auth_error": probe.auth_error,
        "http_status": if probe.http_status > 0 { probe.http_status } else { 200 },
        "host": cfg.llama_host,
        "port": cfg.llama_port,
        "engine": format!("llama.cpp ({})", eng.backend),
        "model": resolved_model,
        "loaded": if is_remote { probe.reachable } else { eng.healthy || probe.reachable },
        "loading": eng.loading,
        "context_native": ctx_native,
        "gpu": {"name": hw.gpu_name, "vram_gib": hw.gpu_vram_gib, "vendor": hw.gpu_vendor, "rdna35": hw.is_rdna35},
        "base_url": target_url,
        "models": models,
        "reasoning_levels": caps.reasoning_levels,
        "default_reasoning_level": caps.default_reasoning_level,
        "native_reasoning_effort": caps.native_reasoning_effort,
        "supports_wol": false,
        "supports_load": true,
        "idle_unload_minutes": idle_unload_minutes,
        "idle_seconds": eng.idle_seconds,
        "host_exec": true,
        "gemini_configured": false,
        "engine_status": eng,
        "hardware": hw,
    }))
    .into_response()
}

async fn api_config(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cfg = st.cfg.lock().await.clone();
    let ws = cfg.default_workspace.to_string_lossy().to_string();
    let idle_min = st
        .db
        .get_setting("idle_unload_minutes")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .unwrap_or(cfg.engine.idle_unload_minutes);
    let conn = st.db.get_setting("llm_connection").map(redact_connection).unwrap_or_else(|| {
        json!({
            "type": "llama_cpp",
            "label": provider_label_for_type("llama_cpp"),
            "base_url": cfg.llama_base_url(),
            "model": "auto",
            "has_api_key": false,
        })
    });
    let profiles = st.db.get_setting("connection_profiles").unwrap_or_else(|| json!([]));

    Json(json!({
        "config": cfg,
        "connection": conn,
        "profiles": profiles,
        "needs_setup": false,
        "presets": provider_presets_json(&cfg),
        "workspaces": [ws.clone()],
        "default_workspace": ws,
        "host_exec": true,
        "mcp_servers": st.db.list_mcp_servers(),
        "personas": st.db.list_personas(),
        "templates": st.db.list_templates(),
        "idle_unload_minutes": idle_min,
        "gemini_configured": false,
    }))
    .into_response()
}

async fn api_hardware(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(HardwareProfile::detect()).into_response()
}

#[derive(Deserialize)]
struct OptQuery {
    model_gib: Option<f64>,
}

async fn api_optimize(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<OptQuery>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let hw = HardwareProfile::detect();
    let cfg = st.cfg.lock().await;
    Json(recommend_engine_config(&hw, q.model_gib.unwrap_or(19.2), &cfg.engine)).into_response()
}

async fn api_optimize_apply(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<OptQuery>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let hw = HardwareProfile::detect();
    let report = {
        let mut cfg = st.cfg.lock().await;
        let rep = recommend_engine_config(&hw, q.model_gib.unwrap_or(19.2), &cfg.engine);
        cfg.engine = rep.recommended.clone();
        let _ = cfg.save();
        rep
    };
    let _ = st.engine.restart().await;
    Json(report).into_response()
}

async fn api_engine_status(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(st.engine.status().await).into_response()
}

async fn api_engine_config(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut cfg = st.cfg.lock().await;
    let _ = cfg.reload_from_disk();
    Json(json!({"config_path": cfg.config_path(), "engine": cfg.engine, "app": &*cfg})).into_response()
}

async fn api_engine_config_update(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let was_running = st.engine.status().await.running;
    let updated_engine = {
        let mut cfg = st.cfg.lock().await;
        let _ = cfg.reload_from_disk();
        let eng_val = body.get("engine").unwrap_or(&body);
        if let Ok(mut parsed) = serde_json::from_value::<crate::config::EngineConfig>(eng_val.clone()) {
            if parsed.rocm_deps_dir.trim().is_empty() {
                parsed.rocm_deps_dir = cfg.rocm_deps_dir().to_string_lossy().to_string();
            }
            cfg.engine = parsed;
            let _ = cfg.save();
            let _ = st.db.set_setting("idle_unload_minutes", &json!(cfg.engine.idle_unload_minutes));
            cfg.engine.clone()
        } else {
            return (StatusCode::BAD_REQUEST, Json(json!({"detail": "Invalid engine configuration JSON"}))).into_response();
        }
    };
    if was_running {
        let _ = st.engine.restart().await;
    }
    Json(json!({"ok": true, "engine": updated_engine, "restarted": was_running})).into_response()
}

#[derive(Deserialize)]
struct InstallReq {
    backend: Option<String>,
}

async fn api_engine_install(State(st): State<AppState>, headers: HeaderMap, body: Option<Json<InstallReq>>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let backend = body
        .and_then(|b| b.0.backend)
        .filter(|s| s != "auto" && !s.is_empty())
        .unwrap_or_else(|| HardwareProfile::detect().recommended_backend);
    match st.engine.install_latest(&backend).await {
        Ok(p) => Json(json!({"ok": true, "binary_path": p})).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}

async fn api_engine_start(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match st.engine.ensure_loaded().await {
        Ok(_) => Json(json!({"ok": true, "loaded": true})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}

async fn api_engine_stop(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.engine.stop().await;
    Json(json!({"ok": true, "loaded": false})).into_response()
}

async fn api_engine_restart(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match st.engine.restart().await {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}

async fn api_engine_wake(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    st.engine.touch_activity();
    if let Err(e) = st.engine.start().await {
        return Json(json!({"ok": false, "detail": e.to_string()})).into_response();
    }
    Json(json!({"ok": true})).into_response()
}

// ---------- Models ----------
async fn api_models_presets() -> impl IntoResponse {
    Json(json!({"presets": rdna35_presets()}))
}
async fn api_models_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let dir = st.cfg.lock().await.models_dir();
    Json(json!({"models": list_local_models(&dir), "downloads": st.downloader.list().await})).into_response()
}
#[derive(Deserialize)]
struct DownloadReq {
    repo_id: String,
    filename: String,
    hf_token: Option<String>,
}
async fn api_models_download(State(st): State<AppState>, headers: HeaderMap, Json(req): Json<DownloadReq>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let dir = st.cfg.lock().await.models_dir();
    match st.downloader.start_download(dir, req.repo_id, req.filename, req.hf_token).await {
        Ok(p) => Json(json!({"ok": true, "download": p, "download_id": p.id})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}
async fn api_models_downloads(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"downloads": st.downloader.list().await})).into_response()
}
#[derive(Deserialize)]
struct HfSearchQ {
    q: Option<String>,
}
async fn api_models_search(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<HfSearchQ>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let query = q.q.unwrap_or_else(|| "qwen gguf".to_string());
    match crate::models::search_hf_gguf(&query).await {
        Ok(repos) => Json(json!({"repos": repos})).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}
#[derive(Deserialize)]
struct HfRepoQ {
    repo: String,
}
async fn api_models_repo_files(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<HfRepoQ>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match crate::models::list_hf_repo_files(&q.repo).await {
        Ok(files) => Json(json!({"repo": q.repo, "files": files})).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}
#[derive(Deserialize)]
struct SelectModelReq {
    path: String,
    #[serde(default)]
    load: bool,
}
async fn api_models_select(State(st): State<AppState>, headers: HeaderMap, Json(req): Json<SelectModelReq>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    {
        let mut cfg = st.cfg.lock().await;
        let _ = cfg.reload_from_disk();
        cfg.engine.model_path = req.path.clone();
        let _ = cfg.save();
    }
    if req.load {
        let was_running = st.engine.status().await.running;
        let res = if was_running {
            st.engine.restart().await
        } else {
            st.engine.ensure_loaded().await
        };
        if let Err(e) = res {
            return (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string(), "model_path": req.path}))).into_response();
        }
    }
    Json(json!({"ok": true, "model_path": req.path, "loaded": req.load})).into_response()
}

// ---------- Settings & Connections ----------
async fn api_settings_get(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let def_min = st.cfg.lock().await.engine.idle_unload_minutes;
    let idle_unload_minutes = st
        .db
        .get_setting("idle_unload_minutes")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .unwrap_or(def_min);
    Json(json!({"idle_unload_minutes": idle_unload_minutes, "gemini_configured": false})).into_response()
}

async fn api_settings_patch(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(m) = body.get("idle_unload_minutes").and_then(|v| v.as_u64()) {
        let _ = st.db.set_setting("idle_unload_minutes", &json!(m));
        let mut cfg = st.cfg.lock().await;
        cfg.engine.idle_unload_minutes = m as u32;
        let _ = cfg.save();
    }
    let idle_unload_minutes = st
        .db
        .get_setting("idle_unload_minutes")
        .and_then(|v| v.as_u64())
        .unwrap_or(30);
    Json(json!({"idle_unload_minutes": idle_unload_minutes, "gemini_configured": false})).into_response()
}

async fn api_auto_resume_get(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let enabled = st
        .db
        .get_setting("auto_resume")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    Json(json!({"enabled": enabled})).into_response()
}

async fn api_auto_resume_patch(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let enabled = body.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    let _ = st.db.set_setting("auto_resume", &json!(enabled));
    {
        let mut cfg = st.cfg.lock().await;
        cfg.auto_resume = enabled;
        let _ = cfg.save();
    }
    Json(json!({"enabled": enabled})).into_response()
}

async fn api_connection_get(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cfg = st.cfg.lock().await.clone();
    let conn = st
        .db
        .get_setting("llm_connection")
        .map(redact_connection)
        .unwrap_or_else(|| {
            json!({
                "type": "llama_cpp",
                "label": provider_label_for_type("llama_cpp"),
                "base_url": cfg.llama_base_url(),
                "model": "auto",
                "has_api_key": false
            })
        });
    Json(json!({"connection": conn, "presets": provider_presets_json(&cfg)})).into_response()
}

async fn api_connection_put(State(st): State<AppState>, headers: HeaderMap, Json(mut body): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let existing = st.db.get_setting("llm_connection");
    let clear_key = body["clear_api_key"].as_bool().unwrap_or(false);
    let incoming_key = body["api_key"].as_str().unwrap_or("").trim().to_string();
    let resolved_key = if clear_key {
        String::new()
    } else if !incoming_key.is_empty() {
        incoming_key
    } else {
        existing
            .as_ref()
            .and_then(|c| c["api_key"].as_str())
            .unwrap_or("")
            .to_string()
    };
    let ptype = body["type"].as_str().unwrap_or("llama_cpp").to_string();
    if let Some(obj) = body.as_object_mut() {
        obj.remove("clear_api_key");
        obj.insert("api_key".to_string(), json!(resolved_key));
        obj.insert("has_api_key".to_string(), json!(!resolved_key.is_empty()));
        obj.insert("label".to_string(), json!(provider_label_for_type(&ptype)));
    }
    let _ = st.db.set_setting("llm_connection", &body);
    Json(json!({"ok": true, "connection": redact_connection(body)})).into_response()
}

async fn api_connection_test(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cfg = st.cfg.lock().await.clone();
    let ptype = body["type"].as_str().unwrap_or("llama_cpp");
    let base_url = body["base_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| cfg.llama_base_url());
    let clear_key = body["clear_api_key"].as_bool().unwrap_or(false);
    let existing_key = st
        .db
        .get_setting("llm_connection")
        .and_then(|c| c["api_key"].as_str().map(String::from))
        .unwrap_or_default();
    let api_key = if clear_key {
        String::new()
    } else {
        body["api_key"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or(existing_key)
    };
    let probe = probe_server_models_and_meta(&base_url, &api_key, ptype, 5000).await;
    let caps = if probe.reachable {
        st.engine
            .probe_reasoning_capabilities(Some(&base_url), if api_key.is_empty() { None } else { Some(&api_key) })
            .await
    } else {
        ReasoningCapabilities::default()
    };
    Json(json!({
        "ok": probe.reachable && !probe.auth_error,
        "auth_error": probe.auth_error,
        "http_status": probe.http_status,
        "models": probe.models,
        "context_native": probe.context_native,
        "latency_ms": probe.latency_ms,
        "reasoning_levels": caps.reasoning_levels,
        "error": probe.error,
    }))
    .into_response()
}

async fn api_profiles_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let arr: Vec<Value> = st
        .db
        .get_setting("connection_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .map(redact_connection)
        .collect();
    Json(json!({"profiles": arr})).into_response()
}

async fn api_profiles_save(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut profiles = st.db.get_setting("connection_profiles").and_then(|v| v.as_array().cloned()).unwrap_or_default();
    let conn_obj = if body.get("connection").and_then(|v| v.as_object()).is_some() {
        body["connection"].clone()
    } else {
        body.clone()
    };
    let name = body["name"].as_str().unwrap_or("Saved Profile").trim().to_string();
    let existing_key = st
        .db
        .get_setting("llm_connection")
        .and_then(|c| c["api_key"].as_str().map(String::from))
        .unwrap_or_default();
    let clear_key = conn_obj["clear_api_key"].as_bool().unwrap_or(false);
    let incoming_key = conn_obj["api_key"].as_str().unwrap_or("").trim().to_string();
    let api_key = if clear_key {
        String::new()
    } else if !incoming_key.is_empty() {
        incoming_key
    } else {
        existing_key
    };
    let mut entry = conn_obj.as_object().cloned().unwrap_or_default();
    entry.remove("clear_api_key");
    entry.insert("id".to_string(), json!(uuid::Uuid::new_v4().to_string()[..8].to_string()));
    entry.insert("name".to_string(), json!(name));
    entry.insert("api_key".to_string(), json!(api_key));
    entry.insert("has_api_key".to_string(), json!(!api_key.is_empty()));
    let ptype = entry.get("type").and_then(|v| v.as_str()).unwrap_or("llama_cpp").to_string();
    entry.insert("label".to_string(), json!(provider_label_for_type(&ptype)));
    let entry_val = Value::Object(entry);

    profiles.retain(|p| !p["name"].as_str().unwrap_or("").eq_ignore_ascii_case(&name));
    profiles.push(entry_val.clone());
    let _ = st.db.set_setting("connection_profiles", &json!(profiles));
    let redacted: Vec<Value> = profiles.into_iter().map(redact_connection).collect();
    Json(json!({"ok": true, "profile": redact_connection(entry_val), "profiles": redacted})).into_response()
}

async fn api_profiles_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(pid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut profiles = st.db.get_setting("connection_profiles").and_then(|v| v.as_array().cloned()).unwrap_or_default();
    profiles.retain(|p| p["id"].as_str() != Some(&pid));
    let _ = st.db.set_setting("connection_profiles", &json!(profiles));
    let redacted: Vec<Value> = profiles.into_iter().map(redact_connection).collect();
    Json(json!({"ok": true, "profiles": redacted})).into_response()
}

async fn api_profiles_activate(State(st): State<AppState>, headers: HeaderMap, AxumPath(pid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let profiles = st.db.get_setting("connection_profiles").and_then(|v| v.as_array().cloned()).unwrap_or_default();
    if let Some(p) = profiles.into_iter().find(|x| x["id"].as_str() == Some(&pid)) {
        let profile_name = p["name"].as_str().unwrap_or("Profile").to_string();
        let _ = st.db.set_setting("llm_connection", &p);
        return Json(json!({"ok": true, "profile_name": profile_name, "connection": redact_connection(p)})).into_response();
    }
    (StatusCode::NOT_FOUND, Json(json!({"detail": "Profile not found"}))).into_response()
}

// ---------- MCP ----------
async fn api_mcp_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"servers": st.db.list_mcp_servers(), "scan_dirs": []})).into_response()
}
async fn api_mcp_upsert(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match st.db.upsert_mcp_server(&body) {
        Ok(s) => Json(json!({"server": s})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}
async fn api_mcp_toggle(State(st): State<AppState>, headers: HeaderMap, AxumPath(sid): AxumPath<String>, Json(body): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let en = body["enabled"].as_bool().unwrap_or(true);
    let _ = st.db.toggle_mcp_server(&sid, en);
    Json(json!({"ok": true})).into_response()
}
async fn api_mcp_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(sid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.delete_mcp_server(&sid);
    Json(json!({"ok": true})).into_response()
}
async fn api_mcp_import(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut count = 0;
    if let Some(obj) = body.get("mcpServers").or_else(|| body.get("servers")).and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let mut item = v.clone();
            item["name"] = json!(k);
            item["id"] = json!(k);
            let _ = st.db.upsert_mcp_server(&item);
            count += 1;
        }
    }
    Json(json!({"ok": true, "imported": count})).into_response()
}
async fn api_mcp_scan(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"servers": st.db.list_mcp_servers(), "discovered": 0})).into_response()
}

// ---------- Personas, Templates, Artifacts ----------
async fn api_personas_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"personas": st.db.list_personas()})).into_response()
}
async fn api_personas_create(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let name = b["name"].as_str().unwrap_or("Persona");
    let desc = b["description"].as_str().unwrap_or("");
    let sp = b["system_prompt"].as_str().unwrap_or("");
    Json(json!({"persona": st.db.create_persona(name, desc, sp).unwrap_or_default()})).into_response()
}
async fn api_personas_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(pid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.delete_persona(&pid);
    Json(json!({"ok": true})).into_response()
}

async fn api_templates_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"templates": st.db.list_templates()})).into_response()
}
async fn api_templates_create(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let name = b["name"].as_str().unwrap_or("Template");
    let desc = b["description"].as_str().unwrap_or("");
    let prompt = b["prompt"].as_str().unwrap_or("");
    Json(json!({"template": st.db.create_template(name, desc, prompt).unwrap_or_default()})).into_response()
}
async fn api_templates_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(tid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.delete_template(&tid);
    Json(json!({"ok": true})).into_response()
}

#[derive(Deserialize)]
struct ArtifactQuery {
    conversation_id: Option<String>,
}
async fn api_artifacts_list(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<ArtifactQuery>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"artifacts": st.db.list_artifacts(q.conversation_id.as_deref())})).into_response()
}
async fn api_artifacts_create(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cid = b["conversation_id"].as_str().unwrap_or("");
    let title = b["title"].as_str().unwrap_or("Artifact");
    let kind = b["kind"].as_str().unwrap_or("markdown");
    let content = b["content"].as_str().unwrap_or("");
    let lang = b["language"].as_str().unwrap_or("");
    let fpath = b["file_path"].as_str().unwrap_or("");
    let art = st.db.create_artifact(cid, title, kind, content, lang, fpath).unwrap_or_default();
    Json(json!({"artifact": art})).into_response()
}
async fn api_artifacts_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(aid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.delete_artifact(&aid);
    Json(json!({"ok": true})).into_response()
}

// ---------- Shared Skills ----------
async fn api_skills_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let dir = st.cfg.lock().await.shared_skills_dir();
    Json(json!({"directory": dir, "skills": skills::list_skills(&dir)})).into_response()
}
async fn api_skills_upsert(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let dir = st.cfg.lock().await.shared_skills_dir();
    let name = b["name"].as_str().unwrap_or("");
    let desc = b["description"].as_str().unwrap_or("");
    let content = b["content"].as_str().unwrap_or("");
    let enabled = b["enabled"].as_bool().unwrap_or(true);
    match skills::save_skill(&dir, name, desc, content, enabled) {
        Ok(sk) => Json(json!({"skill": sk})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}
async fn api_skills_patch(State(st): State<AppState>, headers: HeaderMap, AxumPath(name): AxumPath<String>, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let dir = st.cfg.lock().await.shared_skills_dir();
    let Some(existing) = skills::get_skill(&dir, &name) else {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Skill not found"}))).into_response();
    };
    let desc = b["description"].as_str().unwrap_or(&existing.description);
    let content = b["content"].as_str().unwrap_or(&existing.content);
    let enabled = b["enabled"].as_bool().unwrap_or(existing.enabled);
    match skills::save_skill(&dir, &existing.name, desc, content, enabled) {
        Ok(sk) => Json(json!({"skill": sk})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}
async fn api_skills_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(name): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let dir = st.cfg.lock().await.shared_skills_dir();
    match skills::delete_skill(&dir, &name) {
        Ok(true) => Json(json!({"ok": true})).into_response(),
        _ => (StatusCode::NOT_FOUND, Json(json!({"detail": "Skill not found"}))).into_response(),
    }
}

// ---------- Uploads & Multi-format File Previews ----------
fn is_office_ext(ext: &str) -> bool {
    matches!(
        ext,
        "docx" | "doc" | "xlsx" | "xls" | "xlsm" | "csv" | "pptx" | "ppt" | "odt" | "ods" | "odp" | "rtf"
    )
}

async fn api_upload_file(State(st): State<AppState>, headers: HeaderMap, mut multipart: Multipart) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let upload_dir = st.cfg.lock().await.uploads_dir();
    let _ = std::fs::create_dir_all(&upload_dir);

    // v2.2.14 (port of agy-local-web v5.3.7): per-upload cap well below the
    // 35MB body limit — the whole upload is buffered in memory, and the size
    // is checked immediately after reading each field so an oversized upload
    // is rejected (and the connection closed by the body limit) instead of
    // accumulating unbounded across fields.
    const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
    while let Ok(Some(field)) = multipart.next_field().await {
        let orig_name = field.file_name().unwrap_or("upload.bin").to_string();
        let ctype = field.content_type().unwrap_or("application/octet-stream").to_string();
        let bytes = match field.bytes().await {
            Ok(b) => b,
            Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({"detail": "Upload stream read failed"}))).into_response(),
        };
        if bytes.len() > MAX_UPLOAD_BYTES {
            return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"detail": "File too large (max 32 MB)"}))).into_response();
        }
        let safe_base: String = Path::new(&orig_name)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file.bin".to_string())
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' })
            .collect();
        let prefix = &uuid::Uuid::new_v4().to_string()[..8];
        let stored_name = format!("{}_{}", prefix, safe_base);
        let dest = upload_dir.join(&stored_name);

        if std::fs::write(&dest, &bytes).is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": "Failed saving file"}))).into_response();
        }

        let ext = Path::new(&safe_base)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif");
        let is_pdf = ext == "pdf";
        let is_office = is_office_ext(&ext);
        let has_nul = bytes.iter().take(4096).any(|&b| b == 0);
        let is_binary = is_image || is_pdf || is_office || has_nul;

        let mut truncated_preview = false;
        let text_preview = if is_pdf || matches!(ext.as_str(), "docx" | "xlsx" | "pptx" | "odt") {
            extract_document_text(&dest, &ext, 30_000)
        } else if is_binary {
            String::new()
        } else if bytes.len() <= 200_000 {
            String::from_utf8_lossy(&bytes).to_string()
        } else {
            truncated_preview = true;
            let head = String::from_utf8_lossy(&bytes[..40_000]);
            let tail = String::from_utf8_lossy(&bytes[bytes.len() - 40_000..]);
            format!(
                "{}\n\n... [Large file: {} bytes saved at {} — use view_file to inspect any section] ...\n\n{}",
                head,
                bytes.len(),
                dest.display(),
                tail
            )
        };

        let file_url = format!("/api/uploads/{}", stored_name);
        return Json(json!({
            "name": orig_name,
            "stored_name": stored_name,
            "ext": ext,
            "path": dest.to_string_lossy(),
            "url": file_url,
            "size": bytes.len(),
            "binary": is_binary,
            "is_image": is_image,
            "is_pdf": is_pdf,
            "is_office": is_office,
            "truncated_preview": truncated_preview,
            "mime_type": ctype,
            "preview_url": if is_image { file_url } else { String::new() },
            "text": text_preview,
        }))
        .into_response();
    }
    // Loop only exits with no file field (the success path returns inside).
    (StatusCode::BAD_REQUEST, Json(json!({"detail": "No file field in multipart upload"}))).into_response()
}

async fn api_preview_upload(State(st): State<AppState>, headers: HeaderMap, AxumPath(fname): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if fname.contains('/') || fname.contains('\\') || fname.contains("..") {
        return (StatusCode::BAD_REQUEST, Json(json!({"detail": "Invalid filename"}))).into_response();
    }
    let dir = st.cfg.lock().await.uploads_dir();
    let p = dir.join(&fname);
    if !p.is_file() {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "File not found"}))).into_response();
    }
    let bytes = std::fs::read(&p).unwrap_or_default();
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif");
    let is_pdf = ext == "pdf";
    let is_office = is_office_ext(&ext);
    let is_binary = is_image || is_pdf || is_office || bytes.iter().take(4096).any(|&b| b == 0);
    let content = if is_pdf || matches!(ext.as_str(), "docx" | "xlsx" | "pptx" | "odt") {
        extract_document_text(&p, &ext, 80_000)
    } else if !is_binary {
        String::from_utf8_lossy(&bytes[..bytes.len().min(120_000)]).to_string()
    } else {
        String::new()
    };
    let re = Regex::new(r"^[0-9a-f]{8}_").unwrap();
    let display_name = re.replace(&fname, "").to_string();
    Json(json!({
        "name": display_name,
        "stored_name": fname,
        "ext": ext,
        "size": bytes.len(),
        "is_image": is_image,
        "is_pdf": is_pdf,
        "is_office": is_office,
        "binary": is_binary,
        "url": format!("/api/uploads/{}", p.file_name().unwrap().to_string_lossy()),
        "content": content,
    }))
    .into_response()
}

async fn api_serve_upload(State(st): State<AppState>, headers: HeaderMap, AxumPath(fname): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if fname.contains('/') || fname.contains('\\') || fname.contains("..") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let dir = st.cfg.lock().await.uploads_dir();
    let p = dir.join(&fname);
    let Ok(data) = std::fs::read(&p) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = mime_guess::from_path(&p).first_or_octet_stream();
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header("X-Content-Type-Options", "nosniff");
    if ext == "pdf" {
        builder = builder
            .header(header::CONTENT_DISPOSITION, format!("inline; filename=\"{}\"", fname))
            .header("X-Frame-Options", "SAMEORIGIN");
    } else if matches!(ext.as_str(), "html" | "htm" | "svg" | "js" | "mjs" | "xml") {
        builder = builder.header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", fname));
    }
    builder.body(Body::from(data)).unwrap()
}

// ---------- Conversations & Chat ----------
#[derive(Deserialize)]
struct ListConvQ {
    q: Option<String>,
}
async fn api_conversations_list(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<ListConvQ>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let list = st.db.list_conversations(q.q.as_deref());
    Json(json!({"conversations": list})).into_response()
}

async fn api_conversations_create(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let def_ws = st.cfg.lock().await.default_workspace.to_string_lossy().to_string();
    let title = b["title"].as_str().unwrap_or("New Conversation");
    let ws = b["workspace"].as_str().filter(|s| !s.is_empty()).unwrap_or(&def_ws);
    let backend = b["backend"].as_str().unwrap_or("primary");
    let model = b["model"].as_str().unwrap_or("auto");
    let pid = b["persona_id"].as_str().unwrap_or("default");
    let rl = b["reasoning_level"].as_str().unwrap_or("");
    // Audit H1 (v2.1.0, ported from agy-local-web v5.1.1): new conversations default
    // to the safe "standard" approval mode; the UI can opt into auto-approve.
    let allow_all_tools = b["allow_all_tools"].as_bool().unwrap_or(false);
    let allow_outside_reads = b["allow_outside_reads"].as_bool().unwrap_or(true);
    let review_file_edits = b["review_file_edits"].as_bool().unwrap_or(false);
    match st.db.create_conversation(title, ws, backend, model, pid, rl, allow_all_tools, allow_outside_reads, review_file_edits) {
        Ok(c) => Json(json!({"conversation": c})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}

#[derive(Deserialize)]
struct GetConvQ {
    limit: Option<usize>,
    before: Option<String>,
}
async fn api_conversation_get(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<GetConvQ>,
) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(conv) = st.db.get_conversation(&cid) else {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Conversation not found"}))).into_response();
    };
    let mut msgs = st.db.get_visible_messages(&cid);
    if let Some(before_id) = q.before.as_deref().filter(|s| !s.is_empty()) {
        if let Some(pos) = msgs.iter().position(|m| m.id == before_id) {
            msgs.truncate(pos);
        }
    }
    let total = msgs.len();
    let lim = q.limit.unwrap_or(50).max(1);
    let has_more = total > lim;
    if total > lim {
        msgs = msgs.into_iter().skip(total - lim).collect();
    }
    Json(json!({
        "conversation": conv,
        "messages": msgs,
        "has_more": has_more,
        "running": st.agent.is_running(&cid).await,
        "gen": st.agent.get_turn_gen(&cid).await,
        "queue": st.agent.get_queue(&cid).await,
        // Audit H1 (v2.1.0): surface pending approvals so a reconnecting client
        // can rebuild the approval dock without waiting for the next SSE event.
        "pending_approvals": st.agent.list_pending_approvals(&cid).await,
    }))
    .into_response()
}

async fn api_conversation_patch(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.update_conversation(
        &cid,
        b["title"].as_str(),
        b["pinned"].as_bool(),
        b["workspace"].as_str(),
        b["model"].as_str(),
        b["backend"].as_str(),
        b["persona_id"].as_str(),
        b["reasoning_level"].as_str(),
        b["allow_all_tools"].as_bool(),
        b["allow_outside_reads"].as_bool(),
        b["review_file_edits"].as_bool(),
    );
    match st.db.get_conversation(&cid) {
        Some(c) => Json(json!({"conversation": c})).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"detail": "Conversation not found"}))).into_response(),
    }
}

async fn api_conversation_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    st.agent.cancel_turn(&cid).await;
    let _ = st.db.delete_conversation(&cid);
    // v2.2.2: drop backup sets that belonged to this conversation.
    let _removed = crate::backups::purge_conversation(&st.db, &cid);
    Json(json!({"ok": true})).into_response()
}

async fn api_conversation_fork(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match st.db.fork_conversation(&cid) {
        Ok(Some(c)) => Json(json!({"conversation": c})).into_response(),
        _ => (StatusCode::NOT_FOUND, Json(json!({"detail": "Conversation not found"}))).into_response(),
    }
}

async fn api_conversation_regenerate(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match st.db.regenerate_prepare(&cid) {
        Ok(Some(prompt)) => Json(json!({"prompt": prompt, "messages": st.db.get_visible_messages(&cid)})).into_response(),
        _ => (StatusCode::BAD_REQUEST, Json(json!({"detail": "No previous user turn to regenerate"}))).into_response(),
    }
}

async fn api_conversation_export(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(c) = st.db.get_conversation(&cid) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let msgs = st.db.get_visible_messages(&cid);
    let mut md = format!("# {}\n\nWorkspace: `{}`\n\n", c.title, c.workspace);
    for m in msgs {
        let heading = if m.role == "user" { "## User" } else { "## Assistant" };
        md.push_str(&format!("{}\n\n{}\n\n", heading, m.content));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/markdown; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}.md\"", cid))
        .body(Body::from(md))
        .unwrap()
}

async fn api_conversation_summary(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if st.db.get_conversation(&cid).is_none() {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Conversation not found"}))).into_response();
    }
    let summary = st.agent.refresh_conversation_summary(&cid, true).await.unwrap_or_default();
    Json(json!({"summary": summary})).into_response()
}

#[derive(Deserialize)]
struct SnippetQ {
    max_chars: Option<usize>,
}
async fn api_conversation_context_snippet(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<SnippetQ>,
) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match st.db.build_conversation_context_snippet(&cid, q.max_chars.unwrap_or(8000).clamp(500, 32000)) {
        Some(snip) => Json(snip).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"detail": "Conversation not found"}))).into_response(),
    }
}

async fn api_resume_note_get(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let note = st.db.get_conversation(&cid).map(|c| c.resume_note).unwrap_or_default();
    Json(json!({"note": note})).into_response()
}
async fn api_resume_note_put(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let note = b["note"].as_str().unwrap_or("");
    let _ = st.db.set_resume_note(&cid, note);
    Json(json!({"ok": true, "note": note})).into_response()
}
async fn api_resume_note_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.set_resume_note(&cid, "");
    Json(json!({"ok": true})).into_response()
}

#[derive(Deserialize)]
struct ChatReq {
    prompt: String,
    #[serde(default)]
    force_compact: bool,
    #[serde(default)]
    context_conversation_ids: Vec<String>,
}

fn sse_stream_for_subscription(
    history: Vec<SseFrame>,
    mut rx: tokio::sync::broadcast::Receiver<SseFrame>,
    already_finished: bool,
) -> impl Stream<Item = Result<Event, Infallible>> {
    async_stream::stream! {
        for frame in history {
            yield Ok(Event::default().event(frame.event).data(frame.data));
        }
        if already_finished {
            return;
        }
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    let is_terminal = matches!(frame.event.as_str(), "done" | "error" | "cancelled");
                    yield Ok(Event::default().event(frame.event).data(frame.data));
                    if is_terminal {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    }
}

async fn api_chat_stream(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Json(req): Json<ChatReq>,
) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if st.db.get_conversation(&cid).is_none() {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Conversation not found"}))).into_response();
    }

    let mut full_prompt = req.prompt.clone();
    if !req.context_conversation_ids.is_empty() {
        let mut ctx_blocks = Vec::new();
        for ref_cid in req.context_conversation_ids.iter().take(5) {
            let rc = ref_cid.trim();
            if rc.is_empty() || rc == cid {
                continue;
            }
            if let Some(snip) = st.db.build_conversation_context_snippet(rc, 6000) {
                if let Some(s) = snip["snippet"].as_str().filter(|s| !s.is_empty()) {
                    ctx_blocks.push(format!(
                        "[REFERENCED CONVERSATION: {}]\n{}\n[/REFERENCED CONVERSATION]",
                        snip["title"].as_str().unwrap_or(rc),
                        s
                    ));
                }
            }
        }
        if !ctx_blocks.is_empty() {
            full_prompt = format!("{}\n\n{}", ctx_blocks.join("\n\n"), full_prompt);
        }
    }

    let Ok((gen, was_queued)) = st.agent.start_or_queue(&cid, &full_prompt, req.force_compact).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if was_queued {
        return Json(json!({"queued": true, "queue": st.agent.get_queue(&cid).await, "gen": gen})).into_response();
    }
    let Some((history, rx, finished)) = st.agent.subscribe_turn(&cid).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    Sse::new(sse_stream_for_subscription(history, rx, finished))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn api_reconnect_stream(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some((history, rx, finished)) = st.agent.subscribe_turn(&cid).await else {
        let done_stream = async_stream::stream! {
            yield Ok::<Event, Infallible>(Event::default().event("done").data("{}"));
        };
        return Sse::new(done_stream).into_response();
    };
    Sse::new(sse_stream_for_subscription(history, rx, finished))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn api_conversation_context(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(st.agent.context_usage(&cid).await).into_response()
}

async fn api_chat_cancel(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cancelled = st.agent.cancel_turn(&cid).await;
    Json(json!({"ok": true, "cancelled": cancelled})).into_response()
}

async fn api_chat_clear_queue(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    st.agent.clear_queue(&cid).await;
    Json(json!({"ok": true})).into_response()
}

async fn api_approvals_list(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // Audit H1 (v2.1.0): real pending-approval listing for the approval dock.
    Json(json!({
        "pending": st.agent.list_pending_approvals(&cid).await,
        "running": st.agent.is_running(&cid).await,
    }))
    .into_response()
}

async fn api_approvals_resolve(State(st): State<AppState>, headers: HeaderMap, AxumPath(aid): AxumPath<String>, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // Accept both {approved} and {allow} bodies (web parity).
    let approved = b["approved"]
        .as_bool()
        .or_else(|| b["allow"].as_bool())
        .unwrap_or(false);
    let ok = st.agent.resolve_approval(&aid, approved).await;
    if !ok {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Approval not found or already resolved"}))).into_response();
    }
    Json(json!({"ok": true, "approval_id": aid, "approved": approved})).into_response()
}

async fn api_full_tool_output(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath((mid, tid)): AxumPath<(String, String)>,
) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(msg) = st.db.get_message(&mid) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(arr) = msg.tools.as_array() {
        if let Some(t) = arr.iter().find(|t| t["id"].as_str() == Some(&tid)) {
            return Json(t.clone()).into_response();
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

// ---------- Subagents & Workflows ----------
async fn api_subagent_settings_get(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let settings = st.db.get_setting("subagent_settings").unwrap_or_else(|| json!({"max_concurrent": 4, "default_role": "researcher"}));
    Json(settings).into_response()
}
async fn api_subagent_settings_put(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.set_setting("subagent_settings", &b);
    Json(b).into_response()
}
#[derive(Deserialize)]
struct SubQ {
    parent: Option<String>,
}
async fn api_subagents_list(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<SubQ>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"runs": st.db.subagent_run_list(q.parent.as_deref())})).into_response()
}
async fn api_subagent_launch(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let title = b["title"].as_str().unwrap_or("Subagent");
    let role = b["role"].as_str().unwrap_or("researcher");
    let prompt = b["prompt"].as_str().unwrap_or("");
    match st.agent.launch_subagent(&cid, title, role, prompt, "").await {
        Ok(run) => Json(json!({"run": run})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}
async fn api_subagent_batch(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let batch_id = uuid::Uuid::new_v4().to_string()[..10].to_string();
    let mut runs = Vec::new();
    if let Some(arr) = b["tasks"].as_array() {
        for item in arr {
            let title = item["title"].as_str().unwrap_or("Worker");
            let role = item["role"].as_str().unwrap_or("researcher");
            let prompt = item["prompt"].as_str().unwrap_or("");
            if let Ok(r) = st.agent.launch_subagent(&cid, title, role, prompt, &batch_id).await {
                runs.push(r);
            }
        }
    }
    Json(json!({"batch_id": batch_id, "runs": runs})).into_response()
}
async fn api_subagent_batches(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"batches": []})).into_response()
}
async fn api_subagent_batch_get(State(st): State<AppState>, headers: HeaderMap, AxumPath(bid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let runs: Vec<Value> = st
        .db
        .subagent_run_list(None)
        .into_iter()
        .filter(|r| r["batch_id"].as_str() == Some(&bid))
        .collect();
    Json(json!({"batch_id": bid, "runs": runs})).into_response()
}
async fn api_subagent_get(State(st): State<AppState>, headers: HeaderMap, AxumPath(rid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match st.db.subagent_run_get(&rid) {
        Some(r) => Json(json!({"run": r})).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
async fn api_subagent_steer(State(st): State<AppState>, headers: HeaderMap, AxumPath(rid): AxumPath<String>, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(run) = st.db.subagent_run_get(&rid) {
        if let Some(child_cid) = run["child_conversation_id"].as_str() {
            let msg = b["message"].as_str().or_else(|| b["prompt"].as_str()).unwrap_or("");
            let _ = st.agent.start_or_queue(child_cid, msg, false).await;
            return Json(json!({"ok": true})).into_response();
        }
    }
    StatusCode::NOT_FOUND.into_response()
}
async fn api_subagent_retry(State(st): State<AppState>, headers: HeaderMap, AxumPath(rid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(run) = st.db.subagent_run_get(&rid) {
        let parent = run["parent_conversation_id"].as_str().unwrap_or("");
        let title = run["title"].as_str().unwrap_or("Retry");
        let role = run["role"].as_str().unwrap_or("researcher");
        let prompt = run["prompt"].as_str().unwrap_or("");
        if let Ok(r) = st.agent.launch_subagent(parent, title, role, prompt, "").await {
            return Json(json!({"run": r})).into_response();
        }
    }
    StatusCode::NOT_FOUND.into_response()
}
async fn api_subagent_cancel(State(st): State<AppState>, headers: HeaderMap, AxumPath(rid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(run) = st.db.subagent_run_get(&rid) {
        if let Some(child_cid) = run["child_conversation_id"].as_str() {
            st.agent.cancel_turn(child_cid).await;
        }
        let _ = st.db.subagent_run_finish(&rid, "cancelled", "", "Cancelled");
    }
    Json(json!({"ok": true})).into_response()
}
async fn api_subagent_synthesize(State(st): State<AppState>, headers: HeaderMap, AxumPath(rid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(run) = st.db.subagent_run_get(&rid) {
        let parent = run["parent_conversation_id"].as_str().unwrap_or("");
        let txt = run["result"].as_str().unwrap_or("");
        if !parent.is_empty() && !txt.is_empty() {
            let prompt = format!("[Subagent result — {}]\n\n{}", run["title"].as_str().unwrap_or(&rid), txt);
            let _ = st.agent.start_or_queue(parent, &prompt, false).await;
            return Json(json!({"ok": true})).into_response();
        }
    }
    StatusCode::BAD_REQUEST.into_response()
}

async fn api_workflow_start(State(st): State<AppState>, headers: HeaderMap, AxumPath(cid): AxumPath<String>, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let title = b["title"].as_str().unwrap_or("Workflow");
    let steps = b["steps"].as_array().cloned().unwrap_or_default();
    let wf = st.db.workflow_create(&cid, title, &steps).unwrap_or_default();
    Json(json!({"workflow": wf})).into_response()
}
async fn api_workflows_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"workflows": st.db.workflow_list()})).into_response()
}
async fn api_workflow_get(State(st): State<AppState>, headers: HeaderMap, AxumPath(wid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(wf) = st.db.workflow_list().into_iter().find(|w| w["id"].as_str() == Some(&wid)) {
        return Json(json!({"workflow": wf})).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}
async fn api_wf_templates_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"templates": st.db.wf_template_list()})).into_response()
}
async fn api_wf_templates_create(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let name = b["name"].as_str().unwrap_or("Template");
    let desc = b["description"].as_str().unwrap_or("");
    let steps = b.get("steps").cloned().unwrap_or_else(|| json!([]));
    Json(json!({"template": st.db.wf_template_create(name, desc, &steps).unwrap_or_default()})).into_response()
}
async fn api_wf_template_get(State(st): State<AppState>, headers: HeaderMap, AxumPath(tid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(t) = st.db.wf_template_list().into_iter().find(|x| x["id"].as_str() == Some(&tid)) {
        return Json(json!({"template": t})).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}
async fn api_wf_template_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(tid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.wf_template_delete(&tid);
    Json(json!({"ok": true})).into_response()
}
async fn api_wf_template_launch(State(st): State<AppState>, headers: HeaderMap, AxumPath(tid): AxumPath<String>, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cid = b["conversation_id"].as_str().unwrap_or("");
    let Some(tpl) = st.db.wf_template_list().into_iter().find(|x| x["id"].as_str() == Some(&tid)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let steps = tpl["steps"].as_array().cloned().unwrap_or_default();
    let wf = st.db.workflow_create(cid, tpl["name"].as_str().unwrap_or("Workflow"), &steps).unwrap_or_default();
    Json(json!({"ok": true, "workflow": wf})).into_response()
}

// ---------- Automations & Cron Scheduler ----------
fn match_cron_field(expr: &str, val: u32, min: u32, max: u32) -> Result<bool> {
    for part in expr.split(',') {
        let p = part.trim();
        if p == "*" {
            return Ok(true);
        }
        if let Some(step_s) = p.strip_prefix("*/") {
            let step: u32 = step_s.parse()?;
            if step == 0 {
                anyhow::bail!("zero cron step");
            }
            if (val - min) % step == 0 {
                return Ok(true);
            }
            continue;
        }
        if let Some((a_s, b_s)) = p.split_once('-') {
            let a: u32 = a_s.parse()?;
            let b: u32 = b_s.parse()?;
            if val >= a && val <= b && a >= min && b <= max {
                return Ok(true);
            }
            continue;
        }
        let n: u32 = p.parse()?;
        if n == val {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn compute_next_cron_run(cron_expr: &str) -> Result<f64> {
    let fields: Vec<&str> = cron_expr.split_whitespace().collect();
    if fields.len() != 5 {
        anyhow::bail!("Cron expression must have 5 fields (min hour dom mon dow)");
    }
    let now = Local::now() + chrono::Duration::minutes(1);
    for i in 0..(60 * 24 * 31) {
        let cand = now + chrono::Duration::minutes(i);
        let m_ok = match_cron_field(fields[0], cand.minute(), 0, 59)?;
        let h_ok = match_cron_field(fields[1], cand.hour(), 0, 23)?;
        let d_ok = match_cron_field(fields[2], cand.day(), 1, 31)?;
        let mo_ok = match_cron_field(fields[3], cand.month(), 1, 12)?;
        let dow_ok = match_cron_field(fields[4], cand.weekday().num_days_from_sunday(), 0, 7)?;
        if m_ok && h_ok && d_ok && mo_ok && dow_ok {
            return Ok(cand.timestamp() as f64);
        }
    }
    Ok(epoch_now() + 3600.0)
}

async fn api_schedules_list(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"schedules": st.db.list_schedules()})).into_response()
}
async fn api_automations_get(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let schedules = st.db.list_schedules();
    let runs = st.db.list_schedule_runs(None, 100);
    let enabled_schedules = schedules.iter().filter(|s| s["enabled"].as_bool().unwrap_or(false)).count();
    let total_schedules = schedules.len();
    let enriched: Vec<Value> = schedules
        .into_iter()
        .map(|mut s| {
            let sid = s["id"].as_str().unwrap_or("").to_string();
            let s_runs: Vec<Value> = runs.iter().filter(|r| r["schedule_id"].as_str() == Some(&sid)).cloned().collect();
            s["run_count"] = json!(s_runs.len());
            s["runs"] = json!(s_runs);
            s
        })
        .collect();
    Json(json!({
        "schedules": enriched,
        "runs": runs,
        "summary": {
            "total_schedules": total_schedules,
            "enabled_schedules": enabled_schedules,
        }
    }))
    .into_response()
}
async fn api_automation_runs_get(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"runs": st.db.list_schedule_runs(None, 100)})).into_response()
}
async fn api_schedules_create(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cron = b["cron_expr"].as_str().unwrap_or("0 * * * *");
    let nxt = match compute_next_cron_run(cron) {
        Ok(t) => t,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    };
    let name = b["name"].as_str().unwrap_or("Schedule");
    let prompt = b["prompt"].as_str().unwrap_or("");
    let ws = b["workspace"].as_str().unwrap_or("");
    let backend = b["backend"].as_str().unwrap_or("primary");
    let pid = b["persona_id"].as_str().unwrap_or("default");
    let enabled = b["enabled"].as_bool().unwrap_or(true);
    let steps = b.get("steps").cloned().unwrap_or_else(|| json!([]));
    match st.db.create_schedule(name, cron, prompt, ws, backend, pid, enabled, nxt, &steps) {
        Ok(s) => Json(json!({"schedule": s})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))).into_response(),
    }
}
async fn api_schedules_patch(State(st): State<AppState>, headers: HeaderMap, AxumPath(sid): AxumPath<String>, Json(mut b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(c) = b.get("cron_expr").and_then(|v| v.as_str()) {
        if let Ok(nxt) = compute_next_cron_run(c) {
            b["next_run_at"] = json!(nxt);
        }
    }
    match st.db.update_schedule(&sid, &b) {
        Ok(Some(s)) => Json(json!({"schedule": s})).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
async fn api_schedules_delete(State(st): State<AppState>, headers: HeaderMap, AxumPath(sid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let _ = st.db.delete_schedule(&sid);
    Json(json!({"ok": true})).into_response()
}
async fn api_schedules_run_now(State(st): State<AppState>, headers: HeaderMap, AxumPath(sid): AxumPath<String>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(sched) = st.db.get_schedule(&sid) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let st_c = st.clone();
    tokio::spawn(async move {
        execute_schedule(&st_c, &sched).await;
    });
    Json(json!({"ok": true, "started": sid})).into_response()
}

// ---------- Workspace Files, Git, Logs, Ops & Terminal ----------
#[derive(Deserialize)]
struct PathQ {
    path: Option<String>,
}
// Audit M1 fix (v2.1.0, ported from agy-local-web v5.1.1): /api/files* used to
// accept arbitrary absolute paths (api_files_read passed allow_outside=true),
// giving any stolen session unrestricted filesystem read. These endpoints are
// now confined to the default workspace + shared-skills dir, canonicalized to
// block symlink escapes. Operators who deliberately want the old unrestricted
// behavior can opt in with AGY_FILES_UNRESTRICTED=1.
fn files_unrestricted() -> bool {
    matches!(
        std::env::var("AGY_FILES_UNRESTRICTED").unwrap_or_default().trim(),
        "1" | "true" | "yes" | "on"
    )
}

fn confine_files_path(cfg: &AppConfig, raw: &str, for_write: bool) -> Result<PathBuf, (StatusCode, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Path is required".to_string()));
    }
    let p = if trimmed.starts_with('~') {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        PathBuf::from(home).join(trimmed.trim_start_matches("~/").trim_start_matches('~'))
    } else {
        PathBuf::from(trimmed)
    };
    let p = if p.is_absolute() {
        p
    } else {
        cfg.default_workspace.join(p)
    };

    let mut allowed: Vec<PathBuf> = Vec::new();
    if let Ok(c) = std::fs::canonicalize(&cfg.default_workspace) {
        allowed.push(c);
    }
    if let Ok(c) = std::fs::canonicalize(cfg.shared_skills_dir()) {
        allowed.push(c);
    }
    let resolved = if p.exists() {
        std::fs::canonicalize(&p).unwrap_or(p)
    } else if let Some(parent) = p.parent() {
        match std::fs::canonicalize(parent) {
            Ok(canon_parent) => canon_parent.join(p.file_name().unwrap_or_default()),
            Err(_) => p,
        }
    } else {
        p
    };
    if !allowed.iter().any(|root| resolved.starts_with(root)) {
        let detail = if for_write {
            format!("Refusing to write outside the configured workspaces: {}", resolved.display())
        } else {
            format!("Refusing to read outside the configured workspaces: {}", resolved.display())
        };
        return Err((StatusCode::FORBIDDEN, detail));
    }
    Ok(resolved)
}

fn files_confine(cfg: &AppConfig, raw: &str, for_write: bool) -> Result<PathBuf, (StatusCode, String)> {
    if files_unrestricted() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "Path is required".to_string()));
        }
        return Ok(PathBuf::from(trimmed));
    }
    confine_files_path(cfg, raw, for_write)
}

async fn api_files_list(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<PathQ>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let ws = st.cfg.lock().await.default_workspace.clone();
    let target = match q.path.as_deref().filter(|s| !s.is_empty()) {
        Some(p) => match files_confine(&*st.cfg.lock().await, p, false) {
            Ok(cp) => cp,
            Err((code, detail)) => {
                return (code, Json(json!({"detail": detail}))).into_response();
            }
        },
        None => ws.clone(),
    };
    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&target) {
        for ent in rd.flatten().take(300) {
            let meta = ent.metadata().ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            entries.push(json!({
                "name": ent.file_name().to_string_lossy(),
                "path": ent.path().to_string_lossy(),
                "is_dir": is_dir,
                "size": size,
            }));
        }
    }
    entries.sort_by(|a, b| {
        let da = a["is_dir"].as_bool().unwrap_or(false);
        let db = b["is_dir"].as_bool().unwrap_or(false);
        db.cmp(&da).then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    Json(json!({"path": target.to_string_lossy(), "entries": entries})).into_response()
}

#[derive(Deserialize)]
struct FileReadQ {
    path: String,
    offset_line: Option<usize>,
    limit_lines: Option<usize>,
}
async fn api_files_read(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<FileReadQ>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let confined = match files_confine(&*st.cfg.lock().await, &q.path, false) {
        Ok(cp) => cp,
        Err((code, detail)) => {
            return (code, Json(json!({"detail": detail}))).into_response();
        }
    };
    let p = confined;
    if !p.is_file() {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "File not found"}))).into_response();
    }
    let bytes = std::fs::read(&p).unwrap_or_default();
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif");
    let is_pdf = ext == "pdf";
    let is_office = is_office_ext(&ext);
    let is_binary = is_image || is_pdf || is_office || bytes.iter().take(4096).any(|&b| b == 0);

    let full_text = if is_pdf || matches!(ext.as_str(), "docx" | "xlsx" | "pptx" | "odt") {
        extract_document_text(&p, &ext, 120_000)
    } else if !is_binary {
        String::from_utf8_lossy(&bytes).to_string()
    } else {
        String::new()
    };
    let all_lines: Vec<&str> = full_text.lines().collect();
    let total_lines = all_lines.len();
    let offset = q.offset_line.unwrap_or(1).max(1);
    let limit = q.limit_lines.unwrap_or(400).clamp(1, 2000);
    let start_idx = (offset - 1).min(total_lines);
    let end_idx = (start_idx + limit).min(total_lines);
    let slice_text = all_lines[start_idx..end_idx].join("\n");
    Json(json!({
        "name": p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
        "path": p.to_string_lossy(),
        "ext": ext,
        "size": bytes.len(),
        "is_image": is_image,
        "is_pdf": is_pdf,
        "is_office": is_office,
        "binary": is_binary,
        "content": slice_text,
        "offset_line": offset,
        "end_line": end_idx,
        "total_lines": total_lines,
        "has_more": end_idx < total_lines,
    }))
    .into_response()
}

async fn api_files_write(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let raw = b["path"].as_str().unwrap_or("");
    let content = b["content"].as_str().unwrap_or("");
    let confined = match files_confine(&*st.cfg.lock().await, raw, true) {
        Ok(cp) => cp,
        Err((code, detail)) => {
            return (code, Json(json!({"detail": detail}))).into_response();
        }
    };
    let p = confined;
    if let Err(e) = std::fs::write(&p, content) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))).into_response();
    }
    Json(json!({"ok": true, "path": p.to_string_lossy()})).into_response()
}

async fn api_git_diff(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<PathQ>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let def_ws = st.cfg.lock().await.default_workspace.clone();
    let cwd = q
        .path
        .as_deref()
        .filter(|s| Path::new(s).is_dir())
        .map(PathBuf::from)
        .unwrap_or(def_ws);
    #[allow(unused_mut)]
    let mut chk_cmd = tokio::process::Command::new("git");
    chk_cmd.args(["rev-parse", "--is-inside-work-tree"]).current_dir(&cwd);
    #[cfg(windows)]
    chk_cmd.creation_flags(0x0800_0000);
    let check = chk_cmd.output().await;
    let Ok(chk) = check else {
        return Json(json!({"is_git_repo": false, "path": cwd, "status": "", "diff": ""})).into_response();
    };
    if !chk.status.success() {
        return Json(json!({"is_git_repo": false, "path": cwd, "status": "", "diff": ""})).into_response();
    }
    #[allow(unused_mut)]
    let mut st_cmd = tokio::process::Command::new("git");
    st_cmd.args(["status", "--short"]).current_dir(&cwd);
    #[cfg(windows)]
    st_cmd.creation_flags(0x0800_0000);
    let st_out = st_cmd.output().await;

    #[allow(unused_mut)]
    let mut df_cmd = tokio::process::Command::new("git");
    df_cmd.args(["diff", "HEAD"]).current_dir(&cwd);
    #[cfg(windows)]
    df_cmd.creation_flags(0x0800_0000);
    let df_out = df_cmd.output().await;
    let status_s = st_out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    let diff_s = df_out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    Json(json!({"is_git_repo": true, "path": cwd, "status": status_s, "diff": diff_s})).into_response()
}

async fn api_logs_sources(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let logs_dir = st.cfg.lock().await.logs_dir();
    let mut sources = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&logs_dir) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.ends_with(".log") {
                sources.push(json!({"id": format!("file:{}", name), "label": ent.path().to_string_lossy(), "kind": "file"}));
            }
        }
    }
    Json(json!({"sources": sources})).into_response()
}

#[derive(Deserialize)]
struct LogStreamQ {
    source: String,
    tail: Option<usize>,
}

/// v2.2.14 (ported from agy-local-web v5.3.7 log-stream path confinement):
/// reject traversal-ish names, canonicalize, and verify containment inside
/// the configured log directory (symlink escapes are caught by starts_with).
pub fn confine_log_path(log_dir: &Path, raw: &str) -> Result<PathBuf, ()> {
    let name = raw.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(());
    }
    let dir_canon = std::fs::canonicalize(log_dir).map_err(|_| ())?;
    let resolved = std::fs::canonicalize(dir_canon.join(name)).map_err(|_| ())?;
    if !resolved.starts_with(&dir_canon) || !resolved.is_file() {
        return Err(());
    }
    Ok(resolved)
}

async fn api_logs_stream(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<LogStreamQ>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let fname = q.source.strip_prefix("file:").unwrap_or(&q.source).to_string();
    if fname.contains('/') || fname.contains('\\') || fname.contains("..") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let log_dir = st.cfg.lock().await.logs_dir();
    // v2.2.14 (ported from agy-local-web v5.3.7): canonicalize and verify
    // containment — Windows drive-relative names like "C:foo" slip past a
    // plain substring check and can escape the log directory via join().
    let log_path = match confine_log_path(&log_dir, &fname) {
        Ok(p) => p,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let tail_n = q.tail.unwrap_or(100);
    let content = std::fs::read_to_string(&log_path).unwrap_or_default();
    let lines: Vec<String> = content.lines().rev().take(tail_n).map(String::from).collect::<Vec<_>>().into_iter().rev().collect();
    let stream = async_stream::stream! {
        for ln in lines {
            yield Ok::<Event, Infallible>(Event::default().event("line").data(json!({"line": ln}).to_string()));
        }
        yield Ok::<Event, Infallible>(Event::default().event("done").data("{}"));
    };
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

async fn api_docker_containers() -> impl IntoResponse {
    Json(json!({"containers": []}))
}
async fn api_docker_restart() -> impl IntoResponse {
    Json(json!({"ok": false, "detail": "Docker runtime not applicable in standalone desktop app"}))
}

async fn api_ops_summary(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut sys = System::new_all();
    sys.refresh_all();
    let total_gb = ((sys.total_memory() as f64 / (1024.0 * 1024.0 * 1024.0)) * 10.0).round() / 10.0;
    let used_gb = ((sys.used_memory() as f64 / (1024.0 * 1024.0 * 1024.0)) * 10.0).round() / 10.0;
    let avg = System::load_average();
    let disks_list: Vec<Value> = sysinfo::Disks::new_with_refreshed_list()
        .iter()
        .take(6)
        .map(|d| {
            let tot = d.total_space() as f64 / (1024.0 * 1024.0 * 1024.0);
            let avail = d.available_space() as f64 / (1024.0 * 1024.0 * 1024.0);
            let used = (tot - avail).max(0.0);
            let pct = if tot > 0.0 { ((used / tot) * 100.0).round() } else { 0.0 };
            json!({
                "path": d.mount_point().to_string_lossy(),
                "used_gb": (used * 10.0).round() / 10.0,
                "total_gb": (tot * 10.0).round() / 10.0,
                "pct": pct,
            })
        })
        .collect();
    let eng = st.engine.status().await;
    Json(json!({
        "hostname": System::host_name().unwrap_or_else(|| "Windows Desktop".to_string()),
        "os": std::env::consts::OS,
        "load": [
            (avg.one * 100.0).round() / 100.0,
            (avg.five * 100.0).round() / 100.0,
            (avg.fifteen * 100.0).round() / 100.0,
        ],
        "ram": {"used_gb": used_gb, "total_gb": total_gb},
        "disks": disks_list,
        "scripts": [],
        "fail2ban": [],
        "memory": {"total_mb": sys.total_memory() / (1024 * 1024), "used_mb": sys.used_memory() / (1024 * 1024)},
        "engine": eng,
        "uptime_seconds": System::uptime(),
    }))
    .into_response()
}

/// v2.2.2 (ported from agy-local-web v5.1.4): status of the agent file-tool
/// backup sets (undo trail) kept under <data dir>/file_backups/.
async fn api_file_backup_status(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(crate::backups::backup_status(&st.db)).into_response()
}

/// v2.2.2: manual sweep — prune confirmed + expired backup sets now.
async fn api_file_backup_sweep(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let removed = tokio::task::spawn_blocking({
        let db = st.db.clone();
        move || crate::backups::sweep_backups(&db)
    })
    .await
    .unwrap_or(0);
    Json(json!({"ok": true, "removed_sets": removed})).into_response()
}

async fn api_backup_export(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cfg = st.cfg.lock().await.clone();
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        if let Ok(cfg_bytes) = std::fs::read(cfg.config_path()) {
            let _ = zip.start_file("config.json", opts);
            let _ = zip.write_all(&cfg_bytes);
        }
        if let Ok(db_bytes) = std::fs::read(cfg.db_path()) {
            let _ = zip.start_file("agy_local.db", opts);
            let _ = zip.write_all(&db_bytes);
        }
        let _ = zip.finish();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_DISPOSITION, "attachment; filename=\"agy-local-backup.zip\"")
        .body(Body::from(buf.into_inner()))
        .unwrap()
}

async fn api_terminal_run(State(st): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cmd = b["command"].as_str().unwrap_or("");
    let def_ws = st.cfg.lock().await.default_workspace.clone();
    let cwd = b["cwd"].as_str().filter(|s| Path::new(s).is_dir()).map(PathBuf::from).unwrap_or(def_ws);
    match crate::tools::run_shell_command(cmd, &cwd).await {
        Ok(out) => Json(json!({"ok": true, "output": out})).into_response(),
        Err(e) => Json(json!({"ok": false, "output": e})).into_response(),
    }
}

async fn api_terminal_ws(
    State(st): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if require_user(&st, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let def_ws = st.cfg.lock().await.default_workspace.clone();
    ws.on_upgrade(move |socket| handle_terminal_ws(socket, def_ws))
}

async fn handle_terminal_ws(mut socket: WebSocket, cwd: PathBuf) {
    #[allow(unused_mut)]
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd.exe");
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    } else {
        let mut c = tokio::process::Command::new("/bin/bash");
        c.arg("-i");
        c
    };
    let Ok(mut child) = cmd
        .current_dir(&cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    else {
        return;
    };
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let (tx_out, mut rx_out) = tokio::sync::mpsc::channel::<String>(64);
    if let Some(out) = stdout {
        tokio::spawn(async move {
            let mut reader = BufReader::new(out).lines();
            while let Ok(Some(ln)) = reader.next_line().await {
                if tx_out.send(format!("{}\r\n", ln)).await.is_err() {
                    break;
                }
            }
        });
    }
    loop {
        tokio::select! {
            Some(line) = rx_out.recv() => {
                if socket.send(WsMessage::Text(line)).await.is_err() {
                    break;
                }
            }
            Some(Ok(msg)) = socket.recv() => {
                if let WsMessage::Text(txt) = msg {
                    if let Some(ref mut si) = stdin {
                        let _ = si.write_all(txt.as_bytes()).await;
                    }
                } else if matches!(msg, WsMessage::Close(_)) {
                    break;
                }
            }
            else => break,
        }
    }
    let _ = child.kill().await;
}
