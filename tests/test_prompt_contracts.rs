//! Turn-prompt contract tests (split out of tests/integration.rs): the
//! <chat_visibility> block in the turn system prompt (v2.2.8).

use agy_local_win::{agent::AgentRuntime, config::AppConfig, db::Database, engine::EngineManager};
use std::sync::Arc;
use tempfile::TempDir;

#[tokio::test]
async fn test_chat_visibility_block_present_in_turn_prompt_v2_2_8() {
    let dir = TempDir::new().unwrap();
    let cfg = AppConfig::fresh(dir.path().to_path_buf());
    let cfg_arc = Arc::new(tokio::sync::Mutex::new(cfg.clone()));
    let db = Arc::new(Database::open(&cfg.db_path()).unwrap());
    let engine = Arc::new(EngineManager::new(cfg_arc.clone()));
    let runtime = AgentRuntime::new(db.clone(), cfg_arc, engine);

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