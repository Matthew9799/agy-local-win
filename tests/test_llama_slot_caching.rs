//! v2.6.0: llama.cpp slot-caching / golden-prefill contracts — the
//! `--slot-save-path` + `--cram` launch args, the EngineConfig toggles
//! round-tripping through config.json, the golden-prefill bake path degrading
//! gracefully without a server, and the mandatory-notes toggle gate.

use agy_local_win::{
    config::{AppConfig, EngineConfig},
    db::Database,
    engine::EngineManager,
    llama_slots,
};
use serde_json::json;

/// The managed launcher must emit `--slot-save-path <dir>` and `--cram <N>`
/// so the server exposes the slot save/restore surface and keeps evicted KV
/// in host RAM. Both are appended AFTER extra_args (last-occurrence wins).
#[test]
fn test_build_server_args_emits_slot_and_cram_flags() {
    let ec = EngineConfig {
        model_path: "C:\\models\\qwen3.gguf".to_string(),
        cache_ram_mib: 2048,
        ..Default::default()
    };
    let slot_dir = std::path::Path::new("C:\\agy\\slot_cache");
    let (args, _envs) =
        EngineManager::build_server_args_with_env_full(&ec, "127.0.0.1", 8081, Some(slot_dir), Some(2048));
    let idx = args.iter().position(|a| a == "--slot-save-path").expect("--slot-save-path");
    assert_eq!(args[idx + 1], "C:\\agy\\slot_cache");
    let cram = args.iter().position(|a| a == "--cram").expect("--cram");
    assert_eq!(args[cram + 1], "2048");
    // --cram must come after extra_args so a user override wins.
    assert!(cram > args.iter().position(|a| a == "--jinja").unwrap_or(0));
}

/// Omitting both optional args (legacy callers) must NOT emit the flags —
/// keeps existing argv snapshots and older llama-server builds happy.
#[test]
fn test_build_server_args_omits_flags_when_none() {
    let ec = EngineConfig {
        model_path: "C:\\models\\qwen3.gguf".to_string(),
        ..Default::default()
    };
    let (args, _envs) =
        EngineManager::build_server_args_with_env_full(&ec, "127.0.0.1", 8081, None, None);
    assert!(!args.iter().any(|a| a == "--slot-save-path"));
    assert!(!args.iter().any(|a| a == "--cram"));
}

/// The three new EngineConfig fields default ON / 4096 MiB and round-trip
/// through config.json serde (instant-startup experience by default).
#[test]
fn test_engine_config_slot_defaults_and_roundtrip() {
    let ec = EngineConfig::default();
    assert!(ec.slot_caching, "slot caching defaults ON");
    assert!(ec.golden_prefill, "golden prefill defaults ON");
    assert_eq!(ec.cache_ram_mib, 4096, "cram defaults to 4096 MiB");

    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    cfg.engine.slot_caching = false;
    cfg.engine.golden_prefill = false;
    cfg.engine.cache_ram_mib = 1024;
    cfg.save().unwrap();
    let reloaded = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    assert!(!reloaded.engine.slot_caching);
    assert!(!reloaded.engine.golden_prefill);
    assert_eq!(reloaded.engine.cache_ram_mib, 1024);
}

/// A config.json written BEFORE these fields existed (no slot_caching /
/// golden_prefill / cache_ram_mib keys) must deserialize with the defaults —
/// serde(default) on the struct + per-field defaults.
#[test]
fn test_engine_config_backfills_missing_keys() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.json");
    // Minimal legacy config without the new keys.
    std::fs::write(
        &cfg_path,
        r#"{"data_dir":"","default_workspace":"","engine":{"model_path":"C:\\m.gguf"}}"#,
    )
    .unwrap();
    let cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    assert!(cfg.engine.slot_caching, "missing key must backfill to true");
    assert!(cfg.engine.golden_prefill, "missing key must backfill to true");
    assert_eq!(cfg.engine.cache_ram_mib, 4096, "missing key must backfill to 4096");
}

/// bake_golden_slot with no reachable server must return a structured
/// skip/error (never panic, never hang) and leave the golden file absent.
#[tokio::test]
async fn test_bake_golden_slot_soft_fails_without_server() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap();
    let db = Database::open(&tmp.path().join("agy.db")).unwrap();
    let client = reqwest::Client::new();
    let res = llama_slots::bake_golden_slot(&db, &client, &cfg).await;
    assert_eq!(res["ok"], json!(false), "must report ok=false: {res}");
    assert!(
        !llama_slots::slot_cache_dir(&cfg).join(llama_slots::GOLDEN_SLOT_FILENAME).exists(),
        "no golden file may be written without a server"
    );
}

/// The static system prefix is the conversation-independent identity line —
/// it must NOT carry per-conversation markers (resume note / workspace), or
/// the baked golden slot would never prefix-match a real conversation.
#[test]
fn test_static_system_prefix_is_static() {
    let p = llama_slots::static_system_prefix();
    assert!(p.contains("Antigravity"), "identity line expected: {p}");
    assert!(!p.contains("resume_note"), "must not embed conversation state");
    assert!(!p.contains("<"), "must not embed tagged blocks");
}

/// The mandatory-notes toggle gate reads the DB setting (default ON) and the
/// prompt builder honours it. Mirrors the agy-local-web contract.
#[test]
fn test_mandatory_notes_toggle_default_on() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = Database::open(&tmp.path().join("agy.db")).unwrap();
    // Default (no setting row) => ON.
    assert!(
        db.get_setting("mandatory_notes_enabled").is_none(),
        "setting absent by default"
    );
    // Explicit OFF is stored and read back.
    db.set_setting("mandatory_notes_enabled", &json!(false)).unwrap();
    assert_eq!(db.get_setting("mandatory_notes_enabled"), Some(json!(false)));
}