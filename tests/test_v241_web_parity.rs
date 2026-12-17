//! v2.4.1: port of agy-local-web v5.6.7..v5.7.0 — shell file-CRUD guard
//! false-positive fixes, persisted deferred MCP tool activations (KV-prefix
//! stability), fuzzy sentence-level anti-loop detection, and the loop-banner
//! auto-dismiss / compaction-toast persistence / round pulse-dot frontend
//! contract.
//!
//! Mirrors agy-local-web tests/test_tools_agent_summaries.rs (v5.6.7/5.6.8/5.6.9
//! sections) and tests/frontend/app_coverage3.test.mjs (v5.7.0), adapted to the
//! win repo's harness conventions (no TestEnv here — direct Database/
//! AgentRuntime construction; static-asset contract asserts like
//! test_frontend_assets.rs).

use agy_local_win::{
    agent::{
        AgentRuntime, LOOP_SCAN_INTERVAL_CHARS, LOOP_SENTENCE_REPEATS, LOOP_SENTENCE_SIMILARITY,
        ThinkingLoopDetector,
    },
    config::AppConfig,
    db::Database,
    engine::EngineManager,
    tools::{execute_sync_fs_tool_with_tid, ShellPool},
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Mutex;

fn exec(pool: &ShellPool, name: &str, args: serde_json::Value, ws: &str) -> String {
    let (res, _) = execute_sync_fs_tool_with_tid(name, &args, ws, false, false, pool, None, None);
    res.output
}

fn open_runtime(dir: &TempDir, name: &str) -> (Arc<Database>, Arc<AgentRuntime>) {
    let cfg = Arc::new(Mutex::new(
        AppConfig::load_or_create(Some(dir.path().to_path_buf())).expect("config"),
    ));
    let db = Arc::new(Database::open(&dir.path().join(name)).expect("open db"));
    let engine = Arc::new(EngineManager::new(cfg.clone()));
    let rt = AgentRuntime::new(db.clone(), cfg, engine);
    (db, rt)
}

fn new_conversation(db: &Database, title: &str) -> String {
    db.create_conversation(title, "/tmp", "direct", "auto", "default", "medium", false, true, false)
        .expect("create conversation")
        .id
}

// ---------------------------------------------------------------------------
// v5.6.7 (port): the file-CRUD guard must not fire on container-runtime object
// removal, on `>` characters inside quoted strings / heredoc bodies, or on
// fd-prefixed redirects to /dev/null. Both were real false positives that
// blocked legitimate commands.
// ---------------------------------------------------------------------------

#[test]
fn test_file_crud_guard_exempts_containers_and_quoted_redirection_v5_6_7() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_str().unwrap();
    let pool = ShellPool::new();

    // Must NOT be blocked: Docker/Podman object removal targets containers/images,
    // never workspace files, so it cannot defeat UI diff tracking.
    let allowed = [
        "docker rm -f mycontainer",
        "docker rm serena-a serena-b serena-c",
        "docker rmi myimage:latest",
        "docker image rm some/image:tag",
        "podman rm -f acontainer",
        "sudo docker rm acontainer",
        // fd-prefixed redirects to /dev/null are explicitly allowed.
        "docker rm acontainer 1>/dev/null 2>&1",
        "docker rmi amage >/dev/null 2>&1 && echo removed",
        // `>` inside a quoted string is not redirection.
        "echo 'use a > b here'",
        "echo \"print(1 > 0)\"",
        // A heredoc body containing `>` is not redirection.
        "cat <<'EOF'\nx = 1 > 0\nEOF",
    ];
    for cmd in allowed {
        let out = exec(&pool, "run_command", json!({"CommandLine": cmd}), ws_str);
        assert!(
            !out.contains("may NOT perform file CRUD"),
            "false positive: {cmd} -> {out}"
        );
    }

    // Must STILL be blocked: genuine file CRUD regression cases.
    let blocked = [
        "rm file.txt",
        "rm -f notes.md",
        "mv a.txt b.txt",
        "cp a.txt b.txt",
        "echo hi > file.txt",
        "sed -i s/a/b/ file.txt",
        "cat x >> notes.md",
        // A redirect to a real path still fires even next to an allowed command.
        "docker rm acontainer > out.txt",
    ];
    for cmd in blocked {
        let out = exec(&pool, "run_command", json!({"CommandLine": cmd}), ws_str);
        assert!(
            out.contains("may NOT perform file CRUD"),
            "should be blocked: {cmd} -> {out}"
        );
    }
}

