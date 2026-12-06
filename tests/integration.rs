use agy_local_win::{
    agent::AgentRuntime,
    auth,
    config::{AppConfig, EngineConfig},
    db::Database,
    engine::EngineManager,
    hardware::HardwareProfile,
    models::{rdna35_presets, ModelDownloader},
    optimizer::recommend_engine_config,
    server::{build_router, AppState},
    tools::{detect_leaked_tool_call, execute_tool, finalize_steps, normalize_steps},
};
use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::sync::Mutex;
use tower::ServiceExt;

#[test]
fn test_rdna35_32gb_optimizer_vulkan_and_rocm() {
    let hw_vk = HardwareProfile::rdna35_32gb_preset(false);
    let rep_vk = recommend_engine_config(&hw_vk, 19.2, &EngineConfig::default());
    assert_eq!(rep_vk.recommended.backend, "vulkan");
    assert_eq!(rep_vk.recommended.n_gpu_layers, 999);
    assert!(rep_vk.recommended.no_mmap, "RDNA 3.5 UMA must disable mmap");
    assert_eq!(rep_vk.recommended.flash_attn, "on");
    assert_eq!(rep_vk.recommended.cache_type_k, "q8_0");
    assert_eq!(rep_vk.recommended.cache_type_v, "q8_0");
    assert!(rep_vk.recommended.ctx_size >= 65536, "32GB GPU should fit >=64K context for 19.2GB model");
    assert!(rep_vk.headroom_gib > 0.0, "must leave positive VRAM headroom");

    let hw_rocm = HardwareProfile::rdna35_32gb_preset(true);
    let rep_rocm = recommend_engine_config(&hw_rocm, 19.2, &EngineConfig::default());
    assert_eq!(rep_rocm.recommended.backend, "rocm");
    assert!(rep_rocm.recommended.hipblaslt);

    let args = EngineManager::build_server_args(&rep_rocm.recommended, "127.0.0.1", 8081);
    assert!(args.contains(&"--no-mmap".to_string()));
    assert!(args.contains(&"--jinja".to_string()));
    assert!(args.contains(&"q8_0".to_string()));
    assert!(args.contains(&"999".to_string()));
}

#[test]
fn test_steps_normalization_finalization_and_leaked_xml() {
    let norm = normalize_steps(
        &json!([
            {"title": "Survey repo", "status": "running"},
            {"title": "Review backend", "status": "in_progress"},
            {"title": "Deploy", "status": "completed"}
        ]),
        1,
    );
    assert_eq!(norm.len(), 3);
    assert_eq!(norm[0].status, "in_progress");
    assert_eq!(norm[1].status, "pending", "solo cap must demote second in_progress step");
    assert_eq!(norm[2].status, "done");

    let settled_err = finalize_steps(&norm, "error");
    assert_eq!(settled_err[0].status, "failed");
    let settled_ok = finalize_steps(&norm, "done");
    assert_eq!(settled_ok[0].status, "done");

    let leaked = "Reading file.<tool_call>\n<function=read_file>\n<parameter=path>a.py</parameter>\n</function>\n</tool_call>";
    assert_eq!(detect_leaked_tool_call(leaked).as_deref(), Some("read_file"));
    assert_eq!(detect_leaked_tool_call("Clean final response."), None);
}

#[test]
fn test_auth_argon2_and_db_crud() {
    let tmp = TempDir::new().unwrap();
    let db = Database::open(&tmp.path().join("test.db")).unwrap();
    assert!(!auth::is_setup_complete(&db));

    auth::setup_initial_user(&db, "matt", "supersecret123").unwrap();
    assert!(auth::is_setup_complete(&db));
    let phc = db.get_setting("auth_password_hash").unwrap();
    assert!(auth::verify_password("supersecret123", phc.as_str().unwrap()));
    assert!(!auth::verify_password("wrong", phc.as_str().unwrap()));

    let (raw, th) = auth::generate_session_token();
    db.create_session(&th, "matt").unwrap();
    assert_eq!(db.validate_session(&auth::hash_token(&raw)).as_deref(), Some("matt"));
    db.revoke_session(&th).unwrap();
    assert!(db.validate_session(&th).is_none());

    let c = db.create_conversation("Test Chat", "/workspace", "qwen4").unwrap();
    let m = db.add_message(&c.id, "user", "hello", "done").unwrap();
    assert_eq!(m.content, "hello");
    assert_eq!(db.list_messages(&c.id, 10).unwrap().len(), 1);
}

#[tokio::test]
async fn test_native_tools_and_workspace_sandbox() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path();

    let w = execute_tool(
        "create_file",
        &json!({"path": "hello.py", "content": "print('a')\nprint('b')\nprint('c')\n"}),
        ws,
        false,
    )
    .await
    .unwrap();
    assert!(w.contains("Wrote"));

    let r = execute_tool(
        "read_file",
        &json!({"AbsolutePath": ws.join("hello.py").to_string_lossy(), "StartLine": 2, "EndLine": 3}),
        ws,
        false,
    )
    .await
    .unwrap();
    assert!(r.contains("2: print('b')"));
    assert!(!r.contains("1: print('a')"));

    let e = execute_tool(
        "edit_file",
        &json!({"path": "hello.py", "target": "print('b')", "replacement": "print('B')"}),
        ws,
        false,
    )
    .await
    .unwrap();
    assert!(e.contains("Updated"));

    let s = execute_tool("search_directory", &json!({"query": "print('B')"}), ws, false)
        .await
        .unwrap();
    assert!(s.contains("hello.py:2"));

    // Outside workspace must be denied when allow_outside_reads = false
    let denied = execute_tool("read_file", &json!({"path": "/etc/passwd"}), ws, false).await;
    assert!(denied.is_err());
}

#[tokio::test]
async fn test_http_router_auth_presets_optimize_and_embedded_ui() {
    let tmp = TempDir::new().unwrap();
    let cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    let db = Arc::new(Database::open(&cfg.db_path()).unwrap());
    let cfg_arc = Arc::new(Mutex::new(cfg));
    let state = AppState {
        cfg: cfg_arc.clone(),
        db: db.clone(),
        engine: Arc::new(EngineManager::new(cfg_arc.clone())),
        downloader: Arc::new(ModelDownloader::new()),
        agent: Arc::new(AgentRuntime::new(db, cfg_arc)),
    };
    let app = build_router(state);

    // 1. Health endpoint + security headers
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/api/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("x-frame-options").unwrap(), "DENY");
    assert!(resp.headers().get("content-security-policy").is_some());

    // 2. Embedded index.html served at /
    let idx = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(idx.status(), StatusCode::OK);

    // 3. Setup initial password & capture session cookie
    let setup = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"username":"friend","password":"password123"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(setup.status(), StatusCode::OK);
    let cookie = setup
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    // 4. Presets endpoint returns RDNA 3.5 32GB Qwen MoE presets
    let presets_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/models/presets")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(presets_resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(presets_resp.into_body(), 1024 * 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(v["presets"].as_array().unwrap().len(), rdna35_presets().len());

    // 5. Self-optimizer endpoint computes and applies config
    let opt_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/optimize")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model_size_gib":19.2,"apply":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(opt_resp.status(), StatusCode::OK);
}
