//! Workflow run management and reusable workflow template routes.

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::common::{api_err, api_ok_true, ApiErr, AuthSession};
use super::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/conversations/{cid}/workflows", post(api_workflow_start))
        .route("/api/workflows", get(api_workflows_list))
        .route(
            "/api/workflows/{wid}",
            get(api_workflow_get).delete(api_workflow_delete),
        )
        .route("/api/workflows/{wid}/cancel", post(api_ok_true))
        .route("/api/workflows/{wid}/steps/{sno}/steer", post(api_ok_true))
        .route("/api/workflows/{wid}/steps/{sno}/retry", post(api_ok_true))
        .route(
            "/api/workflow-templates",
            get(api_wf_templates_list).post(api_wf_templates_create),
        )
        .route(
            "/api/workflow-templates/{tid}",
            get(api_wf_template_get)
                .patch(api_ok_true)
                .delete(api_wf_template_delete),
        )
        .route("/api/workflow-templates/{tid}/launch", post(api_wf_template_launch))
}

async fn api_workflow_start(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let title = b["title"].as_str().unwrap_or("Workflow");
    let steps = b["steps"].as_array().cloned().unwrap_or_default();
    let wf = st
        .db
        .workflow_create(&cid, title, &steps)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "workflow": wf })))
}

async fn api_workflows_list(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "workflows": st.db.workflow_list() }))
}

async fn api_workflow_get(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(wid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let wf = st
        .db
        .workflow_list()
        .into_iter()
        .find(|w| w["id"].as_str() == Some(&wid))
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "Workflow not found"))?;
    Ok(Json(json!({ "workflow": wf })))
}

async fn api_workflow_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(wid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st.db.workflow_delete(&wid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn api_wf_templates_list(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "templates": st.db.wf_template_list() }))
}

async fn api_wf_templates_create(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let name = b["name"].as_str().unwrap_or("Workflow Template");
    let desc = b["description"].as_str().unwrap_or("");
    let steps = b.get("steps").cloned().unwrap_or_else(|| json!([]));
    let tpl = st
        .db
        .wf_template_create(name, desc, &steps)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "template": tpl })))
}

async fn api_wf_template_get(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(tid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let tpl = st
        .db
        .wf_template_list()
        .into_iter()
        .find(|t| t["id"].as_str() == Some(&tid))
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "Workflow template not found"))?;
    Ok(Json(json!({ "template": tpl })))
}

async fn api_wf_template_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(tid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st
        .db
        .wf_template_delete(&tid)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow template not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn api_wf_template_launch(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(tid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let tpl = st
        .db
        .wf_template_list()
        .into_iter()
        .find(|t| t["id"].as_str() == Some(&tid))
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "Workflow template not found"))?;
    let def_ws = st
        .cfg
        .lock()
        .await
        .default_workspace
        .to_string_lossy()
        .to_string();
    let cid = b["conversation_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            st.db
                .create_conversation(
                    tpl["name"].as_str().unwrap_or("Workflow"),
                    &def_ws,
                    "primary",
                    "auto",
                    "default",
                    "",
                    false,
                    true,
                    false,
                )
                .map(|c| c.id)
                .unwrap_or_default()
        });
    let steps = tpl["steps"].as_array().cloned().unwrap_or_default();
    let wf = st
        .db
        .workflow_create(&cid, tpl["name"].as_str().unwrap_or("Workflow"), &steps)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({
        "ok": true,
        "workflow": wf,
        "conversation_id": cid,
    })))
}