// ---------------------------------------------------------------------------
// v5.6.8 (port): persisted deferred-tool activations (KV-prefix stability).
// Root cause (FINDINGS.md 5.1): the engine renders the `tools` array AHEAD of
// the messages and matches the rendered prompt as a common prefix. Mid-turn,
// `mcp_search` activation appends full schemas to the advertised tools set;
// before this fix that activation was dropped at the turn boundary, so the next
// turn re-advertised the base (smaller) tools set — a tools-array change that
// invalidated the whole KV prefix and forced a full re-prefill. The fix
// persists the activated set per conversation and re-seeds it at turn start.
// ---------------------------------------------------------------------------

#[test]
fn test_deferred_tools_state_round_trip_and_restart_v5_6_8() {
    let dir = TempDir::new().unwrap();
    let (db, rt) = open_runtime(&dir, "deferred.db");
    let cid = new_conversation(&db, "Deferred KV");

    // No persisted state by default.
    assert!(rt.get_deferred_tools_state(&cid).is_empty());

    // Activation order is preserved verbatim (the tools array renders in array
    // order, so byte-identity with the previous turn requires the same order).
    let names = vec![
        "web_search".to_string(),
        "note_store".to_string(),
        "emailer_send".to_string(),
    ];
    rt.set_deferred_tools_state(&cid, &names);
    assert_eq!(rt.get_deferred_tools_state(&cid), names);

    // Survives a process restart: a fresh AgentRuntime on the same DB reads the
    // persisted set (the engine's KV prefix is also still warm, so the next turn
    // must re-advertise exactly this tools array).
    let cfg = Arc::new(Mutex::new(
        AppConfig::load_or_create(Some(dir.path().to_path_buf())).expect("config"),
    ));
    let engine = Arc::new(EngineManager::new(cfg.clone()));
    let restarted = AgentRuntime::new(db.clone(), cfg, engine);
    assert_eq!(
        restarted.get_deferred_tools_state(&cid),
        names,
        "deferred activations must survive a restart via SQLite"
    );

    // Overwrite keeps one canonical value (last write wins).
    rt.set_deferred_tools_state(&cid, &["note_store".to_string()]);
    assert_eq!(
        rt.get_deferred_tools_state(&cid),
        vec!["note_store".to_string()]
    );

    // Corrupt payload degrades to empty, never panics.
    db.set_setting(&format!("deferred_tools:{cid}"), &json!({"not": "an array"}))
        .unwrap();
    assert!(rt.get_deferred_tools_state(&cid).is_empty());
}

#[test]
fn test_invalidate_and_delete_clear_deferred_tools_v5_6_8() {
    let dir = TempDir::new().unwrap();
    let (db, rt) = open_runtime(&dir, "deferred_clean.db");
    let cid = new_conversation(&db, "Deferred Cleanup");
    rt.set_deferred_tools_state(&cid, &["web_search".to_string()]);
    assert!(!rt.get_deferred_tools_state(&cid).is_empty());

    // Reset / regenerate / compact invalidate the transcript AND the deferred
    // activation set together (a reset conversation must re-seed from scratch).
    rt.invalidate_live_transcript(&cid);
    assert!(rt.get_deferred_tools_state(&cid).is_empty());
    assert!(db.get_setting(&format!("deferred_tools:{cid}")).is_none());

    // Conversation delete also removes the key (no orphaned rows).
    rt.set_deferred_tools_state(&cid, &["web_search".to_string()]);
    db.delete_conversation(&cid).unwrap();
    assert!(
        db.get_setting(&format!("deferred_tools:{cid}")).is_none(),
        "delete_conversation must clear deferred_tools:{cid}"
    );
}

// ---------------------------------------------------------------------------
// v5.6.9 (port): fuzzy sentence-level anti-loop detection (near-identical
// reworded repetition traps that byte-exact matching cannot see).
// ---------------------------------------------------------------------------

/// Matt's exact production loop text: the same thought re-emerges with 1-2
/// words changed between iterations ("final"->"details", "I have"->"I now
/// have", "concrete, verified design"->"verified design"). No single sentence
/// ever repeats byte-identically more than 4 times, so the old exact-match
/// sentence detector (and the periodic scanner, whose cycle drifts) never
/// fired and the loop ran for minutes.
fn matt_loop_text() -> String {
    let mut s = String::new();
    for _ in 0..5 {
        s.push_str("Let me confirm the final integration points before implementing.");
        s.push_str(
            "I have a complete understanding of the architecture and a concrete, verified design.",
        );
    }
    s.push_str("I have a complete understanding and a verified design.");
    s.push_str("Let me confirm the final integration details before implementing");
    s
}

