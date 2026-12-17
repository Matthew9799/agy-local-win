//! Sanitization / stream-metadata / leaked-markup helper tests
//! (split out of the former tests/integration.rs god file).

use serde_json::json;

#[test]
fn test_stream_meta_parser_and_title_helpers() {
    use agy_local_win::agent::{
        format_clean_chat_title, parse_chat_meta_tag, strip_thinking_blocks, StreamMetaParser,
    };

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

#[test]
fn test_reasoning_template_parser_and_tool_helpers() {
    use agy_local_win::{
        engine::parse_reasoning_levels_from_template,
        tools::{detect_leaked_tool_call, finalize_steps, is_spurious_cancel_chunk, normalize_steps},
    };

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