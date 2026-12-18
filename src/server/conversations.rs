//! Conversation CRUD, SSE turn streaming/reconnection, approvals, interactive questions, fork/regenerate/export, and context routes.

use std::convert::Infallible;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::sse::Event;
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent::SseFrame;
use crate::backups;

use super::common::{api_err, sse_response, ApiErr, AuthSession};
use super::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/conversations",
            get(api_conversations_list).post(api_conversations_create),
        )
        .route(
            "/api/conversations/{cid}",
            get(api_conversation_get)
                .patch(api_conversation_patch)
                .delete(api_conversation_delete),
        )
        .route("/api/conversations/{cid}/chat", post(api_chat_stream))
        .route("/api/conversations/{cid}/stream", get(api_reconnect_stream))
        .route(
            "/api/conversations/{cid}/context",
            get(api_conversation_context),
        )
        .route(
            "/api/conversations/{cid}/context-snippet",
            get(api_conversation_context_snippet),
        )
        .route("/api/conversations/{cid}/cancel", post(api_chat_cancel))
        .route("/api/conversations/{cid}/stop", post(api_chat_cancel))
        .route("/api/conversations/{cid}/compact", post(api_chat_compact))
        .route("/api/conversations/{cid}/reset", post(api_chat_reset))
        .route(
            "/api/conversations/{cid}/queue",
            delete(api_chat_clear_queue),
        )
        .route("/api/conversations/{cid}/fork", post(api_conversation_fork))
        .route(
            "/api/conversations/{cid}/regenerate",
            post(api_conversation_regenerate),
        )
        .route(
            "/api/conversations/{cid}/export",
            get(api_conversation_export),
        )
        .route(
            "/api/conversations/{cid}/summary",
            post(api_conversation_summary),
        )
        .route(
            "/api/conversations/{cid}/resume-note",
            get(api_resume_note_get)
                .put(api_resume_note_put)
                .delete(api_resume_note_delete),
        )
        .route(
            "/api/conversations/{cid}/approvals",
            get(api_approvals_list),
        )
        .route(
            "/api/conversations/{cid}/questions",
            get(api_questions_list),
        )
        .route("/api/approvals/{aid}", post(api_approvals_resolve))
        .route("/api/questions/{qid}", post(api_questions_resolve))
        .route(
            "/api/messages/{mid}/tool/{tid}",
            get(api_full_tool_output),
        )
}

#[derive(Deserialize)]
struct ListConvQ {
    q: Option<String>,
}

async fn api_conversations_list(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<ListConvQ>,
) -> Json<Value> {
    let convs = st.db.list_conversations(q.q.as_deref());
    Json(json!({ "conversations": convs }))
}

async fn api_conversations_create(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let def_ws = st
        .cfg
        .lock()
        .await
        .default_workspace
        .to_string_lossy()
        .to_string();
    let title = b["title"].as_str().unwrap_or("New Conversation");
    let ws = b["workspace"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&def_ws);
    let backend = b["backend"].as_str().unwrap_or("primary");
    let model = b["model"].as_str().unwrap_or("auto");
    let pid = b["persona_id"].as_str().unwrap_or("default");
    let rl = b["reasoning_level"].as_str().unwrap_or("");
    let allow_all_tools = b["allow_all_tools"].as_bool().unwrap_or(false);
    let allow_outside_reads = b["allow_outside_reads"].as_bool().unwrap_or(true);
    let review_file_edits = b["review_file_edits"].as_bool().unwrap_or(false);
    let conv = st
        .db
        .create_conversation(
            title,
            ws,
            backend,
            model,
            pid,
            rl,
            allow_all_tools,
            allow_outside_reads,
            review_file_edits,
        )
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "conversation": conv })))
}

#[derive(Deserialize)]
struct GetConvQ {
    before: Option<String>,
    limit: Option<usize>,
}