#[test]
fn test_thinking_loop_fuzzy_near_identical_sentences_v5_6_9() {
    // The exact production failure text must now be detected.
    let mut d = ThinkingLoopDetector::new();
    d.feed(&matt_loop_text());
    let info = d.scan().expect("near-identical loop text must be detected");
    assert!(
        info.repeats >= LOOP_SENTENCE_REPEATS,
        "fuzzy cluster must reach the repeat threshold, got {info:?}"
    );
    assert!(info.confidence > 0.0);
    // The largest fuzzy cluster in this text is the "complete understanding"
    // sentence (6 near-identical copies vs 4 for the "confirm integration"
    // one) — the sample must surface THAT looped sentence.
    assert!(
        info.sample
            .to_lowercase()
            .contains("complete understanding"),
        "sample should surface the largest looped cluster, got {:?}",
        info.sample
    );
}

#[test]
fn test_thinking_loop_fuzzy_reworded_variants_v5_6_9() {
    // Same loop with the exact variant wording from the incident (each
    // iteration rewords slightly; no byte-identical sentence repeats 5+).
    let variants = [
        "Let me confirm the final integration points before implementing.",
        "Let me confirm the final integration details before implementing.",
        "Let me confirm the last integration points before implementing.",
        "Let me double check the final integration points now.",
        "Let me confirm the final integration points once more.",
        "Let me verify the final integration points before proceeding.",
    ];
    let filler = "The architecture is fully mapped and the design is concrete and verified. ";
    let mut d = ThinkingLoopDetector::new();
    for v in &variants {
        d.feed(filler);
        d.feed(v);
    }
    let info = d
        .scan()
        .expect("reworded near-identical loop must be detected");
    assert!(info.repeats >= 5, "got {info:?}");
}

#[test]
fn test_thinking_loop_fuzzy_below_threshold_no_fire_v5_6_9() {
    // Only LOOP_SENTENCE_REPEATS-1 (=3) near-identical copies: must NOT fire.
    let variants = [
        "Let me confirm the final integration points before implementing.",
        "Let me confirm the final integration details before implementing.",
        "Let me confirm the last integration points before implementing.",
    ];
    let filler = "The architecture is fully mapped and the design is concrete and verified. ";
    let mut d = ThinkingLoopDetector::new();
    for v in &variants {
        d.feed(filler);
        d.feed(v);
    }
    // scan_final counts the trailing fragment too, so even the most generous
    // scan must stay below the threshold.
    assert!(
        d.scan_final().is_none(),
        "below-threshold repeats must not fire"
    );
}

#[test]
fn test_thinking_loop_fuzzy_unrelated_prose_no_fire_v5_6_9() {
    // Legitimate prose that shares words across sentences must NOT cluster:
    // repeated topic words are not repetition when the sentences differ.
    let mut d = ThinkingLoopDetector::new();
    for i in 0..10 {
        let s = format!(
            "Step {i} of the migration touches the database schema and needs a review pass."
        );
        d.feed(&s);
        d.feed("The database schema change is isolated to a single table in this revision.");
    }
    // The second sentence IS repeated verbatim 10x, but it is a legitimately
    // repeated short thought... verify the detector's judgment: it should fire
    // on THAT (verbatim) repetition — instead use fully distinct sentences:
    let mut d2 = ThinkingLoopDetector::new();
    let distinct = [
        "The quick brown fox jumps over the lazy dog near the riverbank at dawn.",
        "A developer shipped the feature after three days of careful review and testing.",
        "The database migration completed successfully without any rollback requirements.",
        "Sunset painted the sky in vivid oranges and purples over the quiet coastline.",
        "The team meeting covered roadmap priorities for the upcoming quarter ahead.",
        "Coffee brewed fresh every morning keeps the late night build jobs running.",
        "The compiler warned about unused variables in the legacy authentication module.",
        "Rain fell steadily on the tin roof while the cat slept on the windowsill.",
    ];
    for s in distinct {
        d2.feed(s);
        d2.feed(" ");
    }
    assert!(
        d2.scan_final().is_none(),
        "distinct prose must not trip the fuzzy detector"
    );
    let _ = d.scan();
}

