//! Subagent orchestration, settings, batch lifecycle, steering, retry, and synthesis routes.

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use super::common::{api_err, ApiErr, AuthSession};
use super::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/subagents/settings",
            get(api_subagent_settings_get).put(api_subagent_settings_put),
        )
        .route("/api/subagents", get(api_subagents_list))
        .route("/api/subagents/active", get(api_subagents_active))
        .route(
            "/api/conversations/{cid}/subagents",
            post(api_subagent_launch),
        )
        .route(
            "/api/conversations/{cid}/subagents/batch",
            post(api_subagent_batch),
        )
        .route("/api/subagents/batches", get(api_subagent_batches))
        .route("/api/subagents/batches/{bid}", get(api_subagent_batch_get))
        .route(
            "/api/subagents/batches/{bid}/cancel",
            post(api_subagent_batch_cancel),
        )
        .route(
            "/api/subagents/batches/{bid}/retry-failed",
            post(api_subagent_batch_retry_failed),
        )
        .route("/api/subagents/{rid}", get(api_subagent_get))
        .route("/api/subagents/{rid}/steer", post(api_subagent_steer))
        .route("/api/subagents/{rid}/retry", post(api_subagent_retry))
        .route("/api/subagents/{rid}/cancel", post(api_subagent_cancel))
        .route(
            "/api/subagents/{rid}/synthesize",
            post(api_subagent_synthesize),
        )
}

async fn api_subagent_settings_get(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let saved = st.db.get_setting("subagent_settings").unwrap_or_else(|| json!({}));
    let default_role = saved["default_role"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("researcher")
        .to_string();
    let max_p = st.agent.subagents_max_parallel();
    Json(json!({
        "enabled": st.agent.subagents_enabled(),
        "native_subagents_enabled": st.agent.native_subagents_enabled(),
        "orchestrator_only": st.agent.orchestrator_only_enabled(),
        "max_parallel": max_p,
        "max_concurrent": max_p,
        "default_role": default_role,
    }))
}

async fn api_subagent_settings_put(
    auth: AuthSession,
    State(st): State<AppState>,
    Json(b): Json<Value>,
) -> Json<Value> {
    if let Some(en) = b.get("enabled").and_then(|v| v.as_bool()) {
        if let Err(e) = st.db.set_setting("subagents_enabled", &json!(en)) {
            tracing::warn!("subagent settings: failed to persist subagents_enabled: {e}");
        }
    }
    if let Some(native_en) = b
        .get("native_subagents_enabled")
        .and_then(|v| v.as_bool())
    {
        if let Err(e) = st.db.set_setting("native_subagents_enabled", &json!(native_en)) {
            tracing::warn!("subagent settings: failed to persist native_subagents_enabled: {e}");
        }
    }
    if let Some(orch) = b.get("orchestrator_only").and_then(|v| v.as_bool()) {
        if let Err(e) = st.db.set_setting("subagents_orchestrator_only", &json!(orch)) {
            tracing::warn!("subagent settings: failed to persist subagents_orchestrator_only: {e}");
        }
    }
    if let Some(mp) = b
        .get("max_parallel")
        .or_else(|| b.get("max_concurrent"))
        .and_then(|v| v.as_u64())
    {
        let clamped = mp.clamp(1, 16);
        if let Err(e) = st.db.set_setting("subagents_max_parallel", &json!(clamped)) {
            tracing::warn!("subagent settings: failed to persist subagents_max_parallel: {e}");
        }
    }
    if let Err(e) = st.db.set_setting("subagent_settings", &b) {
        tracing::warn!("subagent settings: failed to persist raw settings blob: {e}");
    }
    api_subagent_settings_get(auth, State(st)).await
}

#[derive(Deserialize)]
struct SubQ {
    parent: Option<String>,
    parent_cid: Option<String>,
    batch_id: Option<String>,
    limit: Option<usize>,
}

async fn api_subagents_list(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<SubQ>,
) -> Json<Value> {
    let parent = q.parent.as_deref().or(q.parent_cid.as_deref());
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let runs = st
        .db
        .subagent_runs_list(parent, limit, q.batch_id.as_deref().unwrap_or(""));
    let active_count = st.db.subagent_active_count(parent);
    Json(json!({
        "runs": runs,
        "active_count": active_count,
    }))
}

async fn api_subagents_active(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<SubQ>,
) -> Json<Value> {
    let parent = q.parent.as_deref().or(q.parent_cid.as_deref());
    let active_count = st.db.subagent_active_count(parent);
    Json(json!({ "active_count": active_count }))
}

async fn api_subagent_launch(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let title = b["title"].as_str().unwrap_or("Subagent");
    let role = b["role"].as_str().unwrap_or("researcher");
    let prompt = b["prompt"].as_str().unwrap_or("");
    let batch_id = b["batch_id"].as_str().unwrap_or("");
    let model = b["model"].as_str().unwrap_or("");
    let workspace = b["workspace"].as_str().unwrap_or("");
    let read_only = b["read_only"].as_bool().unwrap_or(false);

    let run = if model.is_empty() && workspace.is_empty() && !read_only {
        st.agent
            .launch_subagent(&cid, title, role, prompt, batch_id)
            .await
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?
    } else {
        st.agent
            .launch_subagent_full(
                &cid,
                prompt,
                title,
                batch_id,
                role,
                model,
                workspace,
                read_only,
            )
            .await
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e))?
    };
    Ok(Json(json!({ "ok": true, "run": run })))
}

