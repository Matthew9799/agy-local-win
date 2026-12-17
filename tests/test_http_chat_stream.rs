//! Full HTTP router + mock-LLM chat-stream tests (split out of
//! tests/integration.rs): end-to-end SSE streaming, spurious-cancel filtering,
//! context bar, fork/export, and single-encoding SSE regression checks.

mod common;

use agy_local_win::config::AppConfig;
use agy_local_win::server::{build_router, build_state};
use common::{chat_sse, create_conversation, login_cookie, spawn_mock_llama_server};
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

#[tokio::test]
async fn test_full_http_router_and_mock_llm_chat_stream() {
    // 1. Spawn mock llama-server implementing /health, /props, /slots, /v1/models, /v1/chat/completions
    let mock_port = spawn_mock_llama_server(
        concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Thinking step...\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"context canceled\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello from local llama.cpp!\"}}]}\n\n",
            "data: {\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":12,\"total_tokens\":112}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string(),
    )
    .await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.llama_host = "127.0.0.1".to_string();
    cfg.llama_port = mock_port;
    cfg.engine.lazy_load = false; // upstream already healthy on mock_port
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    // Embedded v4.2.6 HTML & brand SVG assets
    let idx = app.clone().oneshot(axum::http::Request::builder().uri("/").body(axum::body::Body::empty()).unwrap()).await.unwrap();
    assert_eq!(idx.status(), axum::http::StatusCode::OK);
    let idx_bytes = axum::body::to_bytes(idx.into_body(), 256 * 1024).await.unwrap();
    assert!(String::from_utf8_lossy(&idx_bytes).contains("composer-box"));

    let qwen_svg = app.clone().oneshot(axum::http::Request::builder().uri("/models/qwen.svg").body(axum::body::Body::empty()).unwrap()).await.unwrap();
    assert_eq!(qwen_svg.status(), axum::http::StatusCode::OK);

    // Setup / login flow matching v4.2.6 /api/auth/login
    let app_for_login = app.clone();
    let cookie = login_cookie(app_for_login, "matt", "password123").await;

    // Probe /api/status -> sees healthy mock llama-server + dynamic reasoning levels [off, low, high, xhigh]
    let status_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/status")
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), axum::http::StatusCode::OK);
    let status_v: Value = serde_json::from_slice(&axum::body::to_bytes(status_resp.into_body(), 256 * 1024).await.unwrap()).unwrap();
    assert_eq!(status_v["loaded"], true);
    assert_eq!(status_v["reasoning_levels"], json!(["off", "low", "high", "xhigh"]));
    assert_eq!(status_v["idle_unload_minutes"], 30);

    // Presets & Skills & Schedules
    let presets = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/models/presets")
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let presets_v: Value = serde_json::from_slice(&axum::body::to_bytes(presets.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(presets_v["presets"].as_array().unwrap().len(), agy_local_win::models::rdna35_presets().len());

    let sk_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/skills")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(r#"{"name":"e2e-skill","description":"Test","content":"Be brief","enabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sk_resp.status(), axum::http::StatusCode::OK);

    // Create conversation, send chat prompt, verify SSE filters spurious 'context canceled'
    let (cid, _) = create_conversation(app.clone(), &cookie, json!({"title": "E2E Chat", "reasoning_level": "xhigh"})).await;
    let sse_text = chat_sse(app.clone(), &cookie, &cid, "Say hi").await;
    assert!(sse_text.contains("Hello from local llama.cpp!"), "SSE missing reply: {}", sse_text);
    assert!(!sse_text.contains("context canceled"), "SSE leaked spurious cancel chunk: {}", sse_text);

    // Live context bar query from mock /slots
    let ctx_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/conversations/{}/context", cid))
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ctx_v: Value = serde_json::from_slice(&axum::body::to_bytes(ctx_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(ctx_v["used"], 1240);
    assert_eq!(ctx_v["prompt_tokens"], 1240);
    assert_eq!(ctx_v["context_window"], 65536);
    assert_eq!(ctx_v["context_native"], 65536);
    assert_eq!(ctx_v["source"], "engine");

    // Cancel & clear queue + fork + regenerate + export
    let fork_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/fork", cid))
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fork_resp.status(), axum::http::StatusCode::OK);

    let exp_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/conversations/{}/export", cid))
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), axum::http::StatusCode::OK);
}

// ---------------------------------------------------------------------------
// SSE double-encoding regression: format_sse_event used to run
// serde_json::to_string(&f.data) on an ALREADY-serialized JSON string, so
// every data: line arrived as a quoted JSON string literal. The browser's
// JSON.parse then yielded a string, making payload.delta/content/title/args
// all undefined -> "(empty response)" chat rows and "{}" tool cards until a
// page reload re-rendered from the DB. This test drives a real chat turn
// through the router and parses the SSE stream exactly like the frontend.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_sse_frames_are_single_encoded_json_objects() {
    let mock_port = spawn_mock_llama_server(
        concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"single-encoded reply\"}}]}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string(),
    )
    .await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.llama_host = "127.0.0.1".to_string();
    cfg.llama_port = mock_port;
    cfg.engine.lazy_load = false;
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    let app_for_login = app.clone();
    let cookie = login_cookie(app_for_login, "admin", "password1234").await;

    let (cid, _) = create_conversation(app.clone(), &cookie, json!({"title": "SSE Encoding Probe"})).await;
    let sse_text = chat_sse(app.clone(), &cookie, &cid, "encoding check").await;

    // Parse the stream the same way static/js/core.js readSseFrames does:
    // split frames on a blank line, take `data:` lines, JSON.parse them.
    let mut saw_text_delta = false;
    let mut saw_done_content = false;
    for frame in sse_text.split("\n\n") {
        let mut ev = String::new();
        let mut data_lines: Vec<&str> = Vec::new();
        for line in frame.lines() {
            if let Some(v) = line.strip_prefix("event:") {
                ev = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("data:") {
                data_lines.push(v.trim_start_matches(' ').trim_end());
            }
        }
        if data_lines.is_empty() {
            continue;
        }
        let joined = data_lines.join("\n");
        let parsed: Value = serde_json::from_str(&joined)
            .unwrap_or_else(|e| panic!("SSE data line must parse as JSON ({ev}): {e} — got: {joined}"));
        // Double encoding shows up here: a parsed String instead of an object.
        assert!(
            parsed.is_object(),
            "SSE `{ev}` payload must be a JSON object, not a quoted string literal: {joined}"
        );
        match ev.as_str() {
            "text" => {
                assert!(parsed["delta"].is_string(), "text frame must carry delta: {parsed}");
                saw_text_delta = true;
            }
            "done" => {
                assert!(parsed["content"].is_string(), "done frame must carry authoritative content: {parsed}");
                saw_done_content = true;
            }
            _ => {}
        }
    }
    assert!(saw_text_delta, "stream must contain a text frame with a readable delta: {sse_text}");
    assert!(saw_done_content, "stream must contain a done frame with readable content: {sse_text}");

    // The done frame's content must match the persisted assistant message.
    let msgs = state.db.get_messages(&cid);
    let asst = msgs.iter().rev().find(|m| m.role == "assistant" && !m.hidden).expect("assistant message persists");
    assert_eq!(asst.content, "single-encoded reply");
}