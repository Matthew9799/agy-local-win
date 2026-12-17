//! Thinking-loop end-to-end recovery + persisted steps/tool_id segment tests
//! (split out of tests/integration.rs). These drive real chat turns against a
//! stateful mock llama-server.

mod common;

use agy_local_win::{config::AppConfig, server::{build_router, build_state}};
use common::{create_conversation, login_cookie};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

#[tokio::test]
async fn test_thinking_loop_detected_emits_banner_and_restart_notice_v2_2_5() {
    // Mock llama-server whose FIRST streaming round falls into a thinking
    // repetition trap and then issues a benign tool call; the SECOND round
    // asserts the hidden LOOP-RECOVERY notice reached the model and finishes.
    let call_count = Arc::new(AtomicUsize::new(0));
    let cc = call_count.clone();
    let saw_notice = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sn = saw_notice.clone();

    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_port = mock_listener.local_addr().unwrap().port();
    let mock_app = axum::Router::new()
        .route("/health", axum::routing::get(|| async { axum::Json(json!({"status": "ok"})) }))
        .route("/props", axum::routing::get(|| async {
            axum::Json(json!({
                "chat_template": "{% if reasoning_effort in ('off', 'low', 'high', 'xhigh') %}{% endif %}",
                "default_reasoning_level": "high"
            }))
        }))
        .route("/slots", axum::routing::get(|| async {
            axum::Json(json!([{"id": 0, "n_ctx": 65536, "next_token": {"n_past": 10}}]))
        }))
        .route("/v1/models", axum::routing::get(|| async {
            axum::Json(json!({"data": [{"id": "mock-model"}]}))
        }))
        .route("/v1/chat/completions", axum::routing::post({
            let cc = cc.clone();
            let sn = sn.clone();
            move |axum::Json(req): axum::Json<Value>| {
                let cc = cc.clone();
                let sn = sn.clone();
                async move {
                    let n = cc.fetch_add(1, Ordering::SeqCst);
                    // Round 2+: assert the hidden LOOP-RECOVERY notice reached
                    // the model (injected as a trailing user message).
                    let msgs = req.get("messages").and_then(|m| m.as_array()).cloned().unwrap_or_default();
                    if n >= 1 && msgs.iter().any(|m| m.get("content").and_then(|c| c.as_str()).unwrap_or("").contains("LOOP-RECOVERY NOTICE")) {
                        sn.store(true, Ordering::SeqCst);
                    }
                    let body = if n == 0 {
                        let mut sse = String::new();
                        for _ in 0..24 {
                            let c = json!({"choices": [{"index": 0, "delta": {"reasoning_content": "Let me think about this. "}}]});
                            sse.push_str(&format!("data: {c}\n\n"));
                        }
                        let c = json!({
                            "choices": [{"index": 0, "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_loop_1",
                                    "type": "function",
                                    "function": {"name": "view_file", "arguments": "{\"path\": \"/tmp/loop-probe.txt\"}"}
                                }]
                            }}]
                        });
                        sse.push_str(&format!("data: {c}\n\ndata: [DONE]\n\n"));
                        sse
                    } else {
                        let c = json!({"choices": [{"index": 0, "delta": {"content": "Recovered and finished."}}]});
                        format!("data: {c}\n\ndata: [DONE]\n\n")
                    };
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                }
            }
        }));
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.llama_host = "127.0.0.1".to_string();
    cfg.llama_port = mock_port;
    cfg.engine.lazy_load = false;
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    // Login
    let app_for_login = app.clone();
    let cookie = login_cookie(app_for_login, "matt", "password123").await;

    // Create conversation + send the looping prompt
    let (cid, _) = create_conversation(app.clone(), &cookie, json!({"title": "Loop Probe", "reasoning_level": "xhigh"})).await;
    let chat_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/chat", cid))
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(r#"{"prompt":"probe the loop detector"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), axum::http::StatusCode::OK);
    let sse_text = String::from_utf8_lossy(&axum::body::to_bytes(chat_resp.into_body(), 1024 * 1024).await.unwrap()).to_string();

    // The loop_detected banner event must appear in the SSE stream, before done.
    let idx_loop = sse_text.find("event: loop_detected").expect("loop_detected event must be emitted");
    let idx_done = sse_text.find("event: done").expect("done event");
    assert!(idx_loop < idx_done, "loop_detected must fire before the turn ends");
    assert!(sse_text.contains("Recovered and finished."), "second round must complete the turn");
    assert!(call_count.load(Ordering::SeqCst) >= 2, "turn must continue into a second LLM round after detection");
    // The hidden restart notice must have been injected into the second request.
    assert!(saw_notice.load(Ordering::SeqCst), "second LLM request must carry the hidden LOOP-RECOVERY notice");

    // The persisted assistant message carries the recovered content.
    let msgs = state.db.get_messages(&cid);
    assert!(msgs.iter().any(|m| m.content.contains("Recovered and finished.")));
}