async fn api_subagent_batch(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let items = b["tasks"]
        .as_array()
        .or_else(|| b["items"].as_array())
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Provide a non-empty tasks array",
        ));
    }
    let max_parallel = b["max_parallel"]
        .as_u64()
        .map(|v| v as usize)
        .unwrap_or_else(|| st.agent.subagents_max_parallel());
    let res = st
        .agent
        .launch_subagent_batch(&cid, &items, max_parallel)
        .await
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(res))
}

async fn api_subagent_batches(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<SubQ>,
) -> Json<Value> {
    let parent = q.parent.as_deref().or(q.parent_cid.as_deref());
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let batches = st.db.subagent_batches_list(parent, limit);
    Json(json!({ "batches": batches }))
}

async fn api_subagent_batch_get(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(bid): AxumPath<String>,
) -> Json<Value> {
    let runs = st.db.subagent_runs_list(None, 200, &bid);
    let stats = st.db.subagent_batch_stats(&bid);
    Json(json!({
        "batch_id": bid,
        "runs": runs,
        "stats": stats,
    }))
}

async fn api_subagent_batch_cancel(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(bid): AxumPath<String>,
) -> Json<Value> {
    let cancelled = st.agent.cancel_batch(&bid).await;
    Json(json!({
        "ok": true,
        "batch_id": bid,
        "cancelled_count": cancelled,
    }))
}

async fn api_subagent_batch_retry_failed(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(bid): AxumPath<String>,
) -> Json<Value> {
    let retried = st.agent.retry_failed_batch(&bid).await;
    Json(json!({
        "ok": true,
        "batch_id": bid,
        "retried_count": retried.len(),
        "runs": retried,
    }))
}

async fn api_subagent_get(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let run = st
        .db
        .subagent_run_get(&rid)
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "Subagent run not found"))?;
    let messages = st.db.subagent_run_messages(&rid);
    Ok(Json(json!({ "run": run, "messages": messages })))
}

async fn api_subagent_steer(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let msg = b["text"]
        .as_str()
        .or_else(|| b["message"].as_str())
        .or_else(|| b["prompt"].as_str())
        .unwrap_or("")
        .trim();
    if msg.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Steering text required"));
    }
    let res = st
        .agent
        .steer_subagent(&rid, msg)
        .await
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(json!({ "ok": true, "message": res })))
}

async fn api_subagent_retry(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let run = st
        .agent
        .retry_subagent(&rid)
        .await
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(json!({ "ok": true, "run": run })))
}

async fn api_subagent_cancel(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
) -> Json<Value> {
    let ok = st.agent.cancel_subagent(&rid).await;
    Json(json!({ "ok": ok }))
}

async fn api_subagent_synthesize(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let run = st
        .db
        .subagent_run_get(&rid)
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "Subagent run not found"))?;
    let parent = run["parent_conversation_id"].as_str().unwrap_or("");
    let txt = run["result"].as_str().unwrap_or("");
    if parent.is_empty() || txt.is_empty() {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Subagent run has no completed result to synthesize",
        ));
    }
    let prompt = format!(
        "[Subagent result — {}]\n\n{}",
        run["title"].as_str().unwrap_or(&rid),
        txt
    );
    st.agent
        .start_or_queue(parent, &prompt, false)
        .await
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}
