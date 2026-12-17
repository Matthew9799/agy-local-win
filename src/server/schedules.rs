//! Scheduled automations CRUD, cron calculation, manual trigger routes, and background ticker.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use anyhow::Result;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{Datelike, Local, Timelike};
use serde_json::{json, Value};

use crate::util::lock_unpoison;

use super::common::{api_err, epoch_now, ApiErr, AuthSession};
use super::AppState;

static SCHED_INFLIGHT: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub fn schedule_inflight(sid: &str) -> bool {
    lock_unpoison(&SCHED_INFLIGHT).contains(sid)
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/automations", get(api_automations_get))
        .route("/api/automations/runs", get(api_automation_runs_get))
        .route(
            "/api/schedules",
            get(api_schedules_list).post(api_schedules_create),
        )
        .route(
            "/api/schedules/{sid}",
            patch(api_schedules_patch).delete(api_schedules_delete),
        )
        .route("/api/schedules/{sid}/run", post(api_schedules_run_now))
}

fn match_cron_field(expr: &str, val: u32, min: u32, max: u32) -> Result<bool> {
    if expr == "*" {
        return Ok(true);
    }
    for part in expr.split(',') {
        let (base, step) = if let Some((b, s)) = part.split_once('/') {
            (b, s.parse::<u32>()?.max(1))
        } else {
            (part, 1)
        };
        if base == "*" {
            if (val - min).is_multiple_of(step) {
                return Ok(true);
            }
            continue;
        }
        if let Some((a, b)) = base.split_once('-') {
            let start = a.parse::<u32>()?;
            let end = b.parse::<u32>()?;
            if val >= start && val <= end && (val - start).is_multiple_of(step) {
                return Ok(true);
            }
        } else {
            let single = base.parse::<u32>()?;
            if (val == single || (max == 7 && single == 7 && val == 0)) && step == 1 {
                return Ok(true);
            }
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

async fn api_schedules_list(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "schedules": st.db.list_schedules() }))
}

async fn api_automations_get(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let schedules = st.db.list_schedules();
    let runs = st.db.list_schedule_runs(None, 100);
    let enabled_schedules = schedules
        .iter()
        .filter(|s| s["enabled"].as_bool().unwrap_or(false))
        .count();
    let total_schedules = schedules.len();
    let enriched: Vec<Value> = schedules
        .into_iter()
        .map(|mut s| {
            let sid = s["id"].as_str().unwrap_or("").to_string();
            let s_runs: Vec<Value> = runs
                .iter()
                .filter(|r| r["schedule_id"].as_str() == Some(&sid))
                .cloned()
                .collect();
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
        },
    }))
}

async fn api_automation_runs_get(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "runs": st.db.list_schedule_runs(None, 100) }))
}

async fn api_schedules_create(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let name = b["name"].as_str().unwrap_or("Scheduled Task");
    let cron = b["cron_expr"]
        .as_str()
        .or_else(|| b["cron"].as_str())
        .unwrap_or("0 * * * *");
    let prompt = b["prompt"].as_str().unwrap_or("").trim();
    if prompt.is_empty() && b["steps"].as_array().map(|a| a.is_empty()).unwrap_or(true) {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Provide prompt or workflow steps",
        ));
    }
    let next = compute_next_cron_run(cron)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    let def_ws = st
        .cfg
        .lock()
        .await
        .default_workspace
        .to_string_lossy()
        .to_string();
    let ws = b["workspace"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&def_ws);
    let steps = b.get("steps").cloned().unwrap_or_else(|| json!([]));
    let sched = st
        .db
        .create_schedule(
            name,
            cron,
            prompt,
            ws,
            b["backend"].as_str().unwrap_or("primary"),
            b["persona_id"].as_str().unwrap_or("default"),
            b["enabled"].as_bool().unwrap_or(true),
            next,
            &steps,
        )
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "schedule": sched })))
}

async fn api_schedules_patch(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
    Json(mut b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    if let Some(expr) = b["cron_expr"].as_str() {
        let next = compute_next_cron_run(expr)
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
        b["next_run_at"] = json!(next);
    }
    let s = st
        .db
        .update_schedule(&sid, &b)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "Schedule not found"))?;
    Ok(Json(json!({ "ok": true, "schedule": s })))
}

async fn api_schedules_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st
        .db
        .delete_schedule(&sid)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn api_schedules_run_now(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(s) = st.db.get_schedule(&sid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    };
    let cid = trigger_schedule_run(st, s).await;
    Ok(Json(json!({ "ok": true, "conversation_id": cid })))
}

pub(super) async fn trigger_schedule_run(st: AppState, s: Value) -> String {
    let sid = s["id"].as_str().unwrap_or("").to_string();
    if sid.is_empty() {
        return String::new();
    }
    {
        let mut guard = lock_unpoison(&SCHED_INFLIGHT);
        if guard.contains(&sid) {
            return String::new();
        }
        guard.insert(sid.clone());
    }
    let name = s["name"].as_str().unwrap_or("Scheduled Task");
    let def_ws = st
        .cfg
        .lock()
        .await
        .default_workspace
        .to_string_lossy()
        .to_string();
    let ws = s["workspace"]
        .as_str()
        .filter(|x| !x.is_empty())
        .unwrap_or(&def_ws);
    let backend = s["backend"].as_str().unwrap_or("primary");
    let pid = s["persona_id"].as_str().unwrap_or("default");
    let prompt = s["prompt"].as_str().unwrap_or("").to_string();
    let cid = st
        .db
        .create_conversation(
            &format!("Schedule: {name}"),
            ws,
            backend,
            "auto",
            pid,
            "",
            true,
            true,
            false,
        )
        .map(|c| c.id)
        .unwrap_or_default();
    let rid = st.db.create_schedule_run(&sid, &cid).unwrap_or_default();
    let st_c = st.clone();
    let sid_c = sid.clone();
    let cid_c = cid.clone();
    tokio::spawn(async move {
        let res = st_c.agent.start_turn(&cid_c, &prompt, false).await;
        if res.is_ok() {
            for _ in 0..3600 {
                if !st_c.agent.is_running(&cid_c).await {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
        let summary = st_c
            .db
            .get_visible_messages(&cid_c)
            .last()
            .map(|m| m.content.chars().take(400).collect::<String>())
            .unwrap_or_default();
        let status = if res.is_ok() { "completed" } else { "failed" };
        let err_s = res.err().map(|e| e.to_string()).unwrap_or_default();
        if let Err(e) = st_c.db.finish_schedule_run(&rid, status, &summary, &err_s) {
            tracing::warn!("schedule run {rid} ({sid_c}): failed to record run result: {e}");
        }
        lock_unpoison(&SCHED_INFLIGHT).remove(&sid_c);
    });
    cid
}

pub(super) async fn check_due_schedules(st: AppState) {
    let now = epoch_now();
    for s in st.db.list_schedules() {
        let sid = s["id"].as_str().unwrap_or("").to_string();
        if !s["enabled"].as_bool().unwrap_or(false) || sid.is_empty() || schedule_inflight(&sid) {
            continue;
        }
        let next = s["next_run_at"].as_f64().unwrap_or(0.0);
        if next > 0.0 && next <= now {
            let expr = s["cron_expr"].as_str().unwrap_or("0 * * * *");
            let next_after = compute_next_cron_run(expr).unwrap_or(now + 3600.0);
            if let Err(e) = st.db.update_schedule(&sid, &json!({ "last_run_at": now, "next_run_at": next_after })) {
                tracing::warn!("schedule {sid}: failed to update next_run_at: {e}");
            }
            trigger_schedule_run(st.clone(), s).await;
        }
    }
}