// ---------------------------------------------------------------------------
// v2.4.1 (port of agy-local-web v5.6.9): the fuzzy sentence-level detector
// must catch the exact production failure — thinking that loops on
// near-identical reworded sentences (no byte-identical sentence repeats 5+
// times). The OLD exact-match detector never fired on this and the loop ran
// for minutes. Streams Matt's loop text in small per-word SSE deltas.
// ---------------------------------------------------------------------------

/// Matt's exact production loop text: the same thought re-emerges with 1-2
/// words changed between iterations. Split here into realistic small SSE
/// deltas (the stream delivers a few words at a time, not whole sentences).
fn matt_loop_deltas() -> Vec<String> {
    let mut text = String::new();
    for _ in 0..5 {
        text.push_str("Let me confirm the final integration points before implementing.");
        text.push_str(
            "I have a complete understanding of the architecture and a concrete, verified design.",
        );
    }
    text.push_str("I have a complete understanding and a verified design.");
    text.push_str("Let me confirm the final integration details before implementing");
    text.split(' ').map(|w| format!("{w} ")).collect()
}

#[tokio::test]
async fn test_thinking_loop_fuzzy_stream_detection_v2_4_1() {
    let call_count = Arc::new(AtomicUsize::new(0));
    let cc = call_count.clone();
    let saw_notice = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sn = saw_notice.clone();

    let deltas = matt_loop_deltas();
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_port = mock_listener.local_addr().unwrap().port();
    let mock_app = axum::Router::new()
        .route("/health", axum::routing::get(|| async { axum::Json(json!({"status": "ok"})) }))
        .route("/props", axum::routing::get(|| async {
            axum::Json(json!({
                "chat_template": "{% if reasoning_effort in ('off', 'low', 'high', 'xhigh') %}{% endif %}",
                "default_reasoning_level": "high"
            }))
        }))
        .route("/slots", axum::routing::get(|| async {
            axum::Json(json!([{"id": 0, "n_ctx": 65536, "next_token": {"n_past": 10}}]))
        }))
        .route("/v1/models", axum::routing::get(|| async {
            axum::Json(json!({"data": [{"id": "mock-model"}]}))
        }))
        .route("/v1/chat/completions", axum::routing::post({
            let cc = cc.clone();
            let sn = sn.clone();
            move |axum::Json(req): axum::Json<Value>| {
                let cc = cc.clone();
                let sn = sn.clone();
                async move {
                    let n = cc.fetch_add(1, Ordering::SeqCst);
                    let msgs = req.get("messages").and_then(|m| m.as_array()).cloned().unwrap_or_default();
                    if n >= 1 && msgs.iter().any(|m| m.get("content").and_then(|c| c.as_str()).unwrap_or("").contains("LOOP-RECOVERY NOTICE")) {
                        sn.store(true, Ordering::SeqCst);
                    }
                    let body = if n == 0 {
                        // Round 1: stream the near-identical loop text in small deltas.
                        let mut sse = String::new();
                        for d in &deltas {
                            let c = json!({"choices": [{"index": 0, "delta": {"reasoning_content": d}}]});
                            sse.push_str(&format!("data: {c}\n\n"));
                        }
                        let c = json!({
                            "choices": [{"index": 0, "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_fuzzy_loop_1",
                                    "type": "function",
                                    "function": {"name": "view_file", "arguments": "{\"path\": \"/tmp/fuzzy-loop-probe.txt\"}"}
                                }]
                            }}]
                        });
                        sse.push_str(&format!("data: {c}\n\ndata: [DONE]\n\n"));
                        sse
                    } else {
                        let c = json!({"choices": [{"index": 0, "delta": {"content": "Recovered from fuzzy loop."}}]});
                        format!("data: {c}\n\ndata: [DONE]\n\n")
                    };
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                }
            }
        }));
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.llama_host = "127.0.0.1".to_string();
    cfg.llama_port = mock_port;
    cfg.engine.lazy_load = false;
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    let app_for_login = app.clone();
    let cookie = login_cookie(app_for_login, "matt", "password123").await;

    let (cid, _) = create_conversation(app.clone(), &cookie, json!({"title": "Fuzzy Loop Probe", "reasoning_level": "xhigh"})).await;
    let chat_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/chat", cid))
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(r#"{"prompt":"probe the fuzzy loop detector"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), axum::http::StatusCode::OK);
    let sse_text = String::from_utf8_lossy(&axum::body::to_bytes(chat_resp.into_body(), 1024 * 1024).await.unwrap()).to_string();

    // The loop_detected banner event must appear in the SSE stream, before done.
    let idx_loop = sse_text.find("event: loop_detected").expect("loop_detected must fire for the near-identical loop text");
    let idx_done = sse_text.find("event: done").expect("done event");
    assert!(idx_loop < idx_done, "loop_detected must fire before the turn ends");
    assert!(sse_text.contains("Recovered from fuzzy loop."), "second round must complete the turn");
    assert!(call_count.load(Ordering::SeqCst) >= 2, "turn must continue into a second LLM round after detection");
    // The hidden restart notice must have been injected into the second request.
    assert!(saw_notice.load(Ordering::SeqCst), "second LLM request must carry the hidden LOOP-RECOVERY notice");

    let msgs = state.db.get_messages(&cid);
    assert!(msgs.iter().any(|m| m.content.contains("Recovered from fuzzy loop.")));
}

