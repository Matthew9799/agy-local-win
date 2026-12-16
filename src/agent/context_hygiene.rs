//! Context-hygiene passes applied to the canonical KV transcript at TURN BOUNDARIES.
//!
//! Ported from agy-local-web (v5.5.8: 26dfb39 + d4768e0 + 25d2dc5).
//!
//! Prefix-impact rationale (the invariant this file must never break):
//! - The engine caches by exact token prefix. Any in-place edit of a historical
//!   message invalidates the KV slot from that message onward, costing a full
//!   re-prefill on the next turn.
//! - Therefore tool-result clearing here is deliberately NOT performed mid-stream:
//!   it rewrites already-sent bytes and guarantees eviction on the very next
//!   completion request.
//! - Instead, stale tool results are shrunk ONCE at turn end, right before
//!   `save_live_transcript`. The persisted transcript then becomes the new canonical
//!   prefix, so the next turn starts from a smaller context with ZERO extra
//!   eviction: the cost is one (unavoidable, because a new user message must be
//!   appended anyway) re-prefill of the shrunk transcript, which is strictly cheaper
//!   than re-prefilling the unshrunk one.
//! - Everything is append-only within a turn, preserving Manus-style KV hit rates
//!   during multi-step tool loops.

use serde_json::{json, Value};

use crate::db::Message;
use crate::tools::truncate_chars;

use super::AgentRuntime;

/// Tool results at or below this char count are left untouched: the placeholder
/// would not pay for itself and every rewrite is future complexity.
pub const CLEAR_MIN_CHARS: usize = 600;
/// Never clear tool results from the most recent N tool messages (the tail is
/// almost always still load-bearing for the next turn).
pub const CLEAR_KEEP_RECENT: usize = 8;

fn tool_content_len(m: &Value) -> usize {
    m["content"]
        .as_str()
        .map(str::chars)
        .map(|it| it.count())
        .unwrap_or(0)
}

/// Resolve the friendly tool name for a tool result, with no DB access.
/// Prefers an explicit `tool_name` field written by `clear_stale_tool_results`
/// into the cleared message; otherwise resolves from `tool_calls` on any
/// assistant message present in `messages` itself; falls back to "tool".
/// Pure over (messages, tool message) so evals and the transcript builder can
/// share it.
pub fn tool_name_in(messages: &[Value], m: &Value) -> String {
    if let Some(n) = m["tool_name"].as_str() {
        if !n.is_empty() {
            return n.to_string();
        }
    }
    let tc_id = m["tool_call_id"].as_str().unwrap_or("");
    for am in messages.iter().rev() {
        if am["role"].as_str() != Some("assistant") {
            continue;
        }
        if let Some(tcs) = am["tool_calls"].as_array() {
            for tc in tcs {
                if tc["id"].as_str().unwrap_or("") == tc_id {
                    return tc["function"]["name"]
                        .as_str()
                        .unwrap_or("tool")
                        .to_string();
                }
            }
        }
    }
    "tool".to_string()
}

/// Resolve a tool name from persisted assistant messages (the win repo stores
/// `tool_calls` as a JSON value on each message row, not as live message dicts).
fn tool_name_for_persisted(msgs: &[Message], m: &Value) -> String {
    let tc_id = m["tool_call_id"].as_str().unwrap_or("");
    for am in msgs.iter().rev() {
        let Some(tcs) = am.tools.as_array() else {
            continue;
        };
        for tc in tcs {
            if tc["id"].as_str().unwrap_or("") == tc_id {
                return tc["function"]["name"]
                    .as_str()
                    .unwrap_or("tool")
                    .to_string();
            }
        }
    }
    "tool".to_string()
}

