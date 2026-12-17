//! Shared helpers for the split integration test binaries: mock llama.cpp
//! server, session login, and conversation creation. Each `tests/*.rs` file
//! compiles to its own binary, so shared code lives here in `common/`.
//! Not every helper is used by every binary — dead_code is expected per-crate.
#![allow(dead_code)]

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;

/// Spawn a mock llama.cpp server implementing /health, /props, /slots,
/// /v1/models, and /v1/chat/completions (fixed SSE body). Returns the bound
/// port. The chat completions handler replies with `chat_sse_body` verbatim.
pub async fn spawn_mock_llama_server(chat_sse_body: String) -> u16 {
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_port = mock_listener.local_addr().unwrap().port();
    let mock_app = Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/props", get(|| async {
            Json(json!({
                "chat_template": "{% if reasoning_effort in ('off', 'low', 'high', 'xhigh') %}{% endif %}",
                "default_reasoning_level": "high"
            }))
        }))
        .route("/slots", get(|| async {
            Json(json!([{"id": 0, "n_ctx": 65536, "next_token": {"n_past": 1240}}]))
        }))
        .route("/v1/models", get(|| async {
            Json(json!({"data": [{"id": "Qwen3-30B-A3B-UD-IQ4_XS.gguf"}]}))
        }))
        .route("/v1/chat/completions", post(move || async move {
            let body = chat_sse_body.clone();
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }));
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });
    mock_port
}

/// Perform the bootstrap login (first login creates the operator account) and
/// return the session cookie header value.
pub async fn login_cookie(app: Router, username: &str, password: &str) -> String {
    let login = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&json!({"username": username, "password": password}))
                        .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    login
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

/// Create a conversation through the API and return `(cid, full_json_body)`.
pub async fn create_conversation(app: Router, cookie: &str, body: Value) -> (String, Value) {
    let conv_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conv_resp.status(), StatusCode::OK);
    let conv_v: Value =
        serde_json::from_slice(&axum::body::to_bytes(conv_resp.into_body(), 64 * 1024).await.unwrap())
            .unwrap();
    let cid = conv_v["conversation"]["id"].as_str().unwrap().to_string();
    (cid, conv_v)
}

/// Send a chat prompt and return the raw SSE stream text.
pub async fn chat_sse(app: Router, cookie: &str, cid: &str, prompt: &str) -> String {
    let chat_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/chat", cid))
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&json!({"prompt": prompt})).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    String::from_utf8_lossy(&axum::body::to_bytes(chat_resp.into_body(), 1024 * 1024).await.unwrap())
        .to_string()
}