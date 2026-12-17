//! Resume-history / compaction-digest tests (split out of tests/integration.rs):
//! cold-start caps, compaction snapshot preservation, user-preference passes,
//! and rebuild invariants.

use agy_local_win::agent::{build_compaction_digest, build_resume_history, rebuild_compacted_messages, INITIAL_REQUEST_MARKER};
use serde_json::{json, Value};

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
    let tmp = tempfile::TempDir::new().unwrap();
    let db = agy_local_win::db::Database::open(&tmp.path().join("cold.db")).unwrap();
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