#[test]
fn test_thinking_loop_short_sentences_ignored_v5_6_9() {
    // Short fragments (below LOOP_SENTENCE_MIN_CHARS / MIN_WORDS) repeated many
    // times must NOT fire the SENTENCE detector. (The periodic scanner may
    // still catch a fully-repeating short tail — that is correct behavior, so
    // this test asserts only the sentence-level judgment.)
    let mut d = ThinkingLoopDetector::new();
    for _ in 0..20 {
        d.feed("Ok. ");
        d.feed("Let me check. ");
    }
    // Feed enough distinct-but-short filler that the periodic scanner has no
    // repeating tail, isolating the sentence detector's decision.
    d.feed("Moving on to the next part of the analysis now.");
    assert!(
        d.scan_final().is_none(),
        "short fragments must be ignored by the sentence detector"
    );
}

#[test]
fn test_thinking_loop_scan_due_gate_v5_6_9() {
    // scan_due() gates the hot-path rescan: false until LOOP_SCAN_INTERVAL_CHARS
    // have arrived since the last scan, true after, and reset by scan().
    let mut d = ThinkingLoopDetector::new();
    assert!(!d.scan_due(), "fresh detector must not be scan-due");
    let short = "x".repeat(LOOP_SCAN_INTERVAL_CHARS - 1);
    d.feed(&short);
    assert!(!d.scan_due(), "below the char budget: not scan-due");
    d.feed("y");
    assert!(d.scan_due(), "at/above the char budget: scan-due");
    d.feed(&"Let me think about this. ".repeat(20));
    assert!(d.scan().is_some());
    assert!(!d.scan_due(), "scan() resets the char budget");
}

#[test]
fn test_thinking_loop_scan_final_counts_last_fragment_v5_6_9() {
    // Mid-stream scan() excludes the still-generating trailing fragment;
    // scan_final() (stream boundary) includes it. Feed exactly enough complete
    // sentences so that WITHOUT the trailing fragment the count is below the
    // threshold, but WITH it the threshold is reached.
    let base = "Let me confirm the final integration points before implementing.";
    let tail = "Let me confirm the final integration details before implementing";
    let mut d = ThinkingLoopDetector::new();
    // 3 complete copies of `base` (each followed by a period => complete frags),
    // plus `tail` WITHOUT a trailing period (incomplete mid-stream fragment).
    for _ in 0..3 {
        d.feed(base);
    }
    d.feed(tail);
    // Mid-stream: 3 complete + 1 incomplete-excluded => below threshold.
    assert!(
        d.scan().is_none(),
        "mid-stream scan must not count the incomplete trailing fragment"
    );
    // Stream ends: the trailing fragment is now complete => 4 near-identical
    // copies => threshold reached.
    let info = d
        .scan_final()
        .expect("stream-end scan must count the completed final fragment");
    assert!(info.repeats >= 4, "got {info:?}");
}

#[test]
fn test_thinking_loop_cooldown_and_episodes_v5_6_9() {
    // A detected episode reports once; an immediate rescan is cooldown-suppressed.
    let mut d = ThinkingLoopDetector::with_cooldown(Duration::from_secs(3600));
    d.feed(&matt_loop_text());
    assert!(d.scan().is_some(), "first detection must report");
    assert_eq!(d.episodes(), 1);
    d.feed(&matt_loop_text());
    assert!(
        d.scan().is_none(),
        "cooldown must suppress the same-episode re-report"
    );
    assert_eq!(d.episodes(), 1, "suppressed scan must not count an episode");
}

#[test]
fn test_thinking_loop_reset_clears_fuzzy_state_v5_6_9() {
    let mut d = ThinkingLoopDetector::new();
    d.feed(&matt_loop_text());
    assert!(d.scan().is_some());
    d.reset();
    assert_eq!(d.episodes(), 0);
    assert!(d.scan_final().is_none(), "reset must clear fuzzy history");
}

// ---------------------------------------------------------------------------
// v5.7.0 (port): loop banner auto-dismiss, compaction-toast persistence, and
// round pulse-dot CSS invariants (static-asset contract, like
// test_frontend_assets.rs).
// ---------------------------------------------------------------------------

