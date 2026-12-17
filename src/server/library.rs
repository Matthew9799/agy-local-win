//! Personas, prompt templates, and shared skills CRUD routes.

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::skills::{delete_skill, get_skill, list_skills, save_skill, set_skill_enabled};

use super::common::{api_err, ApiErr, AuthSession};
use super::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/personas",
            get(api_personas_list).post(api_personas_create),
        )
        .route("/api/personas/{pid}", delete(api_personas_delete))
        .route(
            "/api/templates",
            get(api_templates_list).post(api_templates_create),
        )
        .route("/api/templates/{tid}", delete(api_templates_delete))
        .route("/api/skills", get(api_skills_list).post(api_skills_upsert))
        .route(
            "/api/skills/{name}",
            patch(api_skills_patch).delete(api_skills_delete),
        )
}

async fn api_personas_list(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "personas": st.db.list_personas() }))
}

#[derive(Deserialize)]
struct PersonaReq {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    system_prompt: String,
}

async fn api_personas_create(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(req): Json<PersonaReq>,
) -> Result<Json<Value>, ApiErr> {
    let instr = if !req.instructions.is_empty() {
        &req.instructions
    } else {
        &req.system_prompt
    };
    let p = st
        .db
        .create_persona(&req.name, &req.description, instr)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "persona": p })))
}

async fn api_personas_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st
        .db
        .delete_persona(&pid)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err(api_err(StatusCode::NOT_FOUND, "Persona not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn api_templates_list(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "templates": st.db.list_templates() }))
}

#[derive(Deserialize)]
struct TemplateReq {
    name: String,
    #[serde(default)]
    description: String,
    prompt: String,
}

async fn api_templates_create(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(req): Json<TemplateReq>,
) -> Result<Json<Value>, ApiErr> {
    let t = st
        .db
        .create_template(&req.name, &req.description, &req.prompt)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "template": t })))
}

async fn api_templates_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(tid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st
        .db
        .delete_template(&tid)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn api_skills_list(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let sdir = st.cfg.lock().await.shared_skills_dir();
    Json(json!({ "skills": list_skills(&sdir) }))
}

#[derive(Deserialize)]
struct SkillUpsertReq {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    content: String,
    #[serde(default = "default_true")]
    enabled: bool,
}

fn default_true() -> bool {
    true
}

async fn api_skills_upsert(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(req): Json<SkillUpsertReq>,
) -> Result<Json<Value>, ApiErr> {
    let sdir = st.cfg.lock().await.shared_skills_dir();
    let sk = save_skill(&sdir, &req.name, &req.description, &req.content, req.enabled)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "skill": sk })))
}

async fn api_skills_patch(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let sdir = st.cfg.lock().await.shared_skills_dir();
    let Some(cur) = get_skill(&sdir, &name) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Skill not found"));
    };
    let content = body["content"].as_str().unwrap_or(&cur.content);
    let desc = body["description"].as_str().unwrap_or(&cur.description);
    let enabled = body["enabled"].as_bool().unwrap_or(cur.enabled);
    if body.get("content").is_some() || body.get("description").is_some() {
        let sk = save_skill(&sdir, &cur.name, desc, content, enabled)
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
        return Ok(Json(json!({ "ok": true, "skill": sk })));
    }
    if body.get("enabled").and_then(|v| v.as_bool()).is_some() {
        if let Some(sk) = set_skill_enabled(&sdir, &name, enabled)
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?
        {
            return Ok(Json(json!({ "ok": true, "skill": sk })));
        }
    }
    Ok(Json(json!({ "ok": true, "skill": cur })))
}

async fn api_skills_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let sdir = st.cfg.lock().await.shared_skills_dir();
    if !delete_skill(&sdir, &name)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?
    {
        return Err(api_err(StatusCode::NOT_FOUND, "Skill not found"));
    }
    Ok(Json(json!({ "ok": true })))
}