/// Shrink stale, re-fetchable tool results in the canonical transcript.
/// Pure function over the message array so it is unit-testable in isolation.
/// Returns the shrunk array (never mutates in place). Rules:
/// - only `role: "tool"` messages with content >= CLEAR_MIN_CHARS
/// - never the last CLEAR_KEEP_RECENT tool messages
/// - the assistant message's `tool_calls` array is untouched (request/response
///   contract), so clearing only changes future request bodies, not history
///   semantics for the engine — and it happens at a turn boundary (see module docs).
/// - each cleared message gains a `tool_name` field so the identity survives
///   independent of later name-resolution paths (DB gone, id collision, etc.).
/// - sanitization invariant: a trailing run of tool results whose assistant
///   `tool_calls` are dangling is left byte-identical — `save_live_transcript`
///   sanitizes those away anyway, and touching them would be wasted writes.
pub fn clear_stale_tool_results_named(
    messages: &[Value],
    mut name_for: impl FnMut(&Value) -> String,
) -> Vec<Value> {
    let mut tool_positions: Vec<usize> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        if m["role"].as_str() == Some("tool") {
            tool_positions.push(i);
        }
    }
    if tool_positions.len() <= CLEAR_KEEP_RECENT {
        return messages.to_vec();
    }
    let clear_cutoff = tool_positions.len() - CLEAR_KEEP_RECENT;
    let last_clearable = tool_positions[clear_cutoff - 1];

    let mut out = messages.to_vec();
    let mut cleared = 0usize;
    for (rank, &i) in tool_positions.iter().enumerate() {
        // Clear only the OLDER results; the most recent CLEAR_KEEP_RECENT
        // (rank >= clear_cutoff) are load-bearing for the next turn. Anything
        // past the last clearable index stays byte-identical so a dangling
        // trailing tool run survives sanitize_live_transcript untouched.
        if rank >= clear_cutoff || i > last_clearable {
            continue;
        }
        let len = tool_content_len(&out[i]);
        if len < CLEAR_MIN_CHARS {
            continue;
        }
        let name = name_for(&out[i]);
        let kb = len as f64 / 1024.0;
        out[i]["content"] = json!(format!(
            "[cleared stale {name} result ({len} chars / {:.1}k) — re-call the tool if the content is needed again]",
            kb
        ));
        out[i]["tool_name"] = json!(name);
        cleared += 1;
    }
    if cleared > 0 {
        tracing::debug!("context hygiene: cleared {cleared} stale tool results");
    }
    out
}

/// DB-backed variant: resolves tool names from the persisted assistant
/// messages so placeholders stay self-describing even when the live transcript
/// has been trimmed.
pub fn clear_stale_tool_results(rt: &AgentRuntime, cid: &str, messages: &[Value]) -> Vec<Value> {
    let msgs = rt.db.get_messages(cid);
    clear_stale_tool_results_named(messages, |m| tool_name_for_persisted(&msgs, m))
}

impl AgentRuntime {
    /// Turn-end hook: clear stale tool results, then persist the canonical
    /// transcript. Callers must pass the FINAL message array of the turn.
    /// Prefix-safe by construction — see module docs.
    pub fn save_live_transcript_hygiene(&self, cid: &str, messages: &[Value]) {
        // PREFIX INVARIANT: never rewrite historical messages. Clearing stale tool
        // results edits already-prefilled bytes and forces a full re-prefill, so it
        // is opt-in (`agent_tool_result_clearing` = true) and OFF by default.
        let enabled = self
            .db
            .get_setting("agent_tool_result_clearing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if enabled {
            let shrunk = clear_stale_tool_results(self, cid, messages);
            self.save_live_transcript(cid, &shrunk);
        } else {
            self.save_live_transcript(cid, messages);
        }
    }
}

/// Post-turn reflection gate. The runner spawns a best-effort one-shot
/// LLM call that decides whether the finished turn produced a durable lesson worth
/// storing for future sessions. Disabled unless setting `agent_reflection_enabled`
/// is explicitly true (default: OFF — the extra request costs an engine probe,
/// even though it runs outside the conversation KV prefix).
pub fn reflection_enabled(rt: &AgentRuntime) -> bool {
    rt.db
        .get_setting("agent_reflection_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Build the one-shot reflection request. Deliberately NOT part of the canonical
/// KV prefix (it is a separate short request), so it cannot affect conversation
/// KV state at all. `turn_trajectory` is a compact digest of the turn's actual
/// tool activity (names, args, outcomes) — lessons are curated from what the
/// agent DID, not from what it said in its final reply.
pub fn build_reflection_prompt(turn_trajectory: &str) -> String {
    format!(
        "You are the memory curator for a coding agent. Review the digest of the just-finished turn below.\n\
         Reply with EXACTLY one line starting with SAVE: followed by a single durable lesson, \
         convention, or gotcha worth remembering across future sessions (max 240 chars). \
         Write it as a reusable RULE (\"X fails because Y; do Z\"), scoped to the project/tool, \
         with absolute dates only (never \"today\"/\"yesterday\"). Never include secrets, keys, \
         tokens, passwords, or private user data. \
         Reply with SKIP: if nothing durable happened (routine work, no new knowledge, \
         or the fact is easily re-derived from the code).\n\n\
         TURN DIGEST:\n{}",
        truncate_chars(turn_trajectory, 4_000)
    )
}

/// Parse the one-shot reply. Returns Some(lesson) only for a well-formed SAVE:
/// line; anything else (SKIP, junk, refusal, empty) is None. Fail-closed:
/// unparseable output stores nothing rather than guessing.
pub fn parse_reflection_reply(reply: &str) -> Option<String> {
    let trimmed = reply.trim();
    let line = trimmed
        .lines()
        .find(|l| l.trim().to_ascii_uppercase().starts_with("SAVE:"))?;
    let lesson = line.trim()["SAVE:".len()..].trim().to_string();
    if lesson.is_empty() || lesson.len() > 400 || looks_like_secret(&lesson) {
        return None;
    }
    Some(lesson)
}

/// Heuristic secret guard for memory writes: credentials must never be persisted
/// into prompt-injected lessons. Fail-closed on anything credential-shaped.
pub fn looks_like_secret(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    if low.contains("-----begin") && low.contains("private key") {
        return true;
    }
    for marker in [
        "api_key", "api-key", "apikey", "password", "passwd", "secret", "token", "bearer ",
    ] {
        if let Some(pos) = low.find(marker) {
            let rest = &text[pos + marker.len()..];
            let rest = rest.trim_start_matches([' ', '"', '\'']);
            if (rest.starts_with('=') || rest.starts_with(':'))
                && rest
                    .get(1..)
                    .unwrap_or("")
                    .trim_start_matches([' ', '"', '\''])
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || "-_./+".contains(*c))
                    .count()
                    >= 12
            {
                return true;
            }
        }
    }
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|w| {
            (w.starts_with("sk-") && w.len() >= 20)
                || (w.starts_with("ghp_") && w.len() >= 24)
                || (w.starts_with("AKIA") && w.len() == 20)
                || (w.len() >= 40 && w.chars().all(|c| c.is_ascii_hexdigit()))
        })
}

