use agy_local_win::{
    agent::{
        build_compaction_digest, build_resume_history, format_clean_chat_title, parse_chat_meta_tag,
        parse_title_and_summary, rebuild_compacted_messages, strip_thinking_blocks, StreamMetaParser,
        LoopScanInfo, ThinkingLoopDetector, INITIAL_REQUEST_MARKER, LOOP_DETECTION_THRESHOLD,
    },
    auth,
    config::{AppConfig, EngineConfig},
    db::Database,
    engine::{clean_model_display_name, parse_reasoning_levels_from_template, EngineManager},
    extract::extract_document_text,
    hardware::HardwareProfile,
    models::rdna35_presets,
    optimizer::recommend_engine_config,
    server::{build_router, build_state, compute_next_cron_run, probe_server_models_and_meta},
    skills,
    tools::{
        detect_leaked_tool_call, execute_tool, finalize_steps, format_plan_status,
        is_spurious_cancel_chunk, normalize_steps, reconcile_plan, ShellPool,
    },
};
use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::io::Write;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

#[test]
fn test_rdna35_optimizer_and_default_lazy_idle_config() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    assert!(!cfg.engine.auto_start, "lazy load should disable eager startup by default");
    assert!(cfg.engine.lazy_load, "lazy_load must default to true");
    assert_eq!(cfg.engine.idle_unload_minutes, 30, "idle unload must default to 30m");
    assert!(cfg.config_path().is_file(), "config.json must be created automatically");
    assert!(cfg.rocm_deps_dir().is_dir(), "engines/rocm-deps dir must exist");
    assert!(cfg.models_dir().is_dir());
    assert!(cfg.downloads_dir().is_dir());
    assert!(cfg.uploads_dir().is_dir());
    assert!(cfg.shared_skills_dir().is_dir());

    // Edit config.json with UTF-8 BOM + no_mmap:false and verify reload_from_disk parses cleanly
    cfg.engine.ctx_size = 98304;
    cfg.engine.no_mmap = false;
    cfg.save().unwrap();
    let raw_cfg = std::fs::read_to_string(cfg.config_path()).unwrap();
    std::fs::write(cfg.config_path(), format!("\u{FEFF}{}", raw_cfg)).unwrap();
    let mut reloaded = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    assert_eq!(reloaded.engine.ctx_size, 98304);
    assert!(!reloaded.engine.no_mmap);
    assert!(!reloaded.reload_from_disk().unwrap());

    let hw_vk = HardwareProfile::rdna35_32gb_preset(false);
    let rep_vk = recommend_engine_config(&hw_vk, 19.2, &EngineConfig::default());
    assert_eq!(rep_vk.recommended.backend, "vulkan");
    assert!(rep_vk.recommended.no_mmap);
    assert!(rep_vk.recommended.ctx_size >= 65536);

    let hw_rocm = HardwareProfile::rdna35_32gb_preset(true);
    let rep_rocm = recommend_engine_config(&hw_rocm, 19.2, &EngineConfig::default());
    assert_eq!(rep_rocm.recommended.backend, "rocm");
    assert!(rep_rocm.recommended.hipblaslt);

    let mut custom_eng = rep_rocm.recommended.clone();
    custom_eng.extra_args = vec!["--split-mode".to_string(), "none".to_string()];
    let args = EngineManager::build_server_args(&custom_eng, "127.0.0.1", 8081);
    assert!(args.windows(2).any(|w| w == ["--load-mode", "none"]), "must emit --load-mode none instead of removed --no-mmap");
    assert!(!args.contains(&"--no-mmap".to_string()));
    assert!(args.contains(&"--split-mode".to_string()));

    let cpu_eng = EngineConfig {
        no_mmap: false,
        ..EngineConfig::default()
    };
    let cpu_args = EngineManager::build_server_args(&cpu_eng, "127.0.0.1", 8081);
    assert!(!cpu_args.contains(&"--load-mode".to_string()));

    // Verify robust release matcher across real ggml-org/llama.cpp b13077 asset names
    let real_b13077 = json!({
        "tag_name": "b13077",
        "assets": [
            {"name": "cudart-llama-bin-win-cuda-12.4-x64.zip", "size": 391443627, "browser_download_url": "https://example.com/cudart.zip"},
            {"name": "llama-b13077-bin-win-cpu-arm64.zip", "size": 13569054, "browser_download_url": "https://example.com/cpu-arm64.zip"},
            {"name": "llama-b13077-bin-win-cpu-x64.zip", "size": 25640500, "browser_download_url": "https://example.com/cpu-x64.zip"},
            {"name": "llama-b13077-bin-win-cuda-12.4-x64.zip", "size": 376888367, "browser_download_url": "https://example.com/cuda-x64.zip"},
            {"name": "llama-b13077-bin-win-rocm-10.0-x64.zip", "size": 315439574, "browser_download_url": "https://example.com/rocm-x64.zip"},
            {"name": "llama-b13077-bin-win-vulkan-x64.zip", "size": 38722530, "browser_download_url": "https://example.com/vulkan-x64.zip"},
            {"name": "llama-b13077-bin-ubuntu-vulkan-x64.tar.gz", "size": 36643404, "browser_download_url": "https://example.com/linux-vk.tar.gz"}
        ]
    });
    assert_eq!(EngineManager::select_best_release_asset(&real_b13077, "cpu", true, false).unwrap().asset_name, "llama-b13077-bin-win-cpu-x64.zip");
    assert_eq!(EngineManager::select_best_release_asset(&real_b13077, "vulkan", true, false).unwrap().asset_name, "llama-b13077-bin-win-vulkan-x64.zip");
    assert_eq!(EngineManager::select_best_release_asset(&real_b13077, "rocm", true, false).unwrap().asset_name, "llama-b13077-bin-win-rocm-10.0-x64.zip");
    let cuda_pick = EngineManager::select_best_release_asset(&real_b13077, "cuda", true, false).unwrap();
    assert_eq!(cuda_pick.asset_name, "llama-b13077-bin-win-cuda-12.4-x64.zip");
    assert!(!cuda_pick.extra_assets.is_empty(), "CUDA install must also pull cudart DLL archive");
    assert_eq!(EngineManager::select_best_release_asset(&real_b13077, "vulkan", false, false).unwrap().asset_name, "llama-b13077-bin-ubuntu-vulkan-x64.tar.gz");
}

#[test]
fn test_reasoning_template_parser_and_tool_helpers() {
    let tmpl = r#"{% if reasoning_effort not in ('off', 'low', 'high', 'xhigh') %}error{% endif %}
        {{ reasoning_effort if reasoning_effort is not none else 'high' }}"#;
    let (levels, def) = parse_reasoning_levels_from_template(tmpl);
    assert_eq!(levels, vec!["off", "low", "high", "xhigh"]);
    assert_eq!(def, "high");

    assert!(is_spurious_cancel_chunk("context canceled"));
    assert!(is_spurious_cancel_chunk(" context cancelled. "));
    assert!(!is_spurious_cancel_chunk("Context cancellation in Go works via Done()"));

    let mut norm = normalize_steps(&json!([
        {"title": "Inspect workspace", "status": "running"},
        {"title": "Patch bug", "status": "in_progress"},
        {"title": "Verify tests", "status": "completed"}
    ]));
    assert_eq!(norm.len(), 3);
    assert_eq!(norm[0].status, "in_progress");
    assert_eq!(norm[1].status, "pending");
    assert_eq!(norm[2].status, "done");

    finalize_steps(&mut norm, false);
    assert_eq!(norm[0].status, "done");
    assert_eq!(norm[1].status, "pending");
    assert_eq!(norm[2].status, "done");

    let leaked = "Checking file\n<function=view_file><parameter=path>src/main.rs</parameter></function>";
    let fn_name = detect_leaked_tool_call(leaked).unwrap();
    assert_eq!(fn_name, "view_file");
}

