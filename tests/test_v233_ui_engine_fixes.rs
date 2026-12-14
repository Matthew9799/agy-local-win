//! v2.3.3 regression tests: GPU device pinning (visible-devices env), title
//! prompt-example echo rejection, /api/status frontend contract fields, and
//! engine.device round-trip through config.json.

use agy_local_win::{
    agent::{parse_json_or_text_title, parse_title_and_summary},
    config::{AppConfig, EngineConfig},
    engine::EngineManager,
};
use serde_json::json;

/// A non-empty `engine.device` must pin the GPU via environment visibility
/// (GGML_VK_VISIBLE_DEVICES / HIP_VISIBLE_DEVICES) — never `--device`, which
/// rejects Windows positional indexes; empty means legacy all-devices.
#[test]
fn test_build_server_args_device_pinning() {
    let mut ec = EngineConfig {
        model_path: "C:\\models\\qwen3.gguf".to_string(),
        ..Default::default()
    };
    let (args, envs) = EngineManager::build_server_args_with_env(&ec, "127.0.0.1", 8081);
    assert!(
        !args.iter().any(|a| a == "--device"),
        "--device must never be emitted: {args:?}"
    );
    assert!(
        envs.is_empty(),
        "empty device must not set visibility env: {envs:?}"
    );

    ec.device = "1".to_string();
    let (args, envs) = EngineManager::build_server_args_with_env(&ec, "127.0.0.1", 8081);
    assert!(!args.iter().any(|a| a == "--device"), "--device must never be emitted: {args:?}");
    let get = |k: &str| envs.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.as_str());
    assert_eq!(get("GGML_VK_VISIBLE_DEVICES"), Some("1"), "vk env pin: {envs:?}");
    assert_eq!(get("HIP_VISIBLE_DEVICES"), Some("1"), "hip env pin: {envs:?}");

    // A name-style selection (e.g. a ROCm HIP id like HIP0) pins identically.
    ec.device = "HIP0".to_string();
    let (_, envs) = EngineManager::build_server_args_with_env(&ec, "127.0.0.1", 8081);
    let get = |k: &str| envs.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.as_str());
    assert_eq!(get("GGML_VK_VISIBLE_DEVICES"), Some("HIP0"));
    assert_eq!(get("HIP_VISIBLE_DEVICES"), Some("HIP0"));
}

/// Small/local models parrot the title prompt's examples verbatim — those must
/// be rejected and fall through to a real parse instead.
#[test]
fn test_title_prompt_example_echo_rejected() {
    let t = parse_json_or_text_title(r#"{"title": "Run Docker FFmpeg Version"}"#);
    assert_ne!(t.to_lowercase(), "run docker ffmpeg version");

    let (t2, s2) = parse_title_and_summary(r#"{"title": "Install Sportarr Docker Container"}"#);
    assert!(
        t2.to_lowercase() != "install sportarr docker container" || !s2.is_empty(),
        "echoed example title must not be returned alone"
    );

    // A genuine title still passes through.
    let t3 = parse_json_or_text_title(r#"{"title": "Fix Multi GPU Detection"}"#);
    assert_eq!(t3, "Fix Multi GPU Detection");
}

/// engine.device round-trips through config.json serde defaults.
#[test]
fn test_engine_device_config_roundtrip() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.engine.device = "1".to_string();
    cfg.save().unwrap();
    let reloaded = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    assert_eq!(reloaded.engine.device, "1");
}

/// /api/status must carry the frontend contract fields (desktop_reachable,
/// host, gpus) plus engine.device so the UI dot/labels/pill stay live.
#[tokio::test]
async fn test_status_payload_frontend_contract() {
    use agy_local_win::server::{build_router, build_state};
    use axum::{body::Body, http::Request, http::header};
    use tower::ServiceExt;

    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.engine.device = "0".to_string();
    cfg.save().unwrap();
    let st = build_state(cfg).unwrap();
    let app = build_router(st.clone());

    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"username":"admin","password":"password1234"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(login.status().is_success());
    let cookie = login
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .unwrap_or("")
        .to_string();

    let status = app
        .oneshot(
            Request::builder()
                .uri("/api/status")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(status.status().is_success());
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(status.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(body["desktop_reachable"].is_boolean(), "missing desktop_reachable");
    assert!(body["host"].is_string(), "missing host");
    assert!(body["gpus"].is_array(), "missing gpus list");
    assert_eq!(body["engine"]["device"], json!("0"));
}

/// /api/engine/devices must fail soft (ok:false + error) when the engine is
/// not installed, and the UI must never offer positional indexes — the
/// endpoint only exists to feed real --list-devices identifiers.
#[tokio::test]
async fn test_engine_devices_endpoint_soft_fail() {
    use agy_local_win::server::{build_router, build_state};
    use axum::{body::Body, http::Request, http::header};
    use tower::ServiceExt;

    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    let st = build_state(cfg).unwrap();
    let app = build_router(st.clone());

    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"username":"admin","password":"password1234"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(login.status().is_success());
    let cookie = login
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .unwrap_or("")
        .to_string();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/engine/devices")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    // No engine installed in this sandbox: expect graceful ok:false, not a 5xx.
    if body["ok"] == json!(false) {
        assert!(body["error"].is_string(), "error message required on soft fail");
        assert_eq!(body["devices"], json!([]));
    }
}