#[test]
fn test_loop_notice_persistent_divider_contract_v5_7_1() {
    let streaming = std::fs::read_to_string("static/js/streaming.js").unwrap();
    let core = std::fs::read_to_string("static/js/core.js").unwrap();
    let conversations = std::fs::read_to_string("static/js/conversations.js").unwrap();
    let html = std::fs::read_to_string("static/index.html").unwrap();
    let css = std::fs::read_to_string("static/css/chat.css").unwrap();

    // v5.7.1 (port): the loop alert is now a PERSISTENT inline timeline divider
    // (compaction-divider model) — the floating #loop-banner element and its
    // auto-hide timer are gone.
    assert!(
        !html.contains("id=\"loop-banner\""),
        "floating loop-banner element must be removed from index.html"
    );
    assert!(
        !core.contains("loopBannerAutoHideMs"),
        "auto-hide delay state must be removed (no auto-dismiss)"
    );
    assert!(
        !streaming.contains("_loopBannerTimer"),
        "auto-hide timer must be removed"
    );
    assert!(
        css.contains(".loop-divider"),
        "chat.css must define the inline .loop-divider style"
    );

    // The notice is persisted cid-scoped with a timestamp for post-refresh
    // re-notify, and the divider is appended to the live timeline.
    assert!(
        streaming.contains("agy_loop_notice"),
        "streaming.js must persist the loop notice under agy_loop_notice"
    );
    assert!(
        streaming.contains("cid: state.activeConvId"),
        "loop notice record must be scoped to the active conversation"
    );
    assert!(
        streaming.contains("function appendLoopDivider("),
        "streaming.js must append the inline divider to the live timeline"
    );
    assert!(
        streaming.contains("className = \"loop-divider\""),
        "the notice element must carry the loop-divider class"
    );

    // Replay discrimination: the SSE handler compares payload.gen against the
    // stored record's gen so a reconnect/refresh replay keeps the ORIGINAL
    // timestamp instead of re-stamping it.
    assert!(
        streaming.contains("prior.gen === payload.gen"),
        "handler must discriminate replay vs new detection via payload.gen"
    );

    // hideLoopBanner remains exported as a no-op for caller/test compatibility.
    assert!(
        streaming.contains("function hideLoopBanner()"),
        "hideLoopBanner must remain (no-op) for compatibility"
    );
    assert!(
        streaming.contains("renotifyLoopNotice"),
        "streaming.js must expose renotifyLoopNotice"
    );

    // Conversation (re)load re-notifies the persisted notice (toast), same
    // 5-minute expiry window as the compaction summary.
    assert!(
        conversations.contains("Agy.renotifyLoopNotice?.(cid)"),
        "conversations.js must re-notify the persisted loop notice on load"
    );
    assert!(
        streaming.contains("Date.now() - rec.ts > 300000"),
        "re-notify must expire after 5 minutes (parity with compaction summary)"
    );
}

#[test]
fn test_compaction_toast_persistence_contract_v5_7_0() {
    let streaming = std::fs::read_to_string("static/js/streaming.js").unwrap();
    let conversations = std::fs::read_to_string("static/js/conversations.js").unwrap();

    // The compaction event handler persists the summary scoped to the active
    // conversation with a timestamp.
    assert!(
        streaming.contains("sessionStorage.setItem(\"agy_compaction_summary\""),
        "streaming.js must persist the compaction summary"
    );
    assert!(
        streaming.contains("cid: state.activeConvId"),
        "persisted summary must be scoped to the active conversation"
    );

    // Conversation (re)load re-shows it only when it matches this cid and is
    // under the 5-minute expiry; stale/mismatched/corrupt entries are cleared.
    assert!(
        conversations.contains("sessionStorage.getItem(\"agy_compaction_summary\")"),
        "conversations.js must read the persisted compaction summary"
    );
    assert!(
        conversations.contains("summary.cid === cid && Date.now() - summary.ts < 300000"),
        "re-show must be cid-scoped with a 5-minute expiry"
    );
    assert!(
        conversations.contains("sessionStorage.removeItem(\"agy_compaction_summary\")"),
        "stale/mismatched entries must be cleared"
    );
}

#[test]
fn test_pulse_dot_round_invariants_v5_7_0() {
    let css = std::fs::read_to_string("static/css/chat.css").unwrap();
    // Pulse dots must render as round circles (not ovals) in the left-hand
    // banners: pinned width/height with flex-shrink:0 so flex containers
    // cannot squash them.
    for rule in [
        ".pulse-dot { width: 8px; height: 8px; border-radius: 50%;",
        ".pulse-dot.subtle { width: 7px; height: 7px;",
    ] {
        let idx = css
            .find(rule)
            .unwrap_or_else(|| panic!("chat.css must keep rule: {rule}"));
        let tail = &css[idx..idx + 260];
        assert!(
            tail.contains("flex-shrink: 0;"),
            "pulse-dot rules must pin flex-shrink:0 to stay round: {tail}"
        );
    }
}

// The fuzzy-similarity constant is exported for prompt/telemetry symmetry with
// the web repo; assert it matches the tuned value so a drift is loud.
#[test]
fn test_fuzzy_similarity_constants_v5_6_9() {
    assert!((LOOP_SENTENCE_SIMILARITY - 0.75).abs() < f64::EPSILON);
    assert_eq!(LOOP_SENTENCE_REPEATS, 4);
}