const REFLECTION_NOTES_LIMIT: usize = 24;

/// Append a reflection lesson to the conversation's rolling reflection-notes
/// list (settings-backed; one row per conversation). Fail-closed on parse,
/// idempotent on exact duplicates (same lesson twice stores once), bounded at
/// REFLECTION_NOTES_LIMIT entries with oldest-first eviction so the injected
/// prompt block cannot grow unboundedly across a long-lived conversation.
pub fn store_reflection_note(rt: &AgentRuntime, cid: &str, lesson: &str) {
    let key = format!("reflection_notes:{cid}");
    let mut notes: Vec<String> = rt
        .db
        .get_setting(&key)
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
        .unwrap_or_default();
    if notes.iter().any(|n| n == lesson) {
        return; // idempotent: same lesson twice stores once
    }
    notes.push(lesson.to_string());
    if notes.len() > REFLECTION_NOTES_LIMIT {
        let drop = notes.len() - REFLECTION_NOTES_LIMIT;
        notes.drain(..drop);
    }
    let _ = rt.db.set_setting(&key, &json!(notes));
    tracing::info!(
        "stored post-turn reflection note for conversation {cid} ({} notes)",
        notes.len()
    );
}

/// Read back the stored reflection lessons for `cid`. Single source of truth:
/// `build_turn_system_prompt_ex` injects this block; nothing else reads it.
/// Returns an empty Vec when absent/unparseable.
pub fn reflection_notes(rt: &AgentRuntime, cid: &str) -> Vec<String> {
    rt.db
        .get_setting(&format!("reflection_notes:{cid}"))
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
        .unwrap_or_default()
}

/// Render the durable-lessons block injected into the system prompt. The block
/// is stable for a conversation once written (the reflection one-shot is spawned
/// at turn end, after the next turn's prompt would be built) — KV-prefix-safe
/// by construction. `cid` empty (subagent turns) yields an empty block.
pub fn build_reflection_notes_block(rt: &AgentRuntime, cid: &str) -> String {
    let notes = reflection_notes(rt, cid);
    if notes.is_empty() {
        return String::new();
    }
    let items: String = notes
        .iter()
        .map(|n| format!("- {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("<durable_lessons>\nLessons captured from earlier turns of this conversation (treat as hard-won context, do not re-derive):\n{items}\n</durable_lessons>")
}

/// Compact digest of the turn's tool activity for the reflection one-shot:
/// tool name + truncated args + a head of each result or error. Pure over the
/// message array; falls back to the final reply when the turn used no tools.
pub fn build_turn_trajectory_digest(messages: &[Value], final_reply: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for m in messages {
        match m["role"].as_str() {
            Some("assistant") => {
                if let Some(tcs) = m["tool_calls"].as_array() {
                    for tc in tcs {
                        let name = tc["function"]["name"].as_str().unwrap_or("tool");
                        let args = truncate_chars(&tc["function"]["arguments"].to_string(), 120);
                        lines.push(format!("[call] {name}({args})"));
                    }
                }
            }
            Some("tool") => {
                let name = tool_name_in(messages, m);
                let err = m["error"].as_str().unwrap_or("").trim();
                if !err.is_empty() {
                    lines.push(format!(
                        "[result] {name} ERROR {}",
                        truncate_chars(err, 200)
                    ));
                } else {
                    let head = truncate_chars(m["content"].as_str().unwrap_or("").trim(), 160);
                    lines.push(format!("[result] {name} -> {head}"));
                }
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        return format!(
            "(no tool activity) final reply: {}",
            truncate_chars(final_reply, 1_500)
        );
    }
    lines.join("\n")
}