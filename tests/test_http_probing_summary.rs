//! Model-path stripping, server probing, connection settings, LLM sidebar
//! summary/title tests (split out of tests/integration.rs).

mod common;

use agy_local_win::{
    agent::parse_title_and_summary,
    config::AppConfig,
    engine::{clean_model_display_name, EngineManager},
    server::{build_router, build_state, probe_server_models_and_meta},
};
use common::{chat_sse, create_conversation, login_cookie};
use serde_json::{json, Value};
use axum::response::IntoResponse;
use tempfile::TempDir;
use tower::ServiceExt;

#[test]
fn test_model_path_stripping_and_alias_flag() {
    // Clean Windows & POSIX model paths + --alias flag injection
    assert_eq!(
        clean_model_display_name(r"C:\Users\Matt\.agy-local-win\models\Qwen3.5-35B-A3B-Q4_K_M.gguf"),
        "Qwen3.5-35B-A3B-Q4_K_M"
    );
    assert_eq!(
        clean_model_display_name("/models/Qwen3-30B-A3B-UD-IQ4_XS.gguf"),
        "Qwen3-30B-A3B-UD-IQ4_XS"
    );

    let ec = agy_local_win::config::EngineConfig {
        model_path: r"C:\Users\Matt\.agy-local-win\models\Qwen3.5-35B-A3B-Q4_K_M.gguf".to_string(),
        ..Default::default()
    };
    let args = EngineManager::build_server_args(&ec, "127.0.0.1", 8080);
    let alias_pos = args.iter().position(|a| a == "--alias").expect("--alias flag should be added");
    assert_eq!(args[alias_pos + 1], "Qwen3.5-35B-A3B-Q4_K_M");

    // Parse LLM title + summary JSON cleanly even wrapped in <think> + markdown fences
    let (parsed_t, parsed_s) = parse_title_and_summary(
        "<think>thinking briefly</think>\n```json\n{\"title\": \"Rust Build Setup\", \"summary\": \"Debugging Cargo release linking and Windows manifest resources.\"}\n```",
    );
    assert_eq!(parsed_t, "Rust Build Setup");
    assert_eq!(parsed_s, "Debugging Cargo release linking and Windows manifest resources.");
}

#[tokio::test]
async fn test_server_probing_and_llm_sidebar_summary() {
    // Mock external LLM server returning Windows GGUF path in /v1/models + non-streaming summary replies
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_port = mock_listener.local_addr().unwrap().port();
    let mock_app = axum::Router::new()
        .route("/props", axum::routing::get(|| async {
            axum::Json(json!({
                "default_generation_settings": {"n_ctx": 131072},
                "model_alias": "Qwen3.5-35B-A3B-Q4_K_M"
            }))
        }))
        .route("/v1/models", axum::routing::get(|| async {
            axum::Json(json!({"data": [
                {"id": r"C:\Users\Matt\.agy-local-win\models\Qwen3.5-35B-A3B-Q4_K_M.gguf"},
                {"id": "qwen/qwen3-32b"}
            ]}))
        }))
        .route("/v1/chat/completions", axum::routing::post(|axum::Json(req): axum::Json<Value>| async move {
            let sys = req["messages"][0]["content"].as_str().unwrap_or("");
            if sys.contains("valid JSON object") || sys.contains("Generate ONE confident") {
                axum::Json(json!({
                    "choices": [{"message": {"content": r#"{"title": "Rocket Telemetry Fix"}"#}}]
                })).into_response()
            } else if !req["stream"].as_bool().unwrap_or(false) {
                axum::Json(json!({
                    "choices": [{"message": {"content": "Resolved serial baud rate drift by aligning UART framing."}}]
                })).into_response()
            } else {
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Check the UART divider configuration.\"}}]}\n\ndata: [DONE]\n\n";
                axum::response::Response::builder()
                    .status(axum::http::StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }
        }));
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    // Direct probe without /v1 suffix normalizes URL, strips Windows path, keeps slug, captures n_ctx
    let probe = probe_server_models_and_meta(&format!("http://127.0.0.1:{}", mock_port), "", "llama_cpp", 3000).await;
    assert!(probe.reachable);
    assert_eq!(probe.context_native, Some(131072));
    assert_eq!(probe.models[0], "Qwen3.5-35B-A3B-Q4_K_M");
    assert_eq!(probe.models[1], "qwen/qwen3-32b");

    // Router with local port unused, pointed to custom remote URL even with type == "llama_cpp"
    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.llama_port = 1; // unreachable local engine port
    let state = build_state(cfg).unwrap();
    let app = build_router(state);

    let app_for_login = app.clone();
    let cookie = login_cookie(app_for_login, "matt", "password123").await;

    let ext_url = format!("http://127.0.0.1:{}/v1", mock_port);
    let put_conn = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/settings/connection")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(serde_json::to_string(&json!({
                    "type": "llama_cpp",
                    "base_url": ext_url,
                    "api_key": "secret-tok",
                    "model": "auto"
                })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_conn.status(), axum::http::StatusCode::OK);
    let put_v: Value = serde_json::from_slice(&axum::body::to_bytes(put_conn.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(put_v["connection"]["has_api_key"], true);
    assert!(put_v["connection"].get("api_key").is_none());

    // Connection test returns stripped models & native context
    let test_conn = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/settings/connection/test")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(serde_json::to_string(&json!({
                    "type": "llama_cpp",
                    "base_url": format!("http://127.0.0.1:{}", mock_port)
                })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let test_v: Value = serde_json::from_slice(&axum::body::to_bytes(test_conn.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(test_v["ok"], true);
    assert_eq!(test_v["context_native"], 131072);
    assert_eq!(test_v["models"], json!(["Qwen3.5-35B-A3B-Q4_K_M", "qwen/qwen3-32b"]));

    // /api/status probes the connected custom server cleanly (not unreachable local port 1)
    let st_resp = app
        .clone()
        .oneshot(axum::http::Request::builder().uri("/api/status").header(axum::http::header::COOKIE, &cookie).body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap();
    let st_v: Value = serde_json::from_slice(&axum::body::to_bytes(st_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(st_v["loaded"], true);
    assert_eq!(st_v["model"], "Qwen3.5-35B-A3B-Q4_K_M");
    assert_eq!(st_v["models"], json!(["Qwen3.5-35B-A3B-Q4_K_M", "qwen/qwen3-32b"]));

    // Chat on a new conversation generates LLM title & sidebar summary via SSE + POST /summary
    let (cid, _) = create_conversation(app.clone(), &cookie, json!({"title": "New Chat"})).await;
    let sse_text = chat_sse(app.clone(), &cookie, &cid, "Help debug serial UART baud drift").await;
    assert!(sse_text.contains("Check the UART divider configuration."), "missing streamed text: {}", sse_text);

    // Wait briefly for post-turn out-of-band JSON title + inline summary, then verify GET & explicit /summary endpoint
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let get_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/conversations/{}", cid))
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let get_v: Value = serde_json::from_slice(&axum::body::to_bytes(get_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(get_v["conversation"]["title"], "Rocket Telemetry Fix");
    let sum_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/summary", cid))
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sum_resp.status(), axum::http::StatusCode::OK);
    let sum_v: Value = serde_json::from_slice(&axum::body::to_bytes(sum_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(sum_v["summary"], "Resolved serial baud rate drift by aligning UART framing.");
}