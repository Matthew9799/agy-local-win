use agy_local_win::{
    agent::{
        build_bookkeeping_request_body, parse_title_and_summary, strip_chat_meta_tags,
        AgentRuntime, StreamMetaParser,
    },
    config::AppConfig,
    db::Database,
    engine::EngineManager,
    server::{build_router, build_state},
    tools::{execute_share_file, format_ask_user_answer_result, parse_ask_user_args},
};
use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::sync::Mutex;
use tower::ServiceExt;

async fn setup_authed_router(tmp: &TempDir) -> (Router, agy_local_win::server::AppState, String) {
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.default_workspace = ws;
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
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    (app, st, cookie)
}

#[test]
fn test_stream_meta_parser_and_strip_v538() {
    let mut parser = StreamMetaParser::new(true);
    let (m1, d1) = parser.push("[[CHAT_TITLE:");
    assert!(m1.is_none());
    assert!(d1.is_empty());
    let (m2, d2) = parser.push(" Build Fix]]Hello user!");
    assert_eq!(m2, Some(("Build Fix".to_string(), String::new())));
    assert_eq!(d2, "Hello user!");

    // Bare marker (no payload) must still be stripped cleanly without leaking to prose.
    assert_eq!(strip_chat_meta_tags("[[CHAT_TITLE]]\nFinal answer"), "Final answer");
    assert_eq!(
        strip_chat_meta_tags("Before [[CHAT_META: summary=Done]] After"),
        "Before  After"
    );
    assert_eq!(
        strip_chat_meta_tags("[[PLAN: Step 1]]\nBody"),
        "Body"
    );
}

#[test]
fn test_bookkeeping_request_body_mirrors_prefix_params_v540() {
    let msgs = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "hi"}),
    ];
    let tools = vec![json!({"type": "function", "function": {"name": "read_file"}})];
    let body = build_bookkeeping_request_body("test-model", &msgs, &tools, "high", 2048);

    assert_eq!(body["model"], "test-model");
    assert_eq!(body["tools"], json!(tools));
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(body["reasoning_effort"], "high");

    // Empty reasoning level omits reasoning_effort instead of injecting "none".
    let body_no_r = build_bookkeeping_request_body("test-model", &msgs, &tools, "", 512);
    assert!(body_no_r.get("reasoning_effort").is_none());
    assert_eq!(body_no_r["max_tokens"], 1024);
}

#[test]
fn test_ask_user_args_and_answer_formatting_v542() {
    let (title, qs) = parse_ask_user_args(&json!({
        "title": "Select Target",
        "questions": [
            {"id": "env", "question": "Which environment?", "options": ["dev", "prod"], "allow_custom": true}
        ]
    }))
    .unwrap();
    assert_eq!(title, "Select Target");
    assert_eq!(qs.len(), 1);
    assert_eq!(qs[0]["id"], "env");

    let formatted = format_ask_user_answer_result(
        &qs,
        &json!({"answers": [{"id": "env", "answer": "prod"}]}),
    );
    assert!(formatted.contains("Which environment?"));
    assert!(formatted.contains("prod"));
}

#[test]
fn test_share_file_workspace_confinement_and_windows_reserved_names_v544() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    let shared = tmp.path().join("shared");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(ws.join("report.md"), "# Quarterly Summary\nOK\n").unwrap();

    let res = execute_share_file(
        &json!({"path": "report.md", "description": "Summary Report"}),
        &ws.display().to_string(),
        false,
        None,
        &shared,
        1024 * 1024,
        0,
    )
    .unwrap();
    assert_eq!(res["name"], "report.md");
    assert_eq!(res["description"], "Summary Report");
    let url = res["url"].as_str().unwrap();
    assert!(url.starts_with("/api/shared/"));

    assert_eq!(
        agy_local_win::tools::sanitize_shared_filename("CON.txt").unwrap(),
        "_CON.txt"
    );

    // Path outside workspace without allow_outside_reads must fail.
    let outside = tmp.path().join("secret.txt");
    std::fs::write(&outside, "topsecret").unwrap();
    let err = execute_share_file(
        &json!({"path": outside.display().to_string()}),
        &ws.display().to_string(),
        false,
        None,
        &shared,
        1024 * 1024,
        0,
    )
    .unwrap_err();
    assert!(err.contains("outside"));
}

