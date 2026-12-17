//! Config / engine / hardware-optimizer / document-extractor / skills / DB
//! feature tests (split out of tests/integration.rs): config round-trip with
//! BOM, RDNA 3.5 presets, release-asset selection, DOCX/XLSX/PDF extraction.

use agy_local_win::{
    config::{AppConfig, EngineConfig},
    db::Database,
    engine::EngineManager,
    extract::extract_document_text,
    hardware::HardwareProfile,
    models::rdna35_presets,
    optimizer::recommend_engine_config,
    skills,
};
use serde_json::json;
use std::io::Write;
use tempfile::TempDir;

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
    assert!(!agy_local_win::auth::is_setup_complete(&db));
    agy_local_win::auth::setup_initial_user(&db, "matt", "secret99").unwrap();
    assert!(agy_local_win::auth::is_setup_complete(&db));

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
    let nxt = agy_local_win::server::compute_next_cron_run("*/15 * * * *").unwrap();
    assert!(nxt > 0.0);
}

#[test]
fn test_rdna35_presets_non_empty() {
    assert!(!rdna35_presets().is_empty());
}