async fn api_conversation_get(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<GetConvQ>,
) -> Result<Json<Value>, ApiErr> {
    let Some(conv) = st.db.get_conversation(&cid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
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
        msgs = msgs.split_off(total - lim);
    }
    let running = st.agent.is_running(&cid).await;
    let queued = st.agent.get_queue(&cid).await;
    let pending_approvals = st.agent.list_pending_approvals(&cid).await;
    let pending_questions = st.agent.list_pending_questions(&cid).await;
    let subagent_parent_id = st.db.subagent_parent_of(&cid);
    let plan_steps = st.db.plan_steps_get(&cid);

    Ok(Json(json!({
        "conversation": conv,
        "messages": msgs,
        "has_more": has_more,
        "running": running,
        "queued": queued,
        "pending_approvals": pending_approvals,
        "pending_questions": pending_questions,
        "subagent_parent_id": subagent_parent_id,
        "plan_steps": plan_steps,
    })))
}

async fn api_conversation_patch(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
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
    if let Some(mcps) = b["mcp_servers"].as_array() {
        let list: Vec<String> = mcps
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        let _ = st.db.update_conversation_mcp_servers(&cid, &list);
    }
    let conv = st
        .db
        .get_conversation(&cid)
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "Conversation not found"))?;
    Ok(Json(json!({ "conversation": conv })))
}

async fn api_conversation_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Json<Value> {
    st.agent.cancel_turn(&cid).await;
    st.agent.invalidate_live_transcript(&cid);
    if let Err(e) = st.db.delete_conversation(&cid) {
        tracing::warn!("conversation delete: delete_conversation({cid}) failed: {e}");
    }
    // v2.6.0: drop any persisted llama-server slot snapshot for this
    // conversation so stale KV state never lingers on disk.
    {
        let cfg = st.cfg.lock().await.clone();
        crate::llama_slots::clear_conversation_slots(&st.db, &cfg, &cid).await;
    }
    let db = st.db.clone();
    let cid_c = cid.clone();
    let purge = tokio::task::spawn_blocking(move || backups::purge_conversation(&db, &cid_c)).await;
    match purge {
        Ok(n) => {
            if n > 0 {
                tracing::info!("conversation delete: purged {n} backup set(s) for {cid}");
            }
        }
        Err(e) => tracing::warn!("conversation delete: backup purge task join failed for {cid}: {e}"),
    }
    Json(json!({ "ok": true }))
}

async fn api_conversation_fork(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    match st.db.fork_conversation(&cid) {
        Ok(Some(c)) => Ok(Json(json!({ "conversation": c }))),
        _ => Err(api_err(StatusCode::NOT_FOUND, "Conversation not found")),
    }
}

async fn api_conversation_regenerate(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if st.agent.is_running(&cid).await {
        return Err(api_err(
            StatusCode::CONFLICT,
            "Stop the active turn before regenerating",
        ));
    }
    st.agent.invalidate_live_transcript(&cid);
    match st.db.regenerate_prepare(&cid) {
        Ok(Some(prompt)) => Ok(Json(json!({
            "prompt": prompt,
            "messages": st.db.get_visible_messages(&cid),
        }))),
        _ => Err(api_err(
            StatusCode::BAD_REQUEST,
            "No previous user turn to regenerate",
        )),
    }
}

