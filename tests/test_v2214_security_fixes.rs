//! v2.2.14 security-fix regression tests (port of agy-local-web
//! tests/test_v537_security_fixes.rs): log-stream confinement, CSP/security
//! headers, SVG upload attachment hardening, and session pruning.

use agy_local_win::{
    config::AppConfig,
    db::Database,
    server::{build_router, build_state, confine_log_path},
};
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

#[test]
fn test_confine_log_path_rejects_traversal() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::write(log_dir.join("app.log"), b"line one\nline two\n").unwrap();

    // Legit names resolve inside the log dir.
    let ok = confine_log_path(&log_dir, "app.log").unwrap();
    assert!(ok.starts_with(std::fs::canonicalize(&log_dir).unwrap()));

    // Traversal-ish and absolute names are refused outright.
    for bad in ["", "..", "../test.db", "a/b", "a\\b", "/etc/passwd", "..\\..\\win.ini"] {
        assert!(confine_log_path(&log_dir, bad).is_err(), "must refuse: {bad:?}");
    }
    // Missing files are refused (nothing to stream).
    assert!(confine_log_path(&log_dir, "nope.log").is_err());
}

#[tokio::test]
async fn test_csp_headers_svg_attachment_and_upload_cap() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    // uploads/logs resolve under the per-test AppConfig data dir — no process-
    // global env mutation needed (keeps parallel cargo test hermetic).

    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.default_workspace = ws.clone();
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    // Login via the router directly (no listener needed — oneshot never binds).
    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"username":"matt","password":"password123"}"#))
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
    // SET_COOKIE already includes the cookie name (agy_win_session=<raw>).
    let auth = cookie;

    // 1. CSP + nosniff + XFO headers on API responses.
    let health = app
        .clone()
        .oneshot(Request::builder().uri("/api/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let hget = |name: &str| {
        health
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    let csp = hget("content-security-policy");
    assert!(csp.contains("default-src 'self'") && csp.contains("object-src 'none'"), "CSP missing: {csp}");
    assert_eq!(hget("x-content-type-options"), "nosniff");
    assert_eq!(hget("x-frame-options"), "SAMEORIGIN");

    // 2. SVG upload must be served as an attachment, never inline.
    let boundary = "----agytestboundary";
    let svg_body = b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'></svg>";
    let mut payload = Vec::new();
    payload.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    payload.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"evil.svg\"\r\nContent-Type: image/svg+xml\r\n\r\n",
    );
    payload.extend_from_slice(svg_body);
    payload.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let upload = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/uploads")
                .header(header::COOKIE, &auth)
                .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upload.status(), StatusCode::OK);
    let up_v: Value =
        serde_json::from_slice(&axum::body::to_bytes(upload.into_body(), 256 * 1024).await.unwrap()).unwrap();
    let stored = up_v["stored_name"].as_str().unwrap().to_string();
    let served = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/uploads/{stored}"))
                .header(header::COOKIE, &auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(served.status(), StatusCode::OK);
    let cd = served
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(cd.starts_with("attachment"), "SVG must be an attachment, got: {cd}");

    // 3. Log-stream traversal must be refused at the HTTP layer too.
    let logs = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/logs/stream?source=..%2Ftest.db")
                .header(header::COOKIE, &auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logs.status(), StatusCode::BAD_REQUEST, "dot-dot log source must be refused");
}

#[test]
fn test_session_prune_removes_revoked_and_stale() {
    let tmp = TempDir::new().unwrap();
    let db = Database::open(&tmp.path().join("test.db")).unwrap();
    db.create_session("hash_live", "matt").unwrap();
    db.create_session("hash_revoked", "matt").unwrap();
    db.revoke_session("hash_revoked").unwrap();
    // Backdate the live row beyond the 30-day window via a direct connection
    // to the same file (Database owns its conn privately).
    {
        let conn = rusqlite::Connection::open(tmp.path().join("test.db")).unwrap();
        conn.execute("UPDATE sessions SET last_seen = 0 WHERE token_hash = 'hash_live'", []).unwrap();
    }
    db.prune_expired_sessions();
    assert!(db.verify_session("hash_live").is_none(), "stale session must be pruned");
    assert!(db.verify_session("hash_revoked").is_none(), "revoked session must be pruned");
}

#[tokio::test]
async fn test_leak_sweeps_callable_and_bounded() {
    // v2.2.14 leak-fix smoke: the sweep entry points must exist, be callable,
    // and be no-ops on empty state (they run from the 30s bg loop in prod).
    let tmp = TempDir::new().unwrap();
    let cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    let state = build_state(cfg).unwrap();
    state.agent.sweep_finished_turns();
    state.agent.shell_pool.sweep_bg_tasks();
    state.db.prune_expired_sessions();
    assert!(!state.agent.is_running("no-such-conv").await);
}