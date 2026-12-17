//! Plan-steps framework tests: CRUD ops, status formatting, DB round-trip,
//! auto-start, and mid-turn sync reminders (split out of tests/integration.rs).

use serde_json::json;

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
    assert_eq!(agy_local_win::tools::reconcile_plan(&[], &rows).0.len(), 3);
    assert_eq!(agy_local_win::tools::reconcile_plan(&rows, &[]).0.len(), 3);
}

#[test]
fn test_format_plan_status_reports_authoritative_state_v2_2_4() {
    use agy_local_win::tools::{format_plan_status, normalize_steps};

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
    let dir = tempfile::TempDir::new().unwrap();
    let cfg = agy_local_win::config::AppConfig::fresh(dir.path().to_path_buf());
    let cfg_arc = std::sync::Arc::new(tokio::sync::Mutex::new(cfg.clone()));
    let db = std::sync::Arc::new(agy_local_win::db::Database::open(&cfg.db_path()).unwrap());
    let engine = std::sync::Arc::new(agy_local_win::engine::EngineManager::new(cfg_arc.clone()));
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
            .contains("auto-starts the next `pending` one"),
        "update_steps schema must document the auto-start behaviour"
    );
}