async fn api_conversation_export(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Response, ApiErr> {
    let Some(c) = st.db.get_conversation(&cid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    let msgs = st.db.get_visible_messages(&cid);
    let mut md = format!("# {}\n\nWorkspace: `{}`\n\n", c.title, c.workspace);
    for m in msgs {
        let heading = if m.role == "user" {
            "## User"
        } else {
            "## Assistant"
        };
        md.push_str(&format!("{heading}\n\n{}\n\n", m.content));
    }
    let clean_id: String = cid
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
        .collect();
    let fname = if clean_id.is_empty() {
        "conversation"
    } else {
        clean_id.as_str()
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/markdown; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{fname}.md\""),
        )
        .body(Body::from(md))
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn api_conversation_summary(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if st.db.get_conversation(&cid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    }
    let summary = st
        .agent
        .refresh_conversation_summary(&cid, true)
        .await
        .unwrap_or_default();
    Ok(Json(json!({ "summary": summary })))
}

#[derive(Deserialize)]
struct SnippetQ {
    max_chars: Option<usize>,
}

async fn api_conversation_context_snippet(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<SnippetQ>,
) -> Result<Json<Value>, ApiErr> {
    let snippet = st
        .db
        .build_conversation_context_snippet(&cid, q.max_chars.unwrap_or(8000))
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "Conversation not found"))?;
    Ok(Json(snippet))
}

async fn api_conversation_context(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Json<Value> {
    Json(st.agent.context_usage(&cid).await)
}

async fn api_resume_note_get(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let conv = st
        .db
        .get_conversation(&cid)
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "Conversation not found"))?;
    Ok(Json(json!({ "resume_note": conv.resume_note })))
}

async fn api_resume_note_put(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Json<Value> {
    let note = b["resume_note"]
        .as_str()
        .or_else(|| b["note"].as_str())
        .unwrap_or("");
    let _ = st.db.set_resume_note(&cid, note);
    Json(json!({ "ok": true, "resume_note": note }))
}

async fn api_resume_note_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Json<Value> {
    let _ = st.db.set_resume_note(&cid, "");
    Json(json!({ "ok": true, "resume_note": "" }))
}

#[derive(Deserialize)]
struct ChatReq {
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    force_compact: bool,
    #[serde(default)]
    context_conversation_ids: Vec<String>,
}

fn format_sse_event(f: SseFrame) -> Event {
    // SseFrame.data is ALREADY a serialized JSON string (see LiveTurn::emit).
    // Serializing it again here double-encodes every frame: the browser's
    // JSON.parse returns a quoted string, so payload.delta/content/title were
    // all undefined -> "(empty response)" and "{}" tool cards.
    Event::default().event(f.event).data(f.data)
}

fn sse_from_turn_subscription(
    st: AppState,
    cid: String,
    turn_gen: u64,
    backlog: Vec<SseFrame>,
    mut rx: tokio::sync::broadcast::Receiver<SseFrame>,
) -> Response {
    let stream = async_stream::stream! {
        for f in backlog {
            let is_done = f.event == "done";
            yield Ok::<_, Infallible>(format_sse_event(f));
            if is_done {
                return;
            }
        }
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(15)) => {
                    if !st.agent.is_running(&cid).await && st.agent.get_turn_gen(&cid).await != turn_gen {
                        break;
                    }
                    yield Ok::<_, Infallible>(Event::default().event("ping").data("{}"));
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(f) => {
                            let is_done = f.event == "done";
                            yield Ok::<_, Infallible>(format_sse_event(f));
                            if is_done {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    };
    sse_response(stream)
}

async fn api_chat_stream(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(req): Json<ChatReq>,
) -> Result<Response, ApiErr> {
    if st.db.get_conversation(&cid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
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
                if let Some(txt) = snip["snippet"].as_str() {
                    ctx_blocks.push(format!(
                        "<referenced_conversation id=\"{}\" title=\"{}\">\n{}\n</referenced_conversation>",
                        rc,
                        snip["title"].as_str().unwrap_or("Chat"),
                        txt
                    ));
                }
            }
        }
        if !ctx_blocks.is_empty() {
            full_prompt = format!("{}\n\n{}", ctx_blocks.join("\n\n"), full_prompt);
        }
    }

    let (turn_gen, queued) = st
        .agent
        .start_or_queue(&cid, &full_prompt, req.force_compact)
        .await
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;

    if queued {
        let q = st.agent.get_queue(&cid).await;
        let stream = async_stream::stream! {
            yield Ok::<_, Infallible>(
                Event::default()
                    .event("queued")
                    .data(json!({"queued": true, "queue_size": q.len()}).to_string())
            );
            yield Ok::<_, Infallible>(
                Event::default()
                    .event("done")
                    .data(json!({"queued": true, "queue_size": q.len()}).to_string())
            );
        };
        return Ok(sse_response(stream));
    }

    if let Some((backlog, rx, _)) = st.agent.subscribe_turn(&cid).await {
        return Ok(sse_from_turn_subscription(st, cid, turn_gen, backlog, rx));
    }

    let stream = async_stream::stream! {
        yield Ok::<_, Infallible>(
            Event::default()
                .event("done")
                .data(json!({"ok": true}).to_string())
        );
    };
    Ok(sse_response(stream))
}

async fn api_reconnect_stream(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Response, ApiErr> {
    let Some((backlog, rx, _active)) = st.agent.subscribe_turn(&cid).await else {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "No active or recent stream for conversation",
        ));
    };
    let turn_gen = st.agent.get_turn_gen(&cid).await;
    Ok(sse_from_turn_subscription(st, cid, turn_gen, backlog, rx))
}

