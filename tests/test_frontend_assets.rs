//! Frontend static-asset contract tests (split out of tests/integration.rs):
//! notifyTurnDone push dedup (v2.2.9), service-worker cache version pinning
//! (v2.2.10/v84), and file-changes card state persistence (v2.2.10).
//!
//! These assert against the checked-in static/ assets directly — they run from
//! the crate root, exactly as the tests did inside the integration.rs god file.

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
fn test_static_assets_cache_bumped_v85_modular() {
    let html = std::fs::read_to_string("static/index.html").unwrap();
    let sw = std::fs::read_to_string("static/sw.js").unwrap();

    assert!(sw.contains("const CACHE = \"agy-local-v85\""), "sw.js CACHE must be v85");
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
        let needle = format!("/static/css/{css}.css?v=85");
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
        let needle = format!("/static/js/{js_mod}.js?v=85");
        assert!(html.contains(&needle), "index.html must reference {needle}");
        assert!(sw.contains(&needle), "sw.js SHELL must pin {needle}");
    }
    assert!(html.contains("src=\"/static/app.js?v=85\""), "index.html must reference app.js?v=85");
    assert!(sw.contains("\"/static/app.js?v=85\""), "sw.js SHELL must pin app.js?v=85");
    assert!(html.contains("id=\"desktop-engine-block\""), "Win desktop engine block must be preserved");
    assert!(html.contains("id=\"conn-probed-models\""), "Win probed model pills container must be preserved");
    assert!(html.contains("id=\"btn-open-model-manager\""), "Win model manager button must be preserved");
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