#[tokio::test]
async fn test_shared_files_http_routes_security_and_svg_sandbox() {
    let tmp = TempDir::new().unwrap();
    let (app, st, cookie) = setup_authed_router(&tmp).await;

    let (ws, shared) = {
        let cfg = st.cfg.lock().await;
        (cfg.default_workspace.clone(), cfg.shared_dir())
    };
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(ws.join("diagram.svg"), "<svg><script>alert(1)</script></svg>").unwrap();

    let meta = execute_share_file(
        &json!({"path": "diagram.svg"}),
        &ws.display().to_string(),
        false,
        None,
        &shared,
        1024 * 1024,
        0,
    )
    .unwrap();
    let url = meta["url"].as_str().unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{url}?inline=1"))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let h = resp.headers();
    assert_eq!(h.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
    assert_eq!(h.get(header::CONTENT_SECURITY_POLICY).unwrap(), "sandbox");
    assert_eq!(h.get(header::CACHE_CONTROL).unwrap(), "private, no-store");
    let disp = h.get(header::CONTENT_DISPOSITION).unwrap().to_str().unwrap();
    assert!(
        disp.starts_with("attachment;"),
        "SVG must force attachment even with ?inline=1, got {disp}"
    );
}

#[tokio::test]
async fn test_mcp_import_json_envelope_and_env_redaction() {
    let tmp = TempDir::new().unwrap();
    let (app, _, cookie) = setup_authed_router(&tmp).await;

    let imp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/mcp/import-json")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "json_text": r#"{"mcpServers":{"gh":{"command":"npx","args":["-y","@mcp/gh"],"env":{"GITHUB_TOKEN":"ghp_secret123","MODE":"read"}}}}"#,
                        "auto_enable": false
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(imp.status(), StatusCode::OK);
    let v: Value = serde_json::from_slice(
        &axum::body::to_bytes(imp.into_body(), 128 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v["imported_count"], 1);
    let srv = v["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "gh")
        .unwrap();
    assert_eq!(srv["enabled"], false);
    assert_ne!(srv["env"]["GITHUB_TOKEN"], "ghp_secret123");
    assert_eq!(srv["env"]["MODE"], "read");
}

#[tokio::test]
async fn test_subagent_settings_sidebar_hiding_and_questions_api() {
    let tmp = TempDir::new().unwrap();
    let (app, st, cookie) = setup_authed_router(&tmp).await;

    // Update subagent settings (v5.4.5 - v5.4.7).
    let put_s = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/subagents/settings")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"enabled":true,"native_subagents_enabled":true,"orchestrator_only":true,"max_parallel":3}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_s.status(), StatusCode::OK);
    let sv: Value = serde_json::from_slice(
        &axum::body::to_bytes(put_s.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sv["native_subagents_enabled"], true);
    assert_eq!(sv["orchestrator_only"], true);
    assert_eq!(sv["max_parallel"], 3);

    // Create parent and child conversations, register subagent run, verify child is hidden in sidebar list.
    let ws = st.cfg.lock().await.default_workspace.display().to_string();
    let parent = st
        .db
        .create_conversation("Main Task", &ws, "primary", "auto", "default", "", false, true, false)
        .unwrap();
    let child = st
        .db
        .create_conversation("Worker Task", &ws, "primary", "auto", "default", "", true, true, false)
        .unwrap();
    st.db
        .subagent_run_create_full(
            &parent.id,
            "Worker Task",
            "Find info",
            &child.id,
            "",
            "researcher",
            "",
            &ws,
            "test",
        )
        .unwrap();

    let convs_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/conversations")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cv: Value = serde_json::from_slice(
        &axum::body::to_bytes(convs_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let ids: Vec<&str> = cv["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(ids.contains(&parent.id.as_str()));
    assert!(!ids.contains(&child.id.as_str()), "subagent child chat must be hidden from sidebar");

    // Questions endpoint roundtrip check.
    let q_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/conversations/{}/questions", parent.id))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(q_resp.status(), StatusCode::OK);
    let q_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/questions/missing-q")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"answers":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(q_post.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_security_middleware_csrf_csp_cors_and_settings_allowlist() {
    let tmp = TempDir::new().unwrap();
    let (app, _, cookie) = setup_authed_router(&tmp).await;

    // 1. Cross-site Sec-Fetch-Site rejected on mutating requests.
    let xsite = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header(header::COOKIE, &cookie)
                .header("sec-fetch-site", "cross-site")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"bad"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(xsite.status(), StatusCode::FORBIDDEN);

    // 2. Origin mismatch rejected on mutating requests.
    let bad_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, "https://evil.example")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"bad"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    // 3. CSP blob: directives, X-Frame-Options SAMEORIGIN, and NO wildcard CORS.
    let health = app
        .clone()
        .oneshot(Request::builder().uri("/api/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let csp = health
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("img-src 'self' data: blob:"));
    assert!(csp.contains("frame-src 'self' blob:"));
    assert_eq!(health.headers().get(header::X_FRAME_OPTIONS).unwrap(), "SAMEORIGIN");
    assert!(health.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    // 4. BUILD_ID cannot be fetched via /static/BUILD_ID.
    let bid = app
        .clone()
        .oneshot(Request::builder().uri("/static/BUILD_ID").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(bid.status(), StatusCode::NOT_FOUND);

    // 5. Disallowed internal key rejected by /api/settings PATCH allowlist.
    let bad_patch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/settings")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"auth_password_hash":"hacked"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_patch.status(), StatusCode::BAD_REQUEST);
}

#[cfg(unix)]
#[tokio::test]
async fn test_symlink_escape_rejected_on_uploads_shared_and_files() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let (app, st, cookie) = setup_authed_router(&tmp).await;

    let outside = tmp.path().join("outside_secret.txt");
    std::fs::write(&outside, "secret-data").unwrap();

    let (ws, uploads, shared) = {
        let c = st.cfg.lock().await;
        (c.default_workspace.clone(), c.uploads_dir(), c.shared_dir())
    };
    std::fs::create_dir_all(&uploads).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    symlink(&outside, uploads.join("leak.txt")).unwrap();
    symlink(&outside, shared.join("leak.txt")).unwrap();
    symlink(&outside, ws.join("leak.txt")).unwrap();

    for uri in [
        "/api/uploads/leak.txt".to_string(),
        "/api/shared/leak.txt".to_string(),
        format!("/api/files/read?path={}", ws.join("leak.txt").display()),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&uri)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "expected 403 for symlink {uri}");
    }
}

#[tokio::test]
async fn test_output_hygiene_and_json_title_parser_v549() {
    let tmp = TempDir::new().unwrap();
    let cfg = Arc::new(Mutex::new(
        AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap(),
    ));
    let db = Arc::new(Database::open(&tmp.path().join("test.db")).unwrap());
    let conv = db
        .create_conversation(
            "Test",
            tmp.path().to_str().unwrap(),
            "primary",
            "auto",
            "default",
            "",
            false,
            true,
            false,
        )
        .unwrap();
    let engine = Arc::new(EngineManager::new(cfg.clone()));
    let rt = AgentRuntime::new(db, cfg, engine);

    let prompt = rt.build_turn_system_prompt(&conv, tmp.path(), false).await;
    assert!(prompt.contains("<output_hygiene>"));
    assert!(!prompt.contains("<conversation_title>"));

    let (title, summary) = parse_title_and_summary(
        r#"{"title":"Refactor Server Router","summary":"Split HTTP handlers cleanly."}"#,
    );
    assert_eq!(title, "Refactor Server Router");
    assert_eq!(summary, "Split HTTP handlers cleanly.");
}