async fn api_chat_cancel(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Json<Value> {
    let cancelled = st.agent.cancel_turn(&cid).await;
    Json(json!({ "ok": true, "cancelled": cancelled }))
}

async fn api_chat_compact(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if st.db.get_conversation(&cid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    }
    let (turn_gen, queued) = st
        .agent
        .start_or_queue(&cid, "/compact", true)
        .await
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({
        "ok": true,
        "turn_gen": turn_gen,
        "queued": queued,
    })))
}

async fn api_chat_reset(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if st.db.get_conversation(&cid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    }
    st.agent.reset_conversation(&cid).await;
    Ok(Json(json!({ "ok": true })))
}

async fn api_chat_clear_queue(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Json<Value> {
    st.agent.clear_queue(&cid).await;
    Json(json!({ "ok": true, "queued": Vec::<String>::new() }))
}

async fn api_approvals_list(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Json<Value> {
    let approvals = st.agent.list_pending_approvals(&cid).await;
    let questions = st.agent.list_pending_questions(&cid).await;
    Json(json!({
        "pending": approvals,
        "pending_approvals": approvals,
        "approvals": approvals,
        "pending_questions": questions,
        "questions": questions,
    }))
}

async fn api_approvals_resolve(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(aid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let allow = b["allow"]
        .as_bool()
        .or_else(|| b["approved"].as_bool())
        .unwrap_or(false);
    if !st.agent.resolve_approval(&aid, allow).await {
        return Err(api_err(StatusCode::NOT_FOUND, "Approval not found"));
    }
    Ok(Json(json!({ "ok": true, "allow": allow })))
}

async fn api_questions_list(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Json<Value> {
    let questions = st.agent.list_pending_questions(&cid).await;
    Json(json!({
        "pending_questions": questions,
        "questions": questions,
    }))
}

async fn api_questions_resolve(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(qid): AxumPath<String>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let cancelled = b["cancelled"].as_bool().unwrap_or(false) || b["dismissed"].as_bool().unwrap_or(false);
    let submission = if cancelled { None } else { Some(b) };
    if !st.agent.resolve_question(&qid, submission).await {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "Question not found or already resolved",
        ));
    }
    Ok(Json(json!({ "ok": true, "cancelled": cancelled })))
}

async fn api_full_tool_output(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath((mid, tid)): AxumPath<(String, String)>,
) -> Result<Json<Value>, ApiErr> {
    let Some(msg) = st.db.get_message(&mid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Message not found"));
    };
    if let Some(arr) = msg.tools.as_array() {
        if let Some(t) = arr.iter().find(|t| t["id"].as_str() == Some(&tid)) {
            return Ok(Json(t.clone()));
        }
    }
    Err(api_err(StatusCode::NOT_FOUND, "Tool output not found"))
}