#[test]
fn test_document_extractors_office_and_pdf() {
    let tmp = TempDir::new().unwrap();

    // Synthetic DOCX zip
    let docx_path = tmp.path().join("sample.docx");
    {
        let f = std::fs::File::create(&docx_path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        z.start_file("word/document.xml", opts).unwrap();
        z.write_all(br#"<w:document><w:body><w:p><w:r><w:t>Estimate Total: $14,500</w:t></w:r></w:p></w:body></w:document>"#).unwrap();
        z.finish().unwrap();
    }
    let docx_txt = extract_document_text(&docx_path, "docx", 5000);
    assert!(docx_txt.contains("Estimate Total: $14,500"), "got: {}", docx_txt);

    // Synthetic XLSX zip
    let xlsx_path = tmp.path().join("budget.xlsx");
    {
        let f = std::fs::File::create(&xlsx_path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        z.start_file("xl/sharedStrings.xml", opts).unwrap();
        z.write_all(br#"<sst><si><t>Excavation</t></si></sst>"#).unwrap();
        z.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        z.write_all(br#"<worksheet><sheetData><row><c t="s"><v>0</v></c><c><v>4200</v></c></row></sheetData></worksheet>"#).unwrap();
        z.finish().unwrap();
    }
    let xlsx_txt = extract_document_text(&xlsx_path, "xlsx", 5000);
    assert!(xlsx_txt.contains("Excavation") && xlsx_txt.contains("4200"), "got: {}", xlsx_txt);

    // Synthetic PDF BT..ET stream
    let pdf_path = tmp.path().join("invoice.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.4\n1 0 obj << /Length 44 >> stream\nBT /F1 12 Tf 72 720 Td (Horizon Underground Invoice #1284) Tj ET\nendstream\n%%EOF").unwrap();
    let pdf_txt = extract_document_text(&pdf_path, "pdf", 5000);
    assert!(pdf_txt.contains("Horizon Underground Invoice #1284"), "got: {}", pdf_txt);
}

#[test]
fn test_shared_skills_and_db_features() {
    let tmp = TempDir::new().unwrap();
    let skills_dir = tmp.path().join("shared_skills");
    std::fs::create_dir_all(&skills_dir).unwrap();
    let sk = skills::save_skill(&skills_dir, "rust-review", "Audit Rust error paths", "Check unwrap calls carefully.", true).unwrap();
    assert!(sk.enabled);
    assert!(skills::render_skills_system_prompt(&skills_dir).contains("Audit Rust error paths"));
    skills::set_skill_enabled(&skills_dir, "rust-review", false).unwrap();
    assert!(skills::render_skills_system_prompt(&skills_dir).is_empty());

    let db = Database::open(&tmp.path().join("agy.db")).unwrap();
    assert!(!auth::is_setup_complete(&db));
    auth::setup_initial_user(&db, "matt", "secret99").unwrap();
    assert!(auth::is_setup_complete(&db));

    let c = db
        .create_conversation("Build Task", "/workspace", "primary", "qwen", "default", "high", false, true, false)
        .unwrap();
    assert_eq!(c.reasoning_level, "high");
    assert!(!c.allow_all_tools, "new conversations default to the safe standard approval mode");
    let m1 = db.add_message(&c.id, "user", "Review code", "done").unwrap();
    let m2 = db.add_message(&c.id, "assistant", "Looks good", "running").unwrap();
    assert_eq!(m1.role, "user");
    assert_eq!(m2.status, "running");

    // Crash recovery marks streaming/running messages as interrupted
    let recovered = db.recover_orphaned_state();
    assert_eq!(recovered, vec![c.id.clone()]);
    assert_eq!(db.get_message(&m2.id).unwrap().status, "interrupted");

    // Fork & context snippet
    let forked = db.fork_conversation(&c.id).unwrap().unwrap();
    assert!(forked.title.contains("Fork"));
    let snip = db.build_conversation_context_snippet(&c.id, 4000).unwrap();
    assert!(snip["snippet"].as_str().unwrap().contains("Review code"));

    // Cron next run calculation
    let nxt = compute_next_cron_run("*/15 * * * *").unwrap();
    assert!(nxt > 0.0);
}

#[tokio::test]
async fn test_native_tools_and_workspace_sandbox() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path();

    let pool = ShellPool::new();
    let w = execute_tool(
        "create_file",
        &json!({"path": "hello.py", "content": "print('a')\nprint('b')\nprint('c')\n"}),
        ws,
        false,
        &pool,
    )
    .await;
    assert!(w.output.contains("Wrote"));
    assert!(w.file_change.is_some());

    let r = execute_tool(
        "read_file",
        &json!({"AbsolutePath": ws.join("hello.py").to_string_lossy(), "StartLine": 2, "EndLine": 3}),
        ws,
        false,
        &pool,
    )
    .await;
    assert!(r.output.contains("2: print('b')"));
    assert!(!r.output.contains("1: print('a')"));

    let denied = execute_tool("read_file", &json!({"path": "/etc/passwd"}), ws, false, &pool).await;
    assert!(denied.output.contains("Error:") || denied.output.contains("outside active workspace"));
}

#[tokio::test]
async fn test_full_http_router_and_mock_llm_chat_stream() {
    // 1. Spawn mock llama-server implementing /health, /props, /slots, /v1/models, /v1/chat/completions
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
        .route("/v1/chat/completions", post(|| async {
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Thinking step...\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"context canceled\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"Hello from local llama.cpp!\"}}]}\n\n",
                "data: {\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":12,\"total_tokens\":112}}\n\n",
                "data: [DONE]\n\n"
            );
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }));
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.llama_host = "127.0.0.1".to_string();
    cfg.llama_port = mock_port;
    cfg.engine.lazy_load = false; // upstream already healthy on mock_port
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    // Embedded v4.2.6 HTML & brand SVG assets
    let idx = app.clone().oneshot(Request::builder().uri("/").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(idx.status(), StatusCode::OK);
    let idx_bytes = axum::body::to_bytes(idx.into_body(), 256 * 1024).await.unwrap();
    assert!(String::from_utf8_lossy(&idx_bytes).contains("composer-box"));

    let qwen_svg = app.clone().oneshot(Request::builder().uri("/models/qwen.svg").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(qwen_svg.status(), StatusCode::OK);

    // Setup / login flow matching v4.2.6 /api/auth/login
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

    // Probe /api/status -> sees healthy mock llama-server + dynamic reasoning levels [off, low, high, xhigh]
    let status_resp = app
        .clone()
        .oneshot(Request::builder().uri("/api/status").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_v: Value = serde_json::from_slice(&axum::body::to_bytes(status_resp.into_body(), 256 * 1024).await.unwrap()).unwrap();
    assert_eq!(status_v["loaded"], true);
    assert_eq!(status_v["reasoning_levels"], json!(["off", "low", "high", "xhigh"]));
    assert_eq!(status_v["idle_unload_minutes"], 30);

    // Presets & Skills & Schedules
    let presets = app
        .clone()
        .oneshot(Request::builder().uri("/api/models/presets").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let presets_v: Value = serde_json::from_slice(&axum::body::to_bytes(presets.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(presets_v["presets"].as_array().unwrap().len(), rdna35_presets().len());

    let sk_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/skills")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"name":"e2e-skill","description":"Test","content":"Be brief","enabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sk_resp.status(), StatusCode::OK);

    // Create conversation, send chat prompt, verify SSE filters spurious 'context canceled'
    let conv_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"E2E Chat","reasoning_level":"xhigh"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let conv_v: Value = serde_json::from_slice(&axum::body::to_bytes(conv_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    let cid = conv_v["conversation"]["id"].as_str().unwrap().to_string();

    let chat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/chat", cid))
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"Say hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    let sse_text = String::from_utf8_lossy(&axum::body::to_bytes(chat_resp.into_body(), 512 * 1024).await.unwrap()).to_string();
    assert!(sse_text.contains("Hello from local llama.cpp!"), "SSE missing reply: {}", sse_text);
    assert!(!sse_text.contains("context canceled"), "SSE leaked spurious cancel chunk: {}", sse_text);

    // Live context bar query from mock /slots
    let ctx_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/conversations/{}/context", cid))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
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
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/fork", cid))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fork_resp.status(), StatusCode::OK);

    let exp_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/conversations/{}/export", cid))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), StatusCode::OK);
}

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

    // Multipart upload of a PDF document -> auto-extracts text + preview endpoint works
    let boundary = "----agyboundary123";
    let mut mp_body: Vec<u8> = Vec::new();
    mp_body.extend_from_slice(format!("--{}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"spec.pdf\"\r\nContent-Type: application/pdf\r\n\r\n", boundary).as_bytes());
    mp_body.extend_from_slice(b"%PDF-1.4\n1 0 obj << /Length 40 >> stream\nBT /F1 12 Tf (Desktop Engine Spec v2) Tj ET\nendstream");
    mp_body.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());

    let up_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/uploads")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={}", boundary))
                .body(Body::from(mp_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(up_resp.status(), StatusCode::OK);
    let up_v: Value = serde_json::from_slice(&axum::body::to_bytes(up_resp.into_body(), 128 * 1024).await.unwrap()).unwrap();
    assert_eq!(up_v["is_pdf"], true);
    assert!(up_v["text"].as_str().unwrap().contains("Desktop Engine Spec v2"));
    let stored_name = up_v["stored_name"].as_str().unwrap();

    let prev_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/uploads/{}/preview", stored_name))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prev_resp.status(), StatusCode::OK);
    let prev_v: Value = serde_json::from_slice(&axum::body::to_bytes(prev_resp.into_body(), 128 * 1024).await.unwrap()).unwrap();
    assert!(prev_v["content"].as_str().unwrap().contains("Desktop Engine Spec v2"));

    // Workspace /api/files/read + /api/files/write
    let f_read = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/files/read?path={}&offset_line=1&limit_lines=2", ws.join("main.rs").display()))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(f_read.status(), StatusCode::OK);
    let f_v: Value = serde_json::from_slice(&axum::body::to_bytes(f_read.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(f_v["total_lines"], 3);
    assert_eq!(f_v["has_more"], true);

    // Schedules / Automations & Backup ZIP
    let sched_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/schedules")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"name":"Daily Check","cron_expr":"0 9 * * *","prompt":"Check status"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sched_resp.status(), StatusCode::OK);

    let auto_resp = app
        .clone()
        .oneshot(Request::builder().uri("/api/automations").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(auto_resp.status(), StatusCode::OK);
    let auto_v: Value = serde_json::from_slice(&axum::body::to_bytes(auto_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(auto_v["summary"]["total_schedules"], 1);

    let backup_resp = app
        .clone()
        .oneshot(Request::builder().uri("/api/backup/export").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(backup_resp.status(), StatusCode::OK);
    let zip_bytes = axum::body::to_bytes(backup_resp.into_body(), 512 * 1024).await.unwrap();
    assert!(zip_bytes.starts_with(b"PK"), "Backup must be a valid ZIP archive");

    // Engine config PUT + auto_resume toggle
    let eng_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/engine/config")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_string(&json!({"engine": EngineConfig {
                    idle_unload_minutes: 30,
                    lazy_load: true,
                    ..EngineConfig::default()
                }})).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(eng_put.status(), StatusCode::OK);

    let ar_patch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/settings/auto-resume")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"enabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ar_patch.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_model_path_stripping_server_probing_and_llm_sidebar_summary() {
    // 1. Clean Windows & POSIX model paths + --alias flag injection
    assert_eq!(
        clean_model_display_name(r"C:\Users\Matt\.agy-local-win\models\Qwen3.5-35B-A3B-Q4_K_M.gguf"),
        "Qwen3.5-35B-A3B-Q4_K_M"
    );
    assert_eq!(
        clean_model_display_name("/models/Qwen3-30B-A3B-UD-IQ4_XS.gguf"),
        "Qwen3-30B-A3B-UD-IQ4_XS"
    );

    let ec = EngineConfig {
        model_path: r"C:\Users\Matt\.agy-local-win\models\Qwen3.5-35B-A3B-Q4_K_M.gguf".to_string(),
        ..EngineConfig::default()
    };
    let args = EngineManager::build_server_args(&ec, "127.0.0.1", 8080);
    let alias_pos = args.iter().position(|a| a == "--alias").expect("--alias flag should be added");
    assert_eq!(args[alias_pos + 1], "Qwen3.5-35B-A3B-Q4_K_M");

    // 2. Parse LLM title + summary JSON cleanly even wrapped in <think> + markdown fences
    let (parsed_t, parsed_s) = parse_title_and_summary(
        "<think>thinking briefly</think>\n```json\n{\"title\": \"Rust Build Setup\", \"summary\": \"Debugging Cargo release linking and Windows manifest resources.\"}\n```",
    );
    assert_eq!(parsed_t, "Rust Build Setup");
    assert_eq!(parsed_s, "Debugging Cargo release linking and Windows manifest resources.");

    // 3. Mock external LLM server returning Windows GGUF path in /v1/models + non-streaming summary replies
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_port = mock_listener.local_addr().unwrap().port();
    let mock_app = Router::new()
        .route("/props", get(|| async {
            Json(json!({
                "default_generation_settings": {"n_ctx": 131072},
                "model_alias": "Qwen3.5-35B-A3B-Q4_K_M"
            }))
        }))
        .route("/v1/models", get(|| async {
            Json(json!({"data": [
                {"id": r"C:\Users\Matt\.agy-local-win\models\Qwen3.5-35B-A3B-Q4_K_M.gguf"},
                {"id": "qwen/qwen3-32b"}
            ]}))
        }))
        .route("/v1/chat/completions", post(|Json(req): Json<Value>| async move {
            let sys = req["messages"][0]["content"].as_str().unwrap_or("");
            if sys.contains("valid JSON object") || sys.contains("Generate ONE confident") {
                Json(json!({
                    "choices": [{"message": {"content": r#"{"title": "Rocket Telemetry Fix"}"#}}]
                })).into_response()
            } else if !req["stream"].as_bool().unwrap_or(false) {
                Json(json!({
                    "choices": [{"message": {"content": "Resolved serial baud rate drift by aligning UART framing."}}]
                })).into_response()
            } else {
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Check the UART divider configuration.\"}}]}\n\ndata: [DONE]\n\n";
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(body))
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

    // 4. Router with local port unused, pointed to custom remote URL even with type == "llama_cpp"
    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.llama_port = 1; // unreachable local engine port
    let state = build_state(cfg).unwrap();
    let app = build_router(state);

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
    let cookie = login.headers().get(header::SET_COOKIE).unwrap().to_str().unwrap().split(';').next().unwrap().to_string();

    let ext_url = format!("http://127.0.0.1:{}/v1", mock_port);
    let put_conn = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/connection")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_string(&json!({
                    "type": "llama_cpp",
                    "base_url": ext_url,
                    "api_key": "secret-tok",
                    "model": "auto"
                })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_conn.status(), StatusCode::OK);
    let put_v: Value = serde_json::from_slice(&axum::body::to_bytes(put_conn.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(put_v["connection"]["has_api_key"], true);
    assert!(put_v["connection"].get("api_key").is_none());

    // Connection test returns stripped models & native context
    let test_conn = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/settings/connection/test")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_string(&json!({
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
        .oneshot(Request::builder().uri("/api/status").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let st_v: Value = serde_json::from_slice(&axum::body::to_bytes(st_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(st_v["loaded"], true);
    assert_eq!(st_v["model"], "Qwen3.5-35B-A3B-Q4_K_M");
    assert_eq!(st_v["models"], json!(["Qwen3.5-35B-A3B-Q4_K_M", "qwen/qwen3-32b"]));

    // Chat on a new conversation generates LLM title & sidebar summary via SSE + POST /summary
    let conv_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"New Chat"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let conv_v: Value = serde_json::from_slice(&axum::body::to_bytes(conv_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    let cid = conv_v["conversation"]["id"].as_str().unwrap().to_string();

    let chat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/chat", cid))
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"Help debug serial UART baud drift"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let sse_text = String::from_utf8_lossy(&axum::body::to_bytes(chat_resp.into_body(), 512 * 1024).await.unwrap()).to_string();
    assert!(sse_text.contains("Check the UART divider configuration."), "missing streamed text: {}", sse_text);

    // Wait briefly for post-turn out-of-band JSON title + inline summary, then verify GET & explicit /summary endpoint
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let get_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/conversations/{}", cid))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let get_v: Value = serde_json::from_slice(&axum::body::to_bytes(get_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(get_v["conversation"]["title"], "Rocket Telemetry Fix");
    let sum_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/summary", cid))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sum_resp.status(), StatusCode::OK);
    let sum_v: Value = serde_json::from_slice(&axum::body::to_bytes(sum_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(sum_v["summary"], "Resolved serial baud rate drift by aligning UART framing.");
}

#[test]
fn test_stream_meta_parser_and_title_helpers() {
    // Title-Case normalization with technical acronyms
    assert_eq!(format_clean_chat_title("run docker ffmpeg version."), "Run Docker FFmpeg Version");
    assert_eq!(format_clean_chat_title("uninstall unsloth and daemon"), "Uninstall Unsloth And Daemon");
    assert_eq!(format_clean_chat_title("web server access troubleshooting"), "Web Server Access Troubleshooting");
    assert_eq!(format_clean_chat_title("install sportarr docker container"), "Install Sportarr Docker Container");
    assert_eq!(format_clean_chat_title("Install Sportarr Docker Container"), "Install Sportarr Docker Container");
    assert_eq!(format_clean_chat_title("title: check gpu rocm drivers:"), "Check GPU ROCm Drivers");
    assert_eq!(format_clean_chat_title("\"docker compose up\""), "Docker Compose Up");

    // Thinking blocks are stripped from title text before formatting
    assert_eq!(
        strip_thinking_blocks("<think>internal deliberation</think>\nRun Cargo Check"),
        "Run Cargo Check"
    );
    assert_eq!(strip_thinking_blocks("all good <think>unclosed tail"), "all good");

    // v2.2.13 (agy-local-web v5.3.5 parity): multi-block + case-insensitive +
    // multibyte-safe linear stripper regression.
    assert_eq!(strip_thinking_blocks("a<THINK>x</THINK>b<THINK>y</THINK>c"), "abc");
    assert_eq!(strip_thinking_blocks("caf\u{e9}<think>gone</think>\u{e9}t\u{e9}"), "caféété");

    // Legacy CHAT_META payload keeps title + summary split
    let (t, s) = parse_chat_meta_tag("title=\"web server access troubleshooting\" | summary=\"Ignored\"");
    assert_eq!(t, "Web Server Access Troubleshooting");
    assert_eq!(s, "Ignored");

    // Plain text must flush immediately on first non-`[` token with zero buffering
    let mut plain = StreamMetaParser::new(true);
    let (m0, v0) = plain.push("Hello ");
    assert!(m0.is_none());
    assert_eq!(v0, "Hello ");
    let (m1, v1) = plain.push("world");
    assert!(m1.is_none());
    assert_eq!(v1, "world");

    // Split [[CHAT_TITLE: ...]] across arbitrary chunk boundaries + leading whitespace/newline
    let mut tagged = StreamMetaParser::new(true);
    for ch in ["  [", "[CHAT_", "TITLE: run docker ", "ffmpeg version", "]]\nActual ", "answer"] {
        let (meta, vis) = tagged.push(ch);
        if ch.contains("Actual") {
            let (t, s) = meta.expect("expected parsed title when ]] arrives");
            assert_eq!(t, "Run Docker FFmpeg Version");
            assert_eq!(s, "");
            assert_eq!(vis, "Actual ");
        } else if ch == "answer" {
            assert!(meta.is_none());
            assert_eq!(vis, "answer");
        } else {
            assert!(meta.is_none());
            assert!(vis.is_empty());
        }
    }
    assert!(tagged.finish().is_empty());

    // Legacy [[CHAT_META: ...]] also still parses & strips cleanly without emitting description
    let mut legacy = StreamMetaParser::new(true);
    let (lm, lv) = legacy.push("[[CHAT_META: title=\"web server access troubleshooting\" | summary=\"Ignored\"]]\nOK");
    assert_eq!(lm.unwrap().0, "Web Server Access Troubleshooting");
    assert_eq!(lv, "OK");

    // Malformed / short bracket is flushed cleanly on finish
    let mut short = StreamMetaParser::new(true);
    assert_eq!(short.push("[").1, "");
    assert_eq!(short.finish(), "[");

    // Disabled parser passes everything through untouched
    let mut off = StreamMetaParser::new(false);
    let (m, v) = off.push("[[CHAT_TITLE: hidden title]]\nvisible");
    assert!(m.is_none());
    assert_eq!(v, "[[CHAT_TITLE: hidden title]]\nvisible");
}

#[test]
fn test_plan_steps_crud_operations_v5_3_0_and_v5_4_1() {
    use agy_local_win::tools::{
        apply_step_operations, auto_start_next_pending_step, format_plan_sync_reminder,
        parse_step_operations,
    };

    // Full-card replacement via index-less operations / legacy `steps`
    let ops = parse_step_operations(&json!({
        "steps": [
            {"title": "Survey Changes", "status": "done"},
            {"title": "Apply Fixes", "status": "in_progress"},
            {"title": "Run Test Suites", "status": "pending"}
        ]
    }));
    let (rows, note) = apply_step_operations(&[], &ops);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].status, "in_progress");
    assert!(note.is_some());

    // 1-based update + add at middle + delete + 0-based guard
    let ops2 = parse_step_operations(&json!({
        "operations": [
            {"op": "update", "index": 2, "status": "done"},
            {"op": "add", "index": 3, "title": "Update Docs", "status": "in_progress"},
            {"op": "delete", "index": 4}
        ]
    }));
    let (rows2, _note) = apply_step_operations(&rows, &ops2);
    assert_eq!(rows2.len(), 3);
    assert_eq!(rows2[1].status, "done");
    assert_eq!(rows2[2].title, "Update Docs");
    assert_eq!(rows2[2].status, "in_progress");

    // 0-based index is rejected with helpful note
    let bad = parse_step_operations(&json!({
        "operations": [{"op": "update", "index": 0, "status": "done"}]
    }));
    let (_unchanged, err_note) = apply_step_operations(&rows2, &bad);
    assert!(err_note.unwrap_or_default().contains(">= 1"));

    // Backward activation: marking an earlier row `in_progress` demotes the later active row
    let backward = parse_step_operations(&json!({
        "operations": [{"op": "update", "index": 1, "status": "in_progress"}]
    }));
    let (rows3, _) = apply_step_operations(&rows2, &backward);
    assert_eq!(rows3[0].status, "in_progress");
    assert_eq!(rows3[2].status, "pending");
    assert_eq!(rows3.iter().filter(|s| s.status == "in_progress").count(), 1);

    // Single index-less update matching existing title updates just that row (no full wipe)
    let title_ops = parse_step_operations(&json!({
        "operations": [{"op": "update", "title": "Update Docs", "status": "skipped"}]
    }));
    let (rows4, _) = apply_step_operations(&rows3, &title_ops);
    assert_eq!(rows4.len(), 3);
    assert_eq!(rows4[2].status, "skipped");

    // Auto-start next pending step reports 1-based index and title
    let finish_plan = parse_step_operations(&json!({
        "operations": [
            {"op": "update", "index": 1, "status": "done"},
            {"op": "update", "index": 2, "status": "pending"}
        ]
    }));
    let (rows5, _) = apply_step_operations(&rows4, &finish_plan);
    let (auto_rows, started) = auto_start_next_pending_step(&rows5);
    assert_eq!(started, Some((2, "Apply Fixes".to_string())));
    assert_eq!(auto_rows[1].status, "in_progress");

    // Mid-turn plan sync reminder triggers once stale_turns >= 2 (v5.5.2)
    assert!(format_plan_sync_reminder(&auto_rows, 1).is_none());
    let nudge = format_plan_sync_reminder(&auto_rows, 2).expect("nudge expected at 2 stale turns");
    assert!(nudge.contains("STAY ON STEP 2/3") && nudge.contains("Apply Fixes"), "{nudge}");
    assert!(nudge.contains("Current card:"), "nudge must append the full numbered card");

    // Empty-payload guards on legacy reconcile_plan shim
    assert_eq!(reconcile_plan(&[], &rows).0.len(), 3);
    assert_eq!(reconcile_plan(&rows, &[]).0.len(), 3);
}

#[test]
fn test_format_plan_status_reports_authoritative_state_v2_2_4() {
    let empty = format_plan_status(&[]);
    assert!(empty.contains("No plan has been declared"), "{empty}");

    let steps = normalize_steps(&json!([
        {"title": "Survey Changes", "status": "done"},
        {"title": "Apply Fixes", "status": "in_progress"},
        {"title": "Run Test Suites", "status": "pending"},
        {"title": "Ship Release Notes", "status": "skipped"}
    ]));
    let out = format_plan_status(&steps);
    assert!(out.contains("1/4 steps done"), "{out}");
    assert!(out.contains("2 still open"), "{out}");
    assert!(out.contains("1. Survey Changes [x] done"), "{out}");
    assert!(out.contains("2. Apply Fixes [>] in_progress"), "{out}");
    assert!(out.contains("4. Ship Release Notes [-] skipped"), "{out}");
    assert!(out.contains("1-based indexes") && out.contains("fully editable"), "{out}");
}

#[test]
fn test_plan_steps_persist_round_trip_v2_2_4() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = agy_local_win::db::Database::open(&dir.path().join("plan.db")).unwrap();
    let conv = db.create_conversation("Plan framework", "/tmp", "primary", "", "", "medium", true, true, true).unwrap();
    let cid = conv.id.clone();

    // Empty by default
    assert!(db.plan_steps_get(&cid).is_empty());
    assert!(!db.plan_steps_has_open(&cid));

    let plan = serde_json::json!([
        {"title": "Inspect Repositories", "status": "done"},
        {"title": "Persist Plan Steps", "status": "in_progress"},
        {"title": "Add Framework Tests", "status": "pending"}
    ]);
    db.plan_steps_set(&cid, plan.as_array().unwrap()).unwrap();

    let got = db.plan_steps_get(&cid);
    assert_eq!(got, *plan.as_array().unwrap(), "persisted plan must round-trip exactly");
    assert!(db.plan_steps_has_open(&cid), "open rows must be detected");

    // Overwrite keeps one row per conversation (upsert, never duplicates)
    let plan2 = serde_json::json!([{"title": "Inspect Repositories", "status": "done"}]);
    db.plan_steps_set(&cid, plan2.as_array().unwrap()).unwrap();
    assert_eq!(db.plan_steps_get(&cid), *plan2.as_array().unwrap());
    assert!(!db.plan_steps_has_open(&cid), "fully-completed plan has no open rows");

    // Restart simulation: fresh handle over the same file
    let db2 = agy_local_win::db::Database::open(&dir.path().join("plan.db")).unwrap();
    assert_eq!(db2.plan_steps_get(&cid), *plan2.as_array().unwrap());

    // Delete removes the row; conversation delete cascades
    assert!(db.plan_steps_delete(&cid));
    assert!(db.plan_steps_get(&cid).is_empty());
    assert!(!db.plan_steps_delete(&cid), "second delete is a no-op");

    db.plan_steps_set(&cid, plan.as_array().unwrap()).unwrap();
    db.delete_conversation(&cid).unwrap();
    assert!(db.plan_steps_get(&cid).is_empty(), "plan row must be removed with its conversation");
}

#[test]
fn test_leaked_markup_helpers_v2_0_7() {
    use agy_local_win::agent::{
        contains_leaked_tool_markup, floor_char_boundary, strip_complete_leaked_calls_text,
        strip_leaked_tool_call_text,
    };

    // floor_char_boundary clamps non-boundary indices instead of panicking
    assert_eq!(floor_char_boundary("h\u{e9}llo", 2), 1);
    assert_eq!(floor_char_boundary("abc", 99), 3);
    assert_eq!(floor_char_boundary("abc", 1), 1);

    // contains_leaked_tool_markup catches complete + partial fragments
    let open_tag = "<tool".to_string() + "_call>";
    assert!(contains_leaked_tool_markup(&format!("text {open_tag} ...")));
    assert!(contains_leaked_tool_markup(&("partial fragment <fun".to_string() + "ction=")));
    assert!(!contains_leaked_tool_markup("Normal reply with no markup."));

    // strip_complete_leaked_calls_text removes well-formed blocks only
    let close_tag = "</".to_string() + "tool_call>";
    let mut content = format!(
        "Before block.\n{open_tag}\n<function=view_file>\n<parameter=path>x.rs</parameter>\n</function>\n{close_tag}\nAfter."
    );
    strip_complete_leaked_calls_text(&mut content);
    assert!(!content.contains("view_file"));
    assert!(content.contains("Before block.") && content.contains("After."));

    // Incomplete (unclosed) fragment survives for the nudge path
    let mut partial = format!("Working... {open_tag}\n<function=run_command>");
    let before = partial.clone();
    strip_complete_leaked_calls_text(&mut partial);
    assert_eq!(partial, before, "unclosed fragment must survive");

    // strip_leaked_tool_call_text truncates at the LAST marker, char-boundary safe
    let mut tail = format!("caf\u{e9} done {open_tag}\n<function=edit_file>trunc");
    strip_leaked_tool_call_text(&mut tail);
    assert!(tail.ends_with("caf\u{e9} done"), "got: {tail}");
}

// ---------------------------------------------------------------- v2.1.0 audit ports

#[test]
fn test_approval_gate_helpers_v2_1_0() {
    use agy_local_win::tools::{compute_approval_diff, is_file_modify_tool, needs_approval};

    // is_file_modify_tool classification (web v5.1.1 parity)
    assert!(is_file_modify_tool("create_file"));
    assert!(is_file_modify_tool("edit_file"));
    assert!(is_file_modify_tool("write"));
    assert!(is_file_modify_tool("delete_file"));
    assert!(!is_file_modify_tool("read_file"));
    assert!(!is_file_modify_tool("view_file"));
    assert!(!is_file_modify_tool("list_directory"));
    assert!(!is_file_modify_tool("run_command"));

    // needs_approval: standard mode gates file edits + shell; yolo does not
    assert!(needs_approval("standard", "create_file"));
    assert!(needs_approval("standard", "run_command"));
    assert!(needs_approval("standard", "send_command_input"));
    assert!(!needs_approval("standard", "read_file"));
    assert!(!needs_approval("standard", "list_directory"));
    assert!(!needs_approval("yolo", "create_file"));
    assert!(!needs_approval("yolo", "run_command"));

    // compute_approval_diff renders a unified diff for a create_file call
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("target.txt"),
        "line one\nline two\n",
    )
    .unwrap();
    let diff = compute_approval_diff(
        "edit_file",
        &json!({"path": "target.txt", "Target": "line two", "Replacement": "line 2 (edited)"}),
        &tmp.path().to_string_lossy(),
    );
    assert!(diff.contains("target.txt"), "diff header must name the file: {diff}");
    assert!(diff.contains("-line two"), "diff must show the removed line: {diff}");
    assert!(diff.contains("+line 2 (edited)"), "diff must show the added line: {diff}");

    // Diff for a brand-new file references /dev/null as the source
    let diff_new = compute_approval_diff(
        "create_file",
        &json!({"path": "fresh.txt", "content": "hello\n"}),
        &tmp.path().to_string_lossy(),
    );
    assert!(diff_new.contains("/dev/null"), "new-file diff must reference /dev/null: {diff_new}");
    assert!(diff_new.contains("+hello"), "new-file diff must show content: {diff_new}");
}

#[test]
fn test_approval_default_false_and_migration_v2_1_0() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("agy.db");

    // Simulate a pre-v2.1.0 database: old schema default + an existing yolo conversation
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversations (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace TEXT NOT NULL,
                backend TEXT NOT NULL DEFAULT 'primary',
                proxy_mode TEXT NOT NULL DEFAULT 'direct',
                model TEXT NOT NULL DEFAULT 'auto',
                persona_id TEXT NOT NULL DEFAULT 'default',
                reasoning_level TEXT NOT NULL DEFAULT '',
                lightweight INTEGER NOT NULL DEFAULT 1,
                allow_all_tools INTEGER NOT NULL DEFAULT 1,
                allow_outside_reads INTEGER NOT NULL DEFAULT 1,
                review_file_edits INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0,
                summary TEXT NOT NULL DEFAULT '',
                summary_updated_at REAL NOT NULL DEFAULT 0,
                resume_note TEXT NOT NULL DEFAULT '',
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );
            CREATE TABLE settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL
            );
            INSERT INTO conversations (id, title, workspace, created_at, updated_at)
            VALUES ('oldconv', 'Legacy', '/w', 1.0, 1.0);",
        )
        .unwrap();
    }

    // Opening through Database migrates the legacy conversation to allow_all_tools = 0
    let db = Database::open(&db_path).unwrap();
    let conv = db.get_conversation("oldconv").unwrap();
    assert!(!conv.allow_all_tools, "legacy yolo conversation must be migrated to standard mode");

    // The migration guard is recorded, and a second open never re-touches an
    // intentional later opt-in
    let _ = db.set_setting("allow_all_tools_default_migrated", &json!("true"));
    let conv2 = db
        .create_conversation("Opted In", "/w", "primary", "auto", "default", "", true, true, false)
        .unwrap();
    assert!(conv2.allow_all_tools);
    let db2 = Database::open(&db_path).unwrap();
    let still = db2.get_conversation(&conv2.id).unwrap();
    assert!(still.allow_all_tools, "post-migration opt-in must survive a reopen");

    // Fresh conversations default to safe (standard) mode
    let fresh = db2
        .create_conversation("Fresh", "/w", "primary", "auto", "default", "", false, true, false)
        .unwrap();
    assert!(!fresh.allow_all_tools);

    // Fork preserves the parent's approval flags
    let forked = db2.fork_conversation(&conv2.id).unwrap().unwrap();
    assert!(forked.allow_all_tools, "fork must preserve allow_all_tools");
    assert_eq!(forked.allow_outside_reads, conv2.allow_outside_reads);
    assert_eq!(forked.review_file_edits, conv2.review_file_edits);
}

static TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn test_files_api_confined_and_approval_roundtrip_v2_1_0() {
    let _env_guard = TEST_ENV_LOCK.lock().await;
    // M3 hermetic hygiene: clear AGY_* env pollution so confinement/cookie behavior
    // is deterministic regardless of the developer shell (web TestEnv parity).
    for (k, _) in std::env::vars().collect::<Vec<_>>() {
        if k.starts_with("AGY_") {
            std::env::remove_var(&k);
        }
    }

    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("inside.txt"), "inside workspace\n").unwrap();
    cfg.default_workspace = ws.clone();
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    // Login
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

    // M1: reads inside the workspace succeed
    let inside = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/files/read?path=inside.txt")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inside.status(), StatusCode::OK);

    // M1: absolute reads outside the workspace are refused (was unrestricted before v2.1.0)
    let outside = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/files/read?path=/etc/passwd")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(outside.status(), StatusCode::FORBIDDEN);

    // M1: writes outside the workspace are refused
    let write_out = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/files/write")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"path":"/tmp/agy-v210-escape.txt","content":"nope"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(write_out.status(), StatusCode::FORBIDDEN);

    // M1: writes inside the workspace succeed
    let write_in = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/files/write")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"path":"inside2.txt","content":"ok"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(write_in.status(), StatusCode::OK);

    // H1: conversation GET surfaces pending_approvals + running
    let conv_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"Approvals E2E"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let conv_v: Value = serde_json::from_slice(&axum::body::to_bytes(conv_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    let cid = conv_v["conversation"]["id"].as_str().unwrap().to_string();
    assert_eq!(conv_v["conversation"]["allow_all_tools"], json!(false), "new conv defaults to standard mode");

    let get_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/conversations/{cid}"))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    let get_v: Value = serde_json::from_slice(&axum::body::to_bytes(get_resp.into_body(), 256 * 1024).await.unwrap()).unwrap();
    assert_eq!(get_v["pending_approvals"], json!([]));
    assert_eq!(get_v["running"], json!(false));

    // H1: approvals list endpoint answers with the pending list
    let ap_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/conversations/{cid}/approvals"))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ap_resp.status(), StatusCode::OK);
    let ap_v: Value = serde_json::from_slice(&axum::body::to_bytes(ap_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(ap_v["pending"], json!([]));

    // H1: resolving an unknown approval is a 404 (roundtrip shape check)
    let resolve_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/approvals/doesnotexist")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"approved":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resolve_resp.status(), StatusCode::NOT_FOUND);

    // M2: session cookie is NOT Secure by default
    let cookie_str = login
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(!cookie_str.contains("Secure"), "default cookie must not carry Secure: {cookie_str}");
}

// ---------------------------------------------------------------------------
// v2.2.0 cold-start resume cap (ported from agy-local-web v5.1.2)
// ---------------------------------------------------------------------------

fn resume_msg(id: &str, role: &str, content: &str) -> Value {
    json!({"id": id, "role": role, "content": content, "tools": []})
}

#[test]
fn test_build_resume_history_cap_trims_oldest_messages() {
    // 40 messages, each ~500 chars (~150 tokens at 3.3 chars/tok). A small cap
    // must keep only the newest window and report the omission.
    // v2.2.11: msg m0 is the conversation ROOT (first user request) — it is
    // pinned verbatim and survives the cap (agy CLI INITIAL_USER_REQUEST parity).
    let msgs: Vec<Value> = (0..40)
        .map(|i| {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            resume_msg(&format!("m{i}"), role, &format!("msg {i} {}", "x".repeat(500)))
        })
        .collect();

    // Uncapped: everything replays verbatim.
    let (uncapped, uncapped_count, _) = build_resume_history(&msgs, None, 0);
    assert_eq!(uncapped_count, 40);
    assert!(uncapped.contains("msg 0"));
    assert!(uncapped.contains("msg 39"));
    assert!(!uncapped.contains("omitted"));

    // Capped at ~600 tokens (~2k chars): only the newest few messages fit.
    let cap_tokens = 600usize;
    let (capped, capped_count, capped_toks) = build_resume_history(&msgs, None, cap_tokens);
    assert!(capped.contains("msg 39"), "newest message must survive the cap");
    assert!(capped_count < 40, "older messages must be trimmed: {capped_count}");
    assert!(capped_toks <= cap_tokens + 600, "estimate must stay near the cap: {capped_toks}");
    assert!(capped.contains("msg 0 "), "root request must be pinned through the cap: {capped}");
    assert!(capped.contains("older message(s) omitted"), "omission note expected");
}

#[test]
fn test_build_resume_history_cap_preserves_compaction_snapshot() {
    // Anchor splices everything up to and including the anchored message into a
    // snapshot; the cold-start cap must ALWAYS keep that snapshot even when the
    // tail alone would exceed the cap.
    let mut msgs: Vec<Value> = Vec::new();
    for i in 0..6 {
        msgs.push(resume_msg(
            &format!("old{i}"),
            if i % 2 == 0 { "user" } else { "assistant" },
            &format!("old msg {i} {}", "a".repeat(400)),
        ));
    }
    let anchor_id = "old5";
    for i in 0..30 {
        msgs.push(resume_msg(
            &format!("new{i}"),
            if i % 2 == 0 { "user" } else { "assistant" },
            &format!("new msg {i} {}", "b".repeat(500)),
        ));
    }
    let anchor = json!({"after_msg_id": anchor_id, "summary": "STATE=v9-compacted"});

    // Small cap: the 30-message tail alone exceeds it, but the snapshot must
    // survive regardless (it is the compressed state of everything before it).
    // 1200 tokens * 3.3 = ~3960 chars, minus 420 wrapper reserve = ~3540 usable,
    // which fits the ~44-char snapshot plus several ~512-char tail messages.
    let (capped, capped_count, _) = build_resume_history(&msgs, Some(&anchor), 1200);
    assert!(capped.contains("STATE=v9-compacted"), "snapshot must always survive");
    assert!(capped.contains("new msg 29"), "newest message must survive");
    assert!(capped_count >= 1);
    // v2.2.11: the ROOT (first user request, old0) is pinned verbatim and
    // survives the anchor splice + cap; the other pre-anchor messages are still
    // replaced by the snapshot.
    assert!(capped.contains("old msg 0"), "root request pinned through anchor splice: {capped}");
    assert!(!capped.contains("old msg 1"), "non-root pre-anchor messages are replaced by the snapshot");
}

#[test]
fn test_resume_history_end_to_end_with_db_messages() {
    // Wire-level check: messages loaded from a real DB and filtered exactly the
    // way run_turn_loop filters them feed build_resume_history correctly.
    let tmp = TempDir::new().unwrap();
    let db = Database::open(&tmp.path().join("cold.db")).unwrap();
    let conv = db
        .create_conversation("Cold", "", "", "", "", "", false, false, false)
        .unwrap();
    let cid = conv.id.clone();

    let _ = db.add_message(&cid, "user", "first", "done").unwrap();
    for i in 0..5 {
        let _ = db
            .add_message(&cid, "assistant", &format!("reply {i}"), "done")
            .unwrap();
    }
    db.add_message(&cid, "assistant", "partial", "streaming").unwrap(); // excluded
    db.add_message(&cid, "assistant", "broken", "error").unwrap(); // excluded

    let history: Vec<Value> = db
        .get_messages(&cid)
        .iter()
        .filter(|m| m.status == "done" && (m.role == "user" || m.role == "assistant") && !m.content.trim().is_empty())
        .map(|m| json!({"id": m.id, "role": m.role, "content": m.content, "tools": m.tools}))
        .collect();
    assert_eq!(history.len(), 6);

    let (text, count, _) = build_resume_history(&history, None, 0);
    assert_eq!(count, 6);
    assert!(text.contains("first"));
    assert!(text.contains("reply 4"));
    assert!(!text.contains("partial"));
    assert!(!text.contains("broken"));
}

// ---------------------------------------------------------------------------
// v2.2.11 compaction preservation (ported from agy-local-web v5.3.3)
// ---------------------------------------------------------------------------

#[test]
fn test_compaction_digest_preserves_user_messages_verbatim_v2_2_11() {
    // v2.2.11: the compaction digest keeps USER messages verbatim (agy CLI
    // USER_MESSAGES parity), condenses assistant text, and reduces tool
    // outputs to one-line action-log markers.
    let middle = vec![
        json!({"role": "user", "content": "Please refactor the auth module to use argon2 and keep the session TTL at 3600 seconds"}),
        json!({"role": "assistant", "content": "I will refactor auth.rs now. The argon2 dependency needs adding to Cargo.toml with the rand feature."}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "edit_file", "arguments": "{}"}}]}),
        json!({"role": "tool", "tool_call_id": "c1", "content": "x".repeat(5000)}),
        json!({"role": "user", "content": "[LOOP-RECOVERY NOTICE] framework injected"}),
    ];
    let digest = build_compaction_digest(&middle);
    // User's own words survive verbatim.
    assert!(
        digest.contains("Please refactor the auth module to use argon2 and keep the session TTL at 3600 seconds"),
        "user message must be verbatim: {digest}"
    );
    assert!(digest.contains("<user_message>"), "user message wrapped in user_message tag: {digest}");
    // Framework-injected context is condensed to an action-log line (the raw
    // content must not appear as a verbatim <user_message> block).
    assert!(
        !digest.contains("<user_message>\n[LOOP-RECOVERY NOTICE]"),
        "framework context not verbatim: {digest}"
    );
    assert!(
        digest.contains("user: [LOOP-RECOVERY NOTICE]"),
        "framework context condensed to action log: {digest}"
    );
    // Assistant text condensed but present.
    assert!(digest.contains("argon2 dependency needs adding"), "assistant state kept: {digest}");
    // Tool output bulk omitted — only a size marker remains.
    assert!(!digest.contains("xxxxx"), "tool output bulk must be omitted: {digest}");
    assert!(digest.contains("tool_result("), "tool result marker kept: {digest}");
    assert!(digest.contains("call edit_file"), "tool call logged: {digest}");
    assert!(digest.contains("<action_log>"), "action log present: {digest}");
}

#[test]
fn test_rebuild_compacted_messages_preserves_root_and_system_v2_2_11() {
    // v2.2.11: rebuild always keeps [system, pinned root, snapshot, ack, tail];
    // the pinned root survives byte-for-byte.
    let sys = json!({"role": "system", "content": "SYS"});
    let root = json!({"role": "user", "content": format!("{INITIAL_REQUEST_MARKER}\nROOT TASK\n</initial_user_request>")});
    let tail = vec![json!({"role": "user", "content": "continue"})];
    let mut messages = vec![
        sys.clone(),
        root.clone(),
        json!({"role": "user", "content": "middle"}),
        json!({"role": "assistant", "content": "more middle"}),
        tail[0].clone(),
    ];
    rebuild_compacted_messages(&mut messages, &sys, Some(&root), "SUMMARY TEXT", &tail);
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0]["content"], json!("SYS"), "system prompt preserved");
    assert_eq!(messages[1], root, "pinned root preserved verbatim");
    assert!(messages[2]["content"].as_str().unwrap().contains("SUMMARY TEXT"));
    assert!(messages[2]["content"].as_str().unwrap().starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]"));
    assert_eq!(messages[3]["role"], json!("assistant"));
    assert_eq!(messages[4], tail[0], "tail preserved");

    // No-root variant: [system, snapshot, ack, tail]
    let mut messages2 = vec![sys.clone(), json!({"role": "user", "content": "x"}), json!({"role": "user", "content": "y"}), tail[0].clone()];
    rebuild_compacted_messages(&mut messages2, &sys, None, "S2", &tail);
    assert_eq!(messages2.len(), 4);
    assert_eq!(messages2[0]["content"], json!("SYS"));
    assert!(messages2[1]["content"].as_str().unwrap().contains("S2"));
    assert_eq!(messages2[3], tail[0]);

    // Empty summary selects the deterministic fallback text.
    let mut messages3 = vec![sys.clone(), json!({"role": "user", "content": "z"})];
    rebuild_compacted_messages(&mut messages3, &sys, None, "", &tail);
    assert!(
        messages3[1]["content"].as_str().unwrap().contains("operator-set compaction limit"),
        "fallback snapshot text used when no LLM summary: {messages3:?}"
    );

    // Orphaned tool results at the tail head are re-attached under a synthetic
    // assistant message (v5.0.8 web guard) instead of being dropped.
    let orphan_tail = vec![
        json!({"role": "tool", "tool_call_id": "t1", "content": "result"}),
        json!({"role": "user", "content": "next"}),
    ];
    let mut messages4 = vec![sys.clone(), json!({"role": "user", "content": "z"})];
    rebuild_compacted_messages(&mut messages4, &sys, None, "S4", &orphan_tail);
    // [sys, snapshot, ack, synthetic-assistant, tool, user]
    assert_eq!(messages4.len(), 6);
    assert_eq!(messages4[3]["role"], json!("assistant"));
    assert!(messages4[3]["tool_calls"].is_array());
    assert_eq!(messages4[4]["role"], json!("tool"));
    assert_eq!(messages4[5]["role"], json!("user"));
}

#[test]
fn test_cold_resume_cap_user_preference_pass_keeps_older_user_messages_v2_2_11() {
    // Layout: assistant intro, six SMALL user messages, one HUGE assistant
    // message, six more small user messages. The contiguous tail walk stops at
    // the huge message; the v2.2.11 user-preference pass must then reach back
    // and keep the older small USER messages that still fit (agy CLI
    // USER_MESSAGES parity), while the huge assistant message stays dropped.
    let mut msgs: Vec<Value> = Vec::new();
    msgs.push(resume_msg("a0", "assistant", "intro a0"));
    for i in 0..6 {
        msgs.push(resume_msg(&format!("u{i}"), "user", &format!("user msg {i}")));
    }
    msgs.push(resume_msg("huge", "assistant", &format!("huge {}", "z".repeat(3000))));
    for i in 6..12 {
        msgs.push(resume_msg(&format!("u{i}"), "user", &format!("user msg {i}")));
    }

    // Tiny cap: the tail keeps only the newest small user messages; the huge
    // assistant message blocks the contiguous walk.
    let (capped, _count, _toks) = build_resume_history(&msgs, None, 1_000);
    assert!(capped.contains("user msg 0"), "root user request pinned: {capped}");
    assert!(capped.contains("user msg 11"), "newest tail kept: {capped}");
    assert!(capped.contains("user msg 1"), "preference pass keeps older user msg 1: {capped}");
    assert!(capped.contains("user msg 5"), "preference pass keeps older user msg 5: {capped}");
    assert!(!capped.contains("zzzz"), "huge assistant message must stay dropped: {capped}");
    assert!(!capped.contains("intro a0"), "assistant intro dropped: {capped}");
}

// ---------- v2.2.2: backup-before-write (port of agy-local-web v5.1.4) ----------

#[tokio::test]
async fn test_file_backups_ops_api_and_lifecycle_v2_2_2() {
    let _env_guard = TEST_ENV_LOCK.lock().await;
    // Hermetic: backups_root() honors AGY_DATA_DIR; pin it to this test's temp dir.
    std::env::remove_var("AGY_WEB_DB_PATH");
    let tmp = TempDir::new().unwrap();
    std::env::set_var("AGY_DATA_DIR", tmp.path());

    let cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    let state = build_state(cfg).unwrap();
    let app = build_router(state.clone());

    // First login bootstraps the operator account and returns the session cookie.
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

    // Ops endpoint requires auth.
    let unauth = app
        .clone()
        .oneshot(Request::builder().uri("/api/ops/file-backups").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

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
            Request::builder()
                .uri("/api/ops/file-backups")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_bytes = axum::body::to_bytes(status_resp.into_body(), 64 * 1024).await.unwrap();
    let status_val: Value = serde_json::from_slice(&status_bytes).unwrap();
    assert_eq!(status_val["backup_sets_on_disk"].as_u64(), Some(1));
    assert_eq!(status_val["ledger_entries"].as_u64(), Some(1));

    // Fresh + unconfirmed: sweep keeps it.
    let sweep1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ops/file-backups/sweep")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sweep1.status(), StatusCode::OK);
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
            Request::builder()
                .method("POST")
                .uri("/api/ops/file-backups/sweep")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sweep2.status(), StatusCode::OK);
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
    assert!(agy_local_win::backups::turn_set_dir(&cid2, "turn9").is_dir());
    state.db.delete_conversation(&cid2).unwrap();
    let removed = agy_local_win::backups::purge_conversation(&state.db, &cid2);
    assert_eq!(removed, 1);
    assert!(!agy_local_win::backups::turn_set_dir(&cid2, "turn9").exists());

    std::env::remove_var("AGY_DATA_DIR");
}

// ---------- v2.2.3: hidden bookkeeping messages (port of agy-local-web v5.1.5/v5.1.6) ----------

#[test]
fn test_hidden_messages_ui_filtering_and_preservation_v2_2_3() {
    let tmp = TempDir::new().unwrap();
    let db = Database::open(&tmp.path().join("hidden.db")).unwrap();
    let conv = db
        .create_conversation("Hidden Test", "/tmp", "", "", "", "", false, true, false)
        .unwrap();
    let cid = conv.id.clone();

    // Visible pair + a hidden bookkeeping row (the LLM-authored in-context summary).
    db.add_message(&cid, "user", "do the thing", "done").unwrap();
    db.add_message(&cid, "assistant", "all done", "done").unwrap();
    let hidden = db
        .add_message_with_flags(&cid, "assistant", "SUMMARY: did the thing", "done", true)
        .unwrap();
    assert!(hidden.hidden, "hidden flag persisted on insert");

    // Full transcript (LLM context replay) INCLUDES the hidden row...
    let all = db.get_messages(&cid);
    assert_eq!(all.len(), 3);
    // ...but the UI-facing view excludes it.
    let visible = db.get_visible_messages(&cid);
    assert_eq!(visible.len(), 2);
    assert!(visible.iter().all(|m| !m.hidden));

    // Fork preserves the hidden flag so the forked transcript keeps its
    // bookkeeping rows intact for LLM context replay.
    let forked = db.fork_conversation(&cid).unwrap().unwrap();
    assert_eq!(db.get_messages(&forked.id).len(), 3, "fork keeps hidden rows");
    assert_eq!(db.get_visible_messages(&forked.id).len(), 2, "fork UI view excludes hidden rows");
    assert!(db.get_messages(&forked.id).iter().any(|m| m.hidden));

    // Regenerate deletes the last VISIBLE pair — and the hidden bookkeeping
    // row written after it (stale summaries must never be spliced into the
    // regenerated transcript).
    let prompt = db.regenerate_prepare(&cid).unwrap();
    assert_eq!(prompt.as_deref(), Some("do the thing"));
    let after = db.get_messages(&cid);
    assert!(
        after.is_empty(),
        "trailing hidden bookkeeping row removed with the regenerated turn, got {after:?}"
    );

    // An OLDER hidden row (written before the deleted pair) survives.
    db.add_message(&cid, "user", "older turn", "done").unwrap();
    let older_hidden = db
        .add_message_with_flags(&cid, "assistant", "older summary", "done", true)
        .unwrap();
    db.add_message(&cid, "assistant", "older reply", "done").unwrap();
    db.add_message(&cid, "user", "newer turn", "done").unwrap();
    db.add_message(&cid, "assistant", "newer reply", "done").unwrap();
    db.add_message_with_flags(&cid, "assistant", "newer summary", "done", true).unwrap();
    let prompt2 = db.regenerate_prepare(&cid).unwrap();
    assert_eq!(prompt2.as_deref(), Some("newer turn"));
    let after2 = db.get_messages(&cid);
    assert_eq!(after2.len(), 3, "earlier turn + its hidden row survive, got {after2:?}");
    assert_eq!(after2[0].content, "older turn");
    assert_eq!(after2[1].id, older_hidden.id, "older hidden row preserved by id");
    assert_eq!(after2[2].content, "older reply");

    // add_message (no flags) still defaults to visible.
    let plain = db.add_message(&cid, "user", "visible again", "done").unwrap();
    assert!(!plain.hidden);

    // The in-context summary request replays hidden rows into the transcript:
    // wire-level check mirroring refresh_conversation_summary's history filter.
    let history: Vec<Value> = db
        .get_messages(&cid)
        .iter()
        .filter(|m| m.status == "done" && (m.role == "user" || m.role == "assistant") && !m.content.trim().is_empty())
        .map(|m| json!({"id": m.id, "role": m.role, "content": m.content, "tools": m.tools}))
        .collect();
    let (text, _count, _est) = build_resume_history(&history, None, 0);
    assert!(text.contains("older summary"), "hidden row replays into resume history: {text}");
    assert!(!text.contains("newer summary"), "deleted hidden row stays gone: {text}");
}

// ---------------------------------------------------------------------------
// v2.2.5: anti-loop detection for streaming thinking output (port of
// agy-local-web v5.2.1)
// ---------------------------------------------------------------------------

#[test]
fn test_thinking_loop_detector_v2_2_5() {
    // Classic small-cycle repetition trap inside the 500-char window fires.
    let mut d = ThinkingLoopDetector::new();
    d.feed(&"Let me think about this. ".repeat(20));
    let info: LoopScanInfo = d.scan().expect("repetition trap must be detected");
    assert!(info.confidence >= LOOP_DETECTION_THRESHOLD, "got {info:?}");
    assert_eq!(info.cycle, 25);
    assert!(info.repeats >= 3);

    // Varied prose must NOT trigger.
    let mut d2 = ThinkingLoopDetector::new();
    let words = ["The", "quick", "brown", "fox", "jumps", "over", "lazy", "dogs", "while", "analyzing", "the", "code", "base", "carefully", "."];
    let mut text = String::new();
    let mut seed = 7u32;
    for _ in 0..300 {
        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
        text.push_str(words[(seed >> 16) as usize % words.len()]);
        text.push(' ');
    }
    d2.feed(&text);
    assert!(d2.scan().is_none(), "varied prose must not trip the detector");

    // Rolling window trims to LOOP_DETECTION_WINDOW chars.
    let mut d3 = ThinkingLoopDetector::new();
    for _ in 0..60 {
        d3.feed(&"abcdefghij".repeat(10));
    }
    assert!(d3.scan().is_some());

    // Recovery: after fresh (non-repeating) text arrives the loop clears.
    let mut d4 = ThinkingLoopDetector::new();
    d4.feed(&"I need to check I need to check ".repeat(15));
    assert!(d4.scan().is_some());
    d4.feed(" Actually, the fix is simple: update the config and rerun.");
    assert!(d4.scan().is_none(), "fresh text must clear the loop state");

    // reset() clears everything.
    let mut d5 = ThinkingLoopDetector::new();
    d5.feed(&"ab".repeat(150));
    assert!(d5.scan().is_some());
    d5.reset();
    assert!(d5.scan().is_none());
}

#[tokio::test]
async fn test_thinking_loop_detected_emits_banner_and_restart_notice_v2_2_5() {
    // Mock llama-server whose FIRST streaming round falls into a thinking
    // repetition trap and then issues a benign tool call; the SECOND round
    // asserts the hidden LOOP-RECOVERY notice reached the model and finishes.
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let call_count = Arc::new(AtomicUsize::new(0));
    let cc = call_count.clone();
    let saw_notice = Arc::new(AtomicBool::new(false));
    let sn = saw_notice.clone();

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
            Json(json!([{"id": 0, "n_ctx": 65536, "next_token": {"n_past": 10}}]))
        }))
        .route("/v1/models", get(|| async {
            Json(json!({"data": [{"id": "mock-model"}]}))
        }))
        .route("/v1/chat/completions", post({
            let cc = cc.clone();
            let sn = sn.clone();
            move |Json(req): Json<Value>| {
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
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(body))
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

    // Create conversation + send the looping prompt
    let conv_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"Loop Probe","reasoning_level":"xhigh"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let conv_v: Value = serde_json::from_slice(&axum::body::to_bytes(conv_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    let cid = conv_v["conversation"]["id"].as_str().unwrap().to_string();

    let chat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/chat", cid))
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"probe the loop detector"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    let call_count = Arc::new(AtomicUsize::new(0));
    let cc = call_count.clone();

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
            Json(json!([{"id": 0, "n_ctx": 65536, "next_token": {"n_past": 10}}]))
        }))
        .route("/v1/models", get(|| async {
            Json(json!({"data": [{"id": "mock-model"}]}))
        }))
        .route("/v1/chat/completions", post({
            let cc = cc.clone();
            move |Json(_req): Json<Value>| {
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
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(body))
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

    // Create conversation + send the prompt (allow_all_tools so the tool call runs).
    let conv_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"Steps Persist Probe","reasoning_level":"xhigh","allow_all_tools":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let conv_v: Value = serde_json::from_slice(&axum::body::to_bytes(conv_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    let cid = conv_v["conversation"]["id"].as_str().unwrap().to_string();

    let chat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/chat", cid))
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"declare a plan and read a file"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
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
}// ---------------------------------------------------------------------------
// v2.2.8: the <chat_visibility> prompt contract (port of agy-local-web v5.2.4)
// — mid-task turns stay silent in chat and the model emits its ONE
// user-facing response only on the final turn.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_chat_visibility_block_present_in_turn_prompt_v2_2_8() {
    let dir = TempDir::new().unwrap();
    let cfg = AppConfig::fresh(dir.path().to_path_buf());
    let cfg_arc = Arc::new(tokio::sync::Mutex::new(cfg.clone()));
    let db = Arc::new(Database::open(&cfg.db_path()).unwrap());
    let engine = Arc::new(EngineManager::new(cfg_arc.clone()));
    let runtime = agy_local_win::agent::AgentRuntime::new(db.clone(), cfg_arc, engine);

    let conv = db
        .create_conversation("Prompt contract", "/tmp", "primary", "", "", "medium", true, true, true)
        .unwrap();
    let prompt = runtime
        .build_turn_system_prompt(&conv, std::path::Path::new("/tmp"), false)
        .await;

    assert!(
        prompt.contains("<chat_visibility>"),
        "turn prompt must carry the <chat_visibility> block"
    );
    assert!(
        prompt.contains("stay SILENT in the chat"),
        "chat_visibility must mandate mid-task chat silence"
    );
    assert!(
        prompt.contains("Emit your ONE user-facing chat response only on the FINAL turn"),
        "chat_visibility must defer the user-facing response to the final turn"
    );
    assert!(
        prompt.contains("wasted compute"),
        "chat_visibility must frame mid-task chat as wasted compute"
    );
    // v2.2.12: the strengthened contract — explicit FINAL-turn gating.
    assert!(
        prompt.contains("after the LAST tool result"),
        "chat_visibility must pin the final response to after the last tool result"
    );
    assert!(
        prompt.contains("contract violation"),
        "chat_visibility must make text-only mid-task replies an explicit violation"
    );
    assert!(
        prompt.contains("redundant overhead"),
        "chat_visibility must explain the app streams progress live (mid-task chat is redundant)"
    );
    assert!(prompt.contains("</chat_visibility>"), "chat_visibility block must be closed");
    // Existing behavioural blocks must survive the insertion.
    assert!(prompt.contains("<epistemic_hygiene>"), "epistemic_hygiene must remain");
    assert!(prompt.contains("<plan_guidance>"), "plan_guidance must remain");
    assert!(prompt.contains("<section_formatting>"), "section_formatting must remain");
    assert!(prompt.contains("<output_hygiene>"), "output_hygiene must replace legacy conversation_title block");
    assert!(!prompt.contains("<conversation_title>"), "legacy conversation_title block must be removed");
}

// ---------------------------------------------------------------------------
// v2.2.9 duplicate-notification fix (port of agy-local-web v5.3.1).
//
// Bug: a completed turn could surface TWO notifications — the server-side /
// service-worker push carrying the LLM summary AND a page-level
// `new Notification("Antigravity Local", {body: <raw reply snippet>})` from
// notifyTurnDone (generic title + first snippet of the response). Fix: the
// page-level constructor notification is suppressed whenever a Web Push
// subscription exists, and the local-only fallback carries the server's
// "turn-" tag so a late push replaces it instead of stacking.
// ---------------------------------------------------------------------------

#[test]
fn test_notify_turn_done_dedupes_when_push_subscribed_v2_2_9() {
    let core_js = std::fs::read_to_string("static/js/core.js").unwrap();
    let auth_js = std::fs::read_to_string("static/js/auth.js").unwrap();
    let app_js = std::fs::read_to_string("static/app.js").unwrap();

    // The guard itself: notifyTurnDone must bail before constructing any
    // Notification while a push subscription is registered.
    let fn_start = core_js
        .find("function notifyTurnDone(preview)")
        .expect("notifyTurnDone must exist in static/js/core.js");
    let guard_at = core_js[fn_start..]
        .find("if (state.pushSubscribed) return;")
        .expect("notifyTurnDone must skip constructor notifications when push is subscribed");
    let ctor_at = core_js[fn_start..]
        .find("new Notification(")
        .expect("notifyTurnDone must keep the local-only constructor fallback");
    assert!(
        guard_at < ctor_at,
        "the pushSubscribed guard must precede the constructor Notification call"
    );

    // The fallback shares the server's tag namespace so a late Web Push
    // (tag "turn-<cid>") REPLACES it instead of stacking a second banner.
    let tail = &core_js[fn_start..(fn_start + 2000).min(core_js.len())];
    assert!(
        tail.contains("tag: `turn-${state.activeConvId || \"local\"}`"),
        "local-only fallback notification must carry the server turn tag"
    );

    // The subscription flag is tracked in state and refreshed at boot.
    assert!(core_js.contains("pushSubscribed: false"), "state must track pushSubscribed");
    assert!(
        auth_js.contains("state.pushSubscribed = subscribed;"),
        "syncPushUiState must record the subscription state"
    );
    assert!(
        auth_js.contains("async function refreshPushSubscriptionState()"),
        "a lightweight subscription refresh helper must exist"
    );
    assert!(
        app_js.contains("refreshPushSubscriptionState();"),
        "bootApp must refresh the subscription state at startup"
    );
}

#[test]
fn test_static_assets_cache_bumped_v84_modular() {
    let html = std::fs::read_to_string("static/index.html").unwrap();
    let sw = std::fs::read_to_string("static/sw.js").unwrap();

    assert!(sw.contains("const CACHE = \"agy-local-v84\""), "sw.js CACHE must be v84");
    for css in [
        "tokens",
        "primitives",
        "layout",
        "chat",
        "markdown",
        "activity",
        "composer",
        "drawer",
        "modals",
        "responsive",
    ] {
        let needle = format!("/static/css/{css}.css?v=84");
        assert!(html.contains(&needle), "index.html must reference {needle}");
        assert!(sw.contains(&needle), "sw.js SHELL must pin {needle}");
    }
    for js_mod in [
        "core",
        "markdown",
        "auth",
        "context-pill",
        "models",
        "conversations",
        "attachments",
        "tools-ui",
        "messages",
        "streaming",
        "composer",
        "drawers",
        "subagents",
        "workflows",
        "settings",
        "desktop-engine",
    ] {
        let needle = format!("/static/js/{js_mod}.js?v=84");
        assert!(html.contains(&needle), "index.html must reference {needle}");
        assert!(sw.contains(&needle), "sw.js SHELL must pin {needle}");
    }
    assert!(html.contains("src=\"/static/app.js?v=84\""), "index.html must reference app.js?v=84");
    assert!(sw.contains("\"/static/app.js?v=84\""), "sw.js SHELL must pin app.js?v=84");
    assert!(html.contains("id=\"desktop-engine-block\""), "Win desktop engine block must be preserved");
    assert!(html.contains("id=\"conn-probed-models\""), "Win probed model pills container must be preserved");
    assert!(html.contains("id=\"btn-open-model-manager\""), "Win model manager button must be preserved");
}

// ---------------------------------------------------------------------------
// v2.2.10: auto-start first plan step + file-changes card state persistence
// (ports of agy-local-web v5.3.2).
// ---------------------------------------------------------------------------

#[test]
fn test_auto_start_first_step_v2_2_10() {
    use agy_local_win::tools::{auto_start_first_step, PlanStep};

    // All-pending plan: the first row auto-starts and the title is reported.
    let rows = vec![
        PlanStep { title: "Survey Changes".into(), status: "pending".into() },
        PlanStep { title: "Apply Fixes".into(), status: "pending".into() },
    ];
    let (out, started) = auto_start_first_step(&rows);
    assert_eq!(out[0].status, "in_progress", "the first pending row starts");
    assert_eq!(out[1].status, "pending", "later rows stay pending");
    assert_eq!(started.as_deref(), Some("Survey Changes"), "the started title is reported");

    // An already-active plan is never touched.
    let active = vec![
        PlanStep { title: "Survey Changes".into(), status: "done".into() },
        PlanStep { title: "Apply Fixes".into(), status: "in_progress".into() },
        PlanStep { title: "Run Tests".into(), status: "pending".into() },
    ];
    let (out2, started2) = auto_start_first_step(&active);
    assert_eq!(out2, active, "an already-active plan is never modified");
    assert!(started2.is_none(), "no auto-start happens when a row is active");

    // A fully-closed plan is never re-opened.
    let closed = vec![
        PlanStep { title: "Survey Changes".into(), status: "done".into() },
        PlanStep { title: "Apply Fixes".into(), status: "skipped".into() },
    ];
    let (out3, started3) = auto_start_first_step(&closed);
    assert_eq!(out3, closed, "a fully-closed plan is never re-opened");
    assert!(started3.is_none());
}

#[test]
fn test_auto_start_prompt_and_schema_mention_v2_2_10() {
    let dir = TempDir::new().unwrap();
    let cfg = AppConfig::fresh(dir.path().to_path_buf());
    let cfg_arc = Arc::new(tokio::sync::Mutex::new(cfg.clone()));
    let db = Arc::new(Database::open(&cfg.db_path()).unwrap());
    let engine = Arc::new(EngineManager::new(cfg_arc.clone()));
    let runtime = agy_local_win::agent::AgentRuntime::new(db.clone(), cfg_arc, engine);

    let conv = db
        .create_conversation("Auto-start contract", "/tmp", "primary", "", "", "medium", true, true, true)
        .unwrap();
    let prompt = tokio::runtime::Runtime::new().unwrap().block_on(
        runtime.build_turn_system_prompt(&conv, std::path::Path::new("/tmp"), false),
    );
    assert!(
        prompt.contains("automatically starts the next `pending` step as `in_progress`"),
        "plan_guidance must tell the model update_steps auto-starts the next pending step"
    );

    let defs = agy_local_win::tools::openai_tool_definitions();
    let upd = defs
        .iter()
        .find(|d| d["function"]["name"].as_str() == Some("update_steps"))
        .expect("update_steps tool definition must exist");
    assert!(
        upd["function"]["description"]
            .as_str()
            .unwrap_or("")
            .contains("automatically starts the next `pending` step as `in_progress`"),
        "update_steps schema must document the auto-start behaviour"
    );
}

#[test]
fn test_file_changes_card_state_persistence_v2_2_10() {
    let tools_ui_js = std::fs::read_to_string("static/js/tools-ui.js").unwrap();
    let messages_js = std::fs::read_to_string("static/js/messages.js").unwrap();
    let streaming_js = std::fs::read_to_string("static/js/streaming.js").unwrap();

    // The card builder accepts per-chat/per-message opts and restores state.
    assert!(
        tools_ui_js.contains("function fcStateKey(cid, msgId)"),
        "fcStateKey helper must exist"
    );
    assert!(
        tools_ui_js.contains("function fcCardCollapsed(cid, msgId)"),
        "fcCardCollapsed helper must exist"
    );
    assert!(
        tools_ui_js.contains("agy_fc_"),
        "the localStorage key namespace must be agy_fc_<cid>_<msgId>"
    );
    assert!(
        tools_ui_js.contains("buildFileChangesCardEl(fcSeg, opts = {})"),
        "buildFileChangesCardEl must accept opts"
    );
    assert!(
        tools_ui_js.contains("if (fcCardCollapsed(fcCid, fcMsgId)) card.classList.add(\"is-collapsed\");"),
        "the card must restore the persisted collapsed state on build"
    );
    assert!(
        tools_ui_js.contains("fcCardSetCollapsed(fcCid, fcMsgId, nowCollapsed);"),
        "toggling must persist the new choice"
    );

    // v5.5.0 (port of agy-local-web 6e3efd5): file-changes card is deferred to turn
    // end and mounted via the shared mountFileChangesCard helper carrying cid+msgId.
    assert!(
        messages_js.contains("function mountFileChangesCard(wrap, fcSeg, cid, msgId)"),
        "the shared mountFileChangesCard helper must exist"
    );
    assert!(
        messages_js.contains("buildFileChangesCardEl(fcSeg, { cid: cid || state.activeConvId, msgId: msgId || \"\" })"),
        "mountFileChangesCard must build the card with the persisted cid+msgId identity"
    );
    assert!(
        streaming_js.contains("mountFileChangesCard(wrapEl, fcSeg, state.activeConvId, asstMsg.id || \"\");"),
        "the finalize handler must mount the deferred file-changes card with cid+msgId"
    );

    // The live SSE handler must defer rendering until the turn finishes.
    assert!(
        streaming_js.contains("Defer rendering the code-change table until the final turn finishes responding."),
        "the live SSE handler must not render the card mid-turn"
    );
    assert!(
        streaming_js.contains("wrapEl?.querySelector(\":scope > .fc-card\")?.remove();"),
        "the live SSE handler must drop any stale card while streaming"
    );
    assert!(
        streaming_js.contains("if (finalStatus === \"done\" || finalStatus === \"error\" || finalStatus === \"cancelled\")"),
        "the card must mount on any terminal final status"
    );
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
            Json(json!([{"id": 0, "n_ctx": 65536, "next_token": {"n_past": 10}}]))
        }))
        .route("/v1/models", get(|| async {
            Json(json!({"data": [{"id": "mock-model"}]}))
        }))
        .route("/v1/chat/completions", post(|| async {
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"single-encoded reply\"}}]}\n\n",
                "data: [DONE]\n\n"
            );
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from(body))
                .unwrap()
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

    let conv_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"SSE Encoding Probe"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let conv_v: Value = serde_json::from_slice(&axum::body::to_bytes(conv_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    let cid = conv_v["conversation"]["id"].as_str().unwrap().to_string();

    let chat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/chat", cid))
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"encoding check"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    let sse_text = String::from_utf8_lossy(&axum::body::to_bytes(chat_resp.into_body(), 1024 * 1024).await.unwrap()).to_string();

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