// ---------------------------------------------------------------------------
// v2.2.6: "table UI not updating" regression — the persisted assistant message
// must carry the steps segment (so a mid-turn / post-turn reload renders the
// checklist), and tool segments must use the `tool_id` key the frontend joins
// on (buildAssistantMessage reads `seg.tool_id`, NOT `seg.id`). Before this
// fix the persisted segment stream never carried steps at all and tool
// segments used `id`, so tool cards vanished after a reload.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_persisted_steps_segment_and_tool_id_key_v2_2_6() {
    // Mock llama-server: round 0 declares a plan via update_steps AND issues a
    // benign tool call; round 1 finishes. We then assert the PERSISTED assistant
    // message carries (a) a steps segment with the declared rows and (b) tool
    // segments keyed by `tool_id` (matching the frontend's toolMap join).
    let call_count = Arc::new(AtomicUsize::new(0));
    let cc = call_count.clone();

    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_port = mock_listener.local_addr().unwrap().port();
    let mock_app = axum::Router::new()
        .route("/health", axum::routing::get(|| async { axum::Json(json!({"status": "ok"})) }))
        .route("/props", axum::routing::get(|| async {
            axum::Json(json!({
                "chat_template": "{% if reasoning_effort in ('off', 'low', 'high', 'xhigh') %}{% endif %}",
                "default_reasoning_level": "high"
            }))
        }))
        .route("/slots", axum::routing::get(|| async {
            axum::Json(json!([{"id": 0, "n_ctx": 65536, "next_token": {"n_past": 10}}]))
        }))
        .route("/v1/models", axum::routing::get(|| async {
            axum::Json(json!({"data": [{"id": "mock-model"}]}))
        }))
        .route("/v1/chat/completions", axum::routing::post({
            let cc = cc.clone();
            move |axum::Json(_req): axum::Json<Value>| {
                let cc = cc.clone();
                async move {
                    let n = cc.fetch_add(1, Ordering::SeqCst);
                    let body = if n == 0 {
                        // Round 0: declare the plan, then issue a tool call.
                        let mut sse = String::new();
                        let steps_decl = json!({
                            "steps": [
                                {"title": "Map Architecture", "status": "done"},
                                {"title": "Fix Reconnect Bug", "status": "in_progress"},
                                {"title": "Ship It", "status": "pending"}
                            ]
                        });
                        let c0 = json!({
                            "choices": [{"index": 0, "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_steps_1",
                                    "type": "function",
                                    "function": {"name": "update_steps", "arguments": steps_decl.to_string()}
                                }, {
                                    "index": 1,
                                    "id": "call_read_1",
                                    "type": "function",
                                    "function": {"name": "view_file", "arguments": "{\"path\": \"/tmp/probe.txt\"}"}
                                }]
                            }}]
                        });
                        sse.push_str(&format!("data: {c0}\n\ndata: [DONE]\n\n"));
                        sse
                    } else {
                        // Round 1: finish (no more tool calls).
                        let c = json!({"choices": [{"index": 0, "delta": {"content": "All done and shipped."}}]});
                        format!("data: {c}\n\ndata: [DONE]\n\n")
                    };
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                }
            }
        }));
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.llama_host = "127.0.0.1".to_string();
    cfg.llama_port = mock_port;
    cfg.engine.lazy_load = false;
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    // Login
    let app_for_login = app.clone();
    let cookie = login_cookie(app_for_login, "matt", "password123").await;

    // Create conversation + send the prompt (allow_all_tools so the tool call runs).
    let (cid, _) = create_conversation(app.clone(), &cookie, json!({"title": "Steps Persist Probe", "reasoning_level": "xhigh", "allow_all_tools": true})).await;
    let chat_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/chat", cid))
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(r#"{"prompt":"declare a plan and read a file"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), axum::http::StatusCode::OK);
    let _sse_text = String::from_utf8_lossy(&axum::body::to_bytes(chat_resp.into_body(), 1024 * 1024).await.unwrap()).to_string();

    // The persisted assistant message must carry the steps segment.
    let msgs = state.db.get_messages(&cid);
    let asst = msgs.iter().rev().find(|m| m.role == "assistant" && !m.hidden).expect("assistant message must persist");
    let segs = asst.segments.as_array().cloned().unwrap_or_default();
    let steps_seg = segs.iter().find(|s| s["type"].as_str() == Some("steps"));
    let steps_seg = steps_seg.expect("persisted message MUST carry a steps segment (v2.2.6 fix)");
    let rows = steps_seg["steps"].as_array().expect("steps segment carries rows");
    assert_eq!(rows.len(), 3, "persisted steps segment must hold all 3 declared rows");
    assert_eq!(rows[0]["title"].as_str().unwrap(), "Map Architecture");
    assert_eq!(rows[2]["title"].as_str().unwrap(), "Ship It");

    // Tool segments must be keyed by `tool_id` (the frontend's toolMap join key),
    // never `id` — the v2.2.6 fix. A `view_file` tool segment must exist.
    let tool_seg = segs
        .iter()
        .find(|s| s["type"].as_str() == Some("tool") && s["tool_id"].as_str() == Some("call_read_1"));
    let tool_seg = tool_seg.expect("persisted message MUST carry a tool segment for the view_file call");
    assert!(
        tool_seg.get("tool_id").is_some(),
        "tool segment must use the `tool_id` key the frontend joins on; got {tool_seg}"
    );
    assert_eq!(tool_seg["tool_id"].as_str().unwrap(), "call_read_1");
    assert!(
        tool_seg.get("id").is_none(),
        "tool segment must NOT carry the legacy `id` key (frontend reads tool_id); got {tool_seg}"
    );
}