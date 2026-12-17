//! Uploads / previews / files API / automations / backup / engine-config /
//! auto-resume HTTP tests (split out of tests/integration.rs).

mod common;

use agy_local_win::{config::AppConfig, server::{build_router, build_state}};
use common::{create_conversation, login_cookie};
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

#[tokio::test]
async fn test_uploads_preview_files_automations_and_backup() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("main.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();

    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.default_workspace = ws.clone();
    let state = build_state(cfg).unwrap();
    let app = build_router(state);

    let app_for_login = app.clone();
    let cookie = login_cookie(app_for_login, "matt", "password123").await;

    // Multipart upload of a PDF document -> auto-extracts text + preview endpoint works
    let boundary = "----agyboundary123";
    let mut mp_body: Vec<u8> = Vec::new();
    mp_body.extend_from_slice(format!("--{}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"spec.pdf\"\r\nContent-Type: application/pdf\r\n\r\n", boundary).as_bytes());
    mp_body.extend_from_slice(b"%PDF-1.4\n1 0 obj << /Length 40 >> stream\nBT /F1 12 Tf (Desktop Engine Spec v2) Tj ET\nendstream");
    mp_body.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());

    let up_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/uploads")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, format!("multipart/form-data; boundary={}", boundary))
                .body(axum::body::Body::from(mp_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(up_resp.status(), axum::http::StatusCode::OK);
    let up_v: Value = serde_json::from_slice(&axum::body::to_bytes(up_resp.into_body(), 128 * 1024).await.unwrap()).unwrap();
    assert_eq!(up_v["is_pdf"], true);
    assert!(up_v["text"].as_str().unwrap().contains("Desktop Engine Spec v2"));
    let stored_name = up_v["stored_name"].as_str().unwrap();

    let prev_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/uploads/{}/preview", stored_name))
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prev_resp.status(), axum::http::StatusCode::OK);
    let prev_v: Value = serde_json::from_slice(&axum::body::to_bytes(prev_resp.into_body(), 128 * 1024).await.unwrap()).unwrap();
    assert!(prev_v["content"].as_str().unwrap().contains("Desktop Engine Spec v2"));

    // Workspace /api/files/read + /api/files/write
    let f_read = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/files/read?path={}&offset_line=1&limit_lines=2", ws.join("main.rs").display()))
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(f_read.status(), axum::http::StatusCode::OK);
    let f_v: Value = serde_json::from_slice(&axum::body::to_bytes(f_read.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(f_v["total_lines"], 3);
    assert_eq!(f_v["has_more"], true);

    // Schedules / Automations & Backup ZIP
    let sched_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/schedules")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(r#"{"name":"Daily Check","cron_expr":"0 9 * * *","prompt":"Check status"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sched_resp.status(), axum::http::StatusCode::OK);

    let auto_resp = app
        .clone()
        .oneshot(axum::http::Request::builder().uri("/api/automations").header(axum::http::header::COOKIE, &cookie).body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(auto_resp.status(), axum::http::StatusCode::OK);
    let auto_v: Value = serde_json::from_slice(&axum::body::to_bytes(auto_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(auto_v["summary"]["total_schedules"], 1);

    let backup_resp = app
        .clone()
        .oneshot(axum::http::Request::builder().uri("/api/backup/export").header(axum::http::header::COOKIE, &cookie).body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(backup_resp.status(), axum::http::StatusCode::OK);
    let zip_bytes = axum::body::to_bytes(backup_resp.into_body(), 512 * 1024).await.unwrap();
    assert!(zip_bytes.starts_with(b"PK"), "Backup must be a valid ZIP archive");

    // Engine config PUT + auto_resume toggle
    let eng_put = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/engine/config")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(serde_json::to_string(&json!({"engine": agy_local_win::config::EngineConfig {
                    idle_unload_minutes: 30,
                    lazy_load: true,
                    ..Default::default()
                }})).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(eng_put.status(), axum::http::StatusCode::OK);

    let ar_patch = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("PATCH")
                .uri("/api/settings/auto-resume")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(r#"{"enabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ar_patch.status(), axum::http::StatusCode::OK);
}

#[tokio::test]
async fn test_files_api_confined_and_approval_roundtrip_v2_1_0() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("inside.txt"), "inside workspace\n").unwrap();
    cfg.default_workspace = ws.clone();
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    // Login
    let app_for_login = app.clone();
    let cookie = login_cookie(app_for_login, "matt", "password123").await;

    // M1: reads inside the workspace succeed
    let inside = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/files/read?path=inside.txt")
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inside.status(), axum::http::StatusCode::OK);

    // M1: absolute reads outside the workspace are refused (was unrestricted before v2.1.0)
    let outside = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/files/read?path=/etc/passwd")
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(outside.status(), axum::http::StatusCode::FORBIDDEN);

    // M1: writes outside the workspace are refused
    let write_out = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/files/write")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(r#"{"path":"/tmp/agy-v210-escape.txt","content":"nope"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(write_out.status(), axum::http::StatusCode::FORBIDDEN);

    // M1: writes inside the workspace succeed
    let write_in = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/files/write")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(r#"{"path":"inside2.txt","content":"ok"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(write_in.status(), axum::http::StatusCode::OK);

    // H1: conversation GET surfaces pending_approvals + running
    let (cid, conv_v) = create_conversation(app.clone(), &cookie, json!({"title": "Approvals E2E"})).await;
    assert_eq!(conv_v["conversation"]["allow_all_tools"], json!(false), "new conv defaults to standard mode");

    let get_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/conversations/{cid}"))
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_resp.status(), axum::http::StatusCode::OK);
    let get_v: Value = serde_json::from_slice(&axum::body::to_bytes(get_resp.into_body(), 256 * 1024).await.unwrap()).unwrap();
    assert_eq!(get_v["pending_approvals"], json!([]));
    assert_eq!(get_v["running"], json!(false));

    // H1: approvals list endpoint answers with the pending list
    let ap_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/conversations/{cid}/approvals"))
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ap_resp.status(), axum::http::StatusCode::OK);
    let ap_v: Value = serde_json::from_slice(&axum::body::to_bytes(ap_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(ap_v["pending"], json!([]));

    // H1: resolving an unknown approval is a 404 (roundtrip shape check)
    let resolve_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/approvals/doesnotexist")
                .header(axum::http::header::COOKIE, &cookie)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(r#"{"approved":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resolve_resp.status(), axum::http::StatusCode::NOT_FOUND);

    // M2: session cookie is NOT Secure by default
    let cookie_str = login_cookie(app.clone(), "matt", "password123").await;
    assert!(!cookie_str.contains("Secure"), "default cookie must not carry Secure: {cookie_str}");
}

#[tokio::test]
async fn test_file_backups_ops_api_and_lifecycle_v2_2_2() {
    // Hermetic without env mutation: pin the backups root (test-only override,
    // see src/backups.rs) to this test's temp dir BEFORE building state, so no
    // process-global AGY_* env can redirect backup writes.
    let tmp = TempDir::new().unwrap();
    agy_local_win::backups::set_test_backup_root(tmp.path().to_path_buf());

    let cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    // First login bootstraps the operator account and returns the session cookie.
    let app_for_login = app.clone();
    let cookie = login_cookie(app_for_login, "matt", "password123").await;

    // Ops endpoint requires auth.
    let unauth = app
        .clone()
        .oneshot(axum::http::Request::builder().uri("/api/ops/file-backups").body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth.status(), axum::http::StatusCode::UNAUTHORIZED);

    // Record an edit backup directly through the backups module (same code path
    // the agent turn loop uses before execute_tool).
    let conv = state.db.create_conversation("Backup Ops", "", "", "", "", "", false, true, false).unwrap();
    let cid = conv.id.clone();
    let target = tmp.path().join("notes.txt");
    std::fs::write(&target, "original content\n").unwrap();
    let set_dir = agy_local_win::backups::record_backup(
        &state.db,
        &cid,
        "turn1",
        "edit",
        &target,
        Some("original content\n"),
        None,
    )
    .expect("record_backup should succeed");
    let files: Vec<String> = std::fs::read_dir(&set_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(files.iter().any(|f| f.ends_with(".orig")), "set should hold the .orig copy: {files:?}");
    assert!(files.iter().any(|f| f.ends_with(".meta.json")), "set should hold a .meta.json sidecar: {files:?}");

    // GET /api/ops/file-backups reports the set.
    let status_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/ops/file-backups")
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), axum::http::StatusCode::OK);
    let status_bytes = axum::body::to_bytes(status_resp.into_body(), 64 * 1024).await.unwrap();
    let status_val: Value = serde_json::from_slice(&status_bytes).unwrap();
    assert_eq!(status_val["backup_sets_on_disk"].as_u64(), Some(1));
    assert_eq!(status_val["ledger_entries"].as_u64(), Some(1));

    // Fresh + unconfirmed: sweep keeps it.
    let sweep1 = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/ops/file-backups/sweep")
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sweep1.status(), axum::http::StatusCode::OK);
    let sweep1_bytes = axum::body::to_bytes(sweep1.into_body(), 64 * 1024).await.unwrap();
    let sweep1_val: Value = serde_json::from_slice(&sweep1_bytes).unwrap();
    assert_eq!(sweep1_val["removed_sets"].as_u64(), Some(0), "fresh unconfirmed set must survive sweep");
    assert!(set_dir.exists());

    // Age the ledger entry past the grace window, then land a NEW user message
    // (the post-confirmation signal) and sweep again.
    {
        let ledger: Vec<Value> = state.db
            .get_setting("file_backups:ledger")
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let aged: Vec<Value> = ledger
            .into_iter()
            .map(|mut e| {
                let aged_ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0)
                    - 25.0 * 3600.0;
                e["created_at"] = json!(aged_ts);
                e
            })
            .collect();
        let _ = state.db.set_setting("file_backups:ledger", &json!(aged));
    }
    state.db.add_message(&cid, "user", "looks good, next task", "done").unwrap();
    let sweep2 = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/ops/file-backups/sweep")
                .header(axum::http::header::COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sweep2.status(), axum::http::StatusCode::OK);
    let sweep2_bytes = axum::body::to_bytes(sweep2.into_body(), 64 * 1024).await.unwrap();
    let sweep2_val: Value = serde_json::from_slice(&sweep2_bytes).unwrap();
    assert_eq!(sweep2_val["removed_sets"].as_u64(), Some(1), "aged confirmed set should be pruned");
    assert!(!set_dir.exists(), "pruned set directory should be gone");

    // Conversation deletion purges any remaining backup sets.
    let conv2 = state.db.create_conversation("Purge", "", "", "", "", "", false, true, false).unwrap();
    let cid2 = conv2.id.clone();
    let t2 = tmp.path().join("notes2.txt");
    std::fs::write(&t2, "second file\n").unwrap();
    let _ = agy_local_win::backups::record_backup(&state.db, &cid2, "turn9", "edit", &t2, Some("second file\n"), None);
    assert!(agy_local_win::backups::turn_set_dir(&state.db, &cid2, "turn9").is_dir());
    state.db.delete_conversation(&cid2).unwrap();
    let removed = agy_local_win::backups::purge_conversation(&state.db, &cid2);
    assert_eq!(removed, 1);
    assert!(!agy_local_win::backups::turn_set_dir(&state.db, &cid2, "turn9").exists());
}