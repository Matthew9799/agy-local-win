//! Approval-gate, sandbox, migration, hidden-messages, and loop-detector unit
//! tests (split out of tests/integration.rs).

use serde_json::json;
use tempfile::TempDir;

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
    use agy_local_win::db::Database;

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

#[test]
fn test_hidden_messages_ui_filtering_and_preservation_v2_2_3() {
    use agy_local_win::{agent::build_resume_history, db::Database};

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
    let history: Vec<serde_json::Value> = db
        .get_messages(&cid)
        .iter()
        .filter(|m| m.status == "done" && (m.role == "user" || m.role == "assistant") && !m.content.trim().is_empty())
        .map(|m| json!({"id": m.id, "role": m.role, "content": m.content, "tools": m.tools}))
        .collect();
    let (text, _count, _est) = build_resume_history(&history, None, 0);
    assert!(text.contains("older summary"), "hidden row replays into resume history: {text}");
    assert!(!text.contains("newer summary"), "deleted hidden row stays gone: {text}");
}

#[test]
fn test_thinking_loop_detector_v2_2_5() {
    use agy_local_win::agent::{LoopScanInfo, ThinkingLoopDetector, LOOP_DETECTION_THRESHOLD};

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