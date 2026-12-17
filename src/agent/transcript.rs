//! Canonical KV-cache transcript persistence, cold-start resume history, and compaction state builders.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::db::Database;
use crate::tools::truncate_chars;
use crate::util::{lock_unpoison, now_ts};

use super::live_turn::LiveTurn;
use super::prompt::{INITIAL_REQUEST_MARKER, PUSH_SUMMARY_BOOKKEEPING_ASK};
use super::{AgentRuntime, ResolvedUpstream};

impl AgentRuntime {
    /// Load the canonical OpenAI message transcript for `cid` (hot memory cache
    /// first, then SQLite `live_transcript:{cid}`).
    pub fn load_live_transcript(&self, cid: &str) -> Option<Vec<Value>> {
        if let Some(hit) = lock_unpoison(&self.live_transcripts).get(cid).cloned() {
            if !hit.is_empty() && hit[0]["role"].as_str() == Some("system") {
                return Some(hit);
            }
        }
        let val = self.db.get_setting(&format!("live_transcript:{cid}"))?;
        let arr = val.as_array()?;
        if arr.is_empty() || arr[0]["role"].as_str() != Some("system") {
            return None;
        }
        let cloned = arr.clone();
        lock_unpoison(&self.live_transcripts).insert(cid.to_string(), cloned.clone());
        Some(cloned)
    }

    /// Persist the canonical OpenAI message transcript for `cid` after
    /// sanitizing any trailing dangling `tool_calls`.
    pub fn save_live_transcript(&self, cid: &str, messages: &[Value]) {
        let sanitized = sanitize_live_transcript(messages);
        if sanitized.is_empty() || sanitized[0]["role"].as_str() != Some("system") {
            return;
        }
        lock_unpoison(&self.live_transcripts).insert(cid.to_string(), sanitized.clone());
        let _ = self
            .db
            .set_setting(&format!("live_transcript:{cid}"), &json!(sanitized));
    }

    /// Invalidate cached and persisted canonical transcript (`/compact`, reset, regenerate, delete).
    /// v5.6.8 (port): also clears the persisted deferred-tool activation set so a
    /// reset conversation re-seeds from scratch instead of replaying stale
    /// activations onto a fresh KV prefix.
    pub fn invalidate_live_transcript(&self, cid: &str) {
        lock_unpoison(&self.live_transcripts).remove(cid);
        let _ = self.db.delete_setting(&format!("live_transcript:{cid}"));
        let _ = self.db.delete_setting(&format!("deferred_tools:{cid}"));
    }

    /// v5.6.8 (port): persist the names of deferred MCP tools activated during a
    /// turn so the NEXT turn re-advertises the SAME tools array (KV-prefix
    /// stability — tools render ahead of messages). Names are stored in
    /// ACTIVATION ORDER: the engine's tools array renders in array order, so
    /// byte-identity with the previous turn's final array requires preserving
    /// the order the tools were activated in (which may differ from sorted or
    /// catalog order).
    pub fn set_deferred_tools_state(&self, cid: &str, names: &[String]) {
        let _ = self
            .db
            .set_setting(&format!("deferred_tools:{cid}"), &json!(names));
    }

    /// v5.6.8 (port): load the persisted deferred-tool activation names for `cid`.
    /// Returns an empty vec when no row exists or the payload is corrupt.
    pub fn get_deferred_tools_state(&self, cid: &str) -> Vec<String> {
        let Some(val) = self.db.get_setting(&format!("deferred_tools:{cid}")) else {
            return Vec::new();
        };
        val.as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn perform_compaction(&self, cid: &str, upstream: &ResolvedUpstream) {
        let msgs = self.db.get_messages(cid);
        let completed: Vec<_> = msgs
            .into_iter()
            .filter(|m| m.status != "streaming")
            .collect();
        let Some(last_id) = completed.last().map(|m| m.id.clone()) else {
            return;
        };
        let root_id: Option<String> = completed
            .iter()
            .find(|m| m.role == "user" && !m.hidden)
            .or_else(|| completed.iter().find(|m| m.role == "user"))
            .map(|m| m.id.clone());
        let mut exclude = HashSet::new();
        if let Some(ref rid) = root_id {
            exclude.insert(rid.clone());
        }

        // Preserve all later verbatim user messages across /compact (merging prior anchors).
        let mut preserved_users: Vec<String> = Vec::new();
        let mut seen_users: HashSet<String> = HashSet::new();
        if let Some(prev_anchor) = self.db.get_setting(&format!("compaction_anchor:{cid}")) {
            if let Some(arr) = prev_anchor
                .get("preserved_user_messages")
                .and_then(|v| v.as_array())
            {
                for u in arr.iter().filter_map(|v| v.as_str()) {
                    let t = u.trim();
                    if !t.is_empty() && seen_users.insert(t.to_string()) {
                        preserved_users.push(t.to_string());
                    }
                }
            }
        }
        for m in &completed {
            if m.role != "user" || m.hidden {
                continue;
            }
            if root_id.as_deref() == Some(m.id.as_str()) {
                continue;
            }
            let content = m.content.trim();
            if !is_framework_injected_user_message(content) && seen_users.insert(content.to_string())
            {
                preserved_users.push(content.to_string());
            }
        }

        let (digest, _, _) = build_resume_history_from_db(&self.db, cid, &exclude, 24_000, true, 0);
        if digest.is_empty() && preserved_users.is_empty() {
            return;
        }
        let summary = if digest.is_empty() {
            String::new()
        } else {
            let prompt = format!(
                "The INITIAL USER REQUEST and all later user messages of this conversation are preserved verbatim separately and do NOT need repeating or summarizing.\n\
                 Produce a dense technical handoff snapshot of ONLY the work performed during the conversation (decisions, modified files, commands run, open bugs, verified outputs) for continuing it:\n\n{digest}"
            );
            self.one_shot_completion(upstream, &prompt, 1_500)
                .await
                .unwrap_or_else(|| truncate_chars(&digest, 6_000))
        };
        if let Err(e) = self.db.set_setting(
            &format!("compaction_anchor:{cid}"),
            &json!({
                "after_msg_id": last_id,
                "summary": summary,
                "preserved_user_messages": preserved_users,
                "ts": now_ts(),
            }),
        ) {
            // A failed anchor write means the next resume re-compacts from an
            // older point — degraded but not corrupt; surface it, don't crash.
            tracing::warn!("compaction: failed to persist anchor for {cid}: {e}");
        }
        self.invalidate_live_transcript(cid);
    }

    pub(super) async fn compact_turn_messages(
        &self,
        _cid: &str,
        turn: &Arc<LiveTurn>,
        upstream: &ResolvedUpstream,
        messages: &mut Vec<Value>,
    ) {
        let Some(sys) = messages.first().cloned() else {
            return;
        };
        let root = if messages.len() > 1 && is_pinned_root_message(&messages[1]) {
            Some(messages[1].clone())
        } else {
            None
        };
        let body_start = if root.is_some() { 2 } else { 1 };
        if messages.len() <= body_start + 4 {
            return;
        }
        let orig_split = messages.len().saturating_sub(4);
        let mut split_at = orig_split;
        while split_at > body_start && messages[split_at]["role"].as_str() == Some("tool") {
            split_at -= 1;
        }
        if split_at == body_start && messages[split_at]["role"].as_str() == Some("tool") {
            split_at = orig_split;
            while split_at < messages.len() && messages[split_at]["role"].as_str() == Some("tool") {
                split_at += 1;
            }
        }
        if split_at >= messages.len() || split_at <= body_start {
            return;
        }
        let old_tokens = estimate_messages_tokens(messages);
        turn.emit(
            "compaction",
            json!({"active": true, "mode": "auto", "detail": "Compacting mid-turn context…"}),
        )
        .await;

        let middle = &messages[body_start..split_at];
        let preserved_users = extract_preserved_user_messages(middle);
        let digest = build_compaction_digest(middle);
        if digest.trim().is_empty() && preserved_users.is_empty() {
            turn.emit("compaction", json!({"active": false, "mode": "auto"}))
                .await;
            return;
        }
        let summary = if digest.trim().is_empty() {
            "No intermediate tool/assistant work recorded before this point.".to_string()
        } else {
            let summary_prompt = format!(
                "You are compressing the work performed during an active coding session. The system prompt, INITIAL USER REQUEST, and all later user messages are preserved verbatim separately and do NOT need repeating or summarizing.\n\
                 Produce a dense factual checkpoint of ONLY the work performed in this middle section: files read/edited, commands run, exact task progress, decisions made, errors hit, and verified outputs.\n\
                 Keep every concrete identifier (paths, versions, commands, numbers). Omit pleasantries. Plain text, no preamble:\n\n{}",
                truncate_chars(&digest, 24_000)
            );
            self.one_shot_completion(upstream, &summary_prompt, 1_500)
                .await
                .unwrap_or_else(|| truncate_chars(&digest, 6_000))
        };

        let tail: Vec<Value> = messages[split_at..].to_vec();
        rebuild_compacted_messages_with_users(
            messages,
            &sys,
            root.as_ref(),
            &preserved_users,
            &summary,
            &tail,
        );
        let new_tokens = estimate_messages_tokens(messages);
        turn.emit(
            "compaction",
            json!({
                "active": false,
                "mode": "auto",
                "done": true,
                "old_tokens": old_tokens,
                "new_tokens": new_tokens,
            }),
        )
        .await;
    }
}

pub(super) fn estimate_messages_tokens(messages: &[Value]) -> usize {
    let chars: usize = messages
        .iter()
        .map(|m| {
            let mut n = m["content"].as_str().map_or(0, str::len);
            if let Some(Value::Array(tcs)) = m.get("tool_calls") {
                for tc in tcs {
                    n += 24;
                    n += tc["function"]["name"].as_str().map_or(0, str::len);
                    n += tc["function"]["arguments"].as_str().map_or(0, str::len);
                }
            }
            n
        })
        .sum();
    (chars as f64 / 3.5) as usize
}

fn estimate_msg_chars(m: &Value) -> usize {
    let mut n = 12;
    if let Some(tools) = m["tools"].as_array() {
        for t in tools {
            let args_val = if !t["args"].is_null() {
                &t["args"]
            } else {
                &t["arguments"]
            };
            n += t["name"].as_str().unwrap_or("tool").len()
                + args_val.to_string().len()
                + t["result"].as_str().unwrap_or("").len()
                + t["error"].as_str().unwrap_or("").len()
                + 12;
        }
    }
    n + m["content"].as_str().unwrap_or("").trim().len()
}

/// True when a `role: "user"` message was synthesized by the agent framework
/// rather than authored by the human user.
pub fn is_framework_injected_user_message(content: &str) -> bool {
    let trimmed = content.trim();
    trimmed.is_empty()
        || trimmed.starts_with("<prior_conversation_history>")
        || trimmed.contains("The user is resuming an existing conversation")
        || trimmed.starts_with("[LOOP-RECOVERY NOTICE]")
        || trimmed.starts_with("[BOOKKEEPING]")
        || trimmed.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]")
        || trimmed.starts_with("[COMPACTED STATE SNAPSHOT]")
        || trimmed.starts_with("System notice:")
        || trimmed.starts_with("[PLAN RE-ANCHOR]")
        || trimmed.starts_with(INITIAL_REQUEST_MARKER)
        || trimmed.starts_with("<preserved_user_messages>")
}

fn parse_embedded_user_messages(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<user_message>") {
        let after_open = &rest[start + "<user_message>".len()..];
        let Some(end) = after_open.find("</user_message>") else {
            break;
        };
        let inner = after_open[..end].trim();
        if !inner.is_empty() {
            out.push(inner.to_string());
        }
        rest = &after_open[end + "</user_message>".len()..];
    }
    out
}

fn unwrap_initial_request(content: &str) -> &str {
    let trimmed = content.trim();
    if let Some(rest) = trimmed.strip_prefix(INITIAL_REQUEST_MARKER) {
        if let Some(inner) = rest.strip_suffix("</initial_user_request>") {
            return inner.trim();
        }
        return rest.trim();
    }
    trimmed
}

/// Extract all real user messages from `middle` in chronological order,
/// carrying forward any `<user_message>` blocks already preserved by earlier compactions.
pub fn extract_preserved_user_messages(middle: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for m in middle {
        if m["role"].as_str() != Some("user") {
            continue;
        }
        let content = m["content"].as_str().unwrap_or("").trim();
        if content.is_empty() {
            continue;
        }
        if content.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]")
            || content.starts_with("[COMPACTED STATE SNAPSHOT]")
            || content.starts_with("<preserved_user_messages>")
        {
            for u in parse_embedded_user_messages(content) {
                if seen.insert(u.clone()) {
                    out.push(u);
                }
            }
            continue;
        }
        if !is_framework_injected_user_message(content) && seen.insert(content.to_string()) {
            out.push(content.to_string());
        }
    }
    out
}

fn strip_preserved_user_messages_block(content: &str) -> String {
    if let (Some(start), Some(end)) = (
        content.find("<preserved_user_messages>"),
        content.rfind("</preserved_user_messages>"),
    ) {
        if end >= start {
            let after = end + "</preserved_user_messages>".len();
            if after <= content.len() {
                return format!("{}{}", content[..start].trim(), content[after..].trim())
                    .trim()
                    .to_string();
            }
        }
    }
    content.trim().to_string()
}

/// Build preservation-tiered digest of a compacted middle section.
pub fn build_compaction_digest(middle: &[Value]) -> String {
    let mut digest_parts: Vec<String> = Vec::new();
    let mut action_log: Vec<String> = Vec::new();
    for m in middle {
        let role = m["role"].as_str().unwrap_or("");
        let content = m["content"].as_str().unwrap_or("").trim();
        match role {
            "user" => {
                if content.is_empty() {
                    continue;
                }
                if content.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]")
                    || content.starts_with("[COMPACTED STATE SNAPSHOT]")
                {
                    let work_only = strip_preserved_user_messages_block(content);
                    if !work_only.is_empty() {
                        digest_parts.push(format!(
                            "prior_compacted_work: {}",
                            truncate_chars(&work_only, 2_000)
                        ));
                    }
                } else if is_framework_injected_user_message(content) {
                    action_log.push(format!("user: {}", truncate_chars(content, 160)));
                } else {
                    digest_parts.push(format!("<user_message>\n{content}\n</user_message>"));
                }
            }
            "assistant" => {
                if !content.is_empty() {
                    digest_parts.push(format!("assistant: {}", truncate_chars(content, 500)));
                }
                if let Some(tcs) = m["tool_calls"].as_array() {
                    for tc in tcs {
                        let name = tc["function"]["name"].as_str().unwrap_or("tool");
                        let raw_args = tc["function"]["arguments"].as_str().unwrap_or("").trim();
                        if raw_args.is_empty() || raw_args == "{}" {
                            action_log.push(format!("call {name}"));
                        } else {
                            let one_line = raw_args.replace(['\n', '\r'], " ");
                            action_log.push(format!(
                                "call {name}({})",
                                truncate_chars(&one_line, 160)
                            ));
                        }
                    }
                }
            }
            "tool" => {
                let len = content.chars().count();
                if content.starts_with("Error:")
                    || content.starts_with("Denied")
                    || content.contains("ExitCode:")
                {
                    let first_line = content.lines().next().unwrap_or("").trim();
                    action_log.push(format!(
                        "tool_result({len} chars, {})",
                        truncate_chars(first_line, 120)
                    ));
                } else {
                    action_log.push(format!("tool_result({len} chars)"));
                }
            }
            _ => {}
        }
    }
    if !action_log.is_empty() {
        let log = action_log.join("; ");
        digest_parts.push(format!("<action_log>\n{}\n</action_log>", truncate_chars(&log, 4_000)));
    }
    digest_parts.join("\n\n")
}

/// Format a compaction snapshot body combining verbatim preserved user messages
/// (if any) with the compacted work summary.
pub fn format_compacted_snapshot_body(
    header: &str,
    preserved_users: &[String],
    summary: &str,
) -> String {
    let eff_summary = if summary.trim().is_empty() && preserved_users.is_empty() {
        "Prior middle conversation steps were compacted to fit within the operator-set compaction limit. See the preserved initial request above and recent context below."
    } else {
        summary.trim()
    };
    if preserved_users.is_empty() {
        return format!("{header}\n{eff_summary}");
    }
    let user_blocks: String = preserved_users
        .iter()
        .map(|u| format!("<user_message>\n{u}\n</user_message>"))
        .collect::<Vec<_>>()
        .join("\n\n");
    if eff_summary.is_empty() {
        format!("{header}\n<preserved_user_messages>\n{user_blocks}\n</preserved_user_messages>")
    } else {
        format!(
            "{header}\n<preserved_user_messages>\n{user_blocks}\n</preserved_user_messages>\n\n<compacted_work_summary>\n{eff_summary}\n</compacted_work_summary>"
        )
    }
}

pub fn rebuild_compacted_messages(
    messages: &mut Vec<Value>,
    sys: &Value,
    root: Option<&Value>,
    summary: &str,
    tail: &[Value],
) {
    rebuild_compacted_messages_with_users(messages, sys, root, &[], summary, tail);
}

pub fn rebuild_compacted_messages_with_users(
    messages: &mut Vec<Value>,
    sys: &Value,
    root: Option<&Value>,
    preserved_users: &[String],
    summary: &str,
    tail: &[Value],
) {
    let root_raw = root
        .and_then(|r| r["content"].as_str())
        .map(unwrap_initial_request)
        .unwrap_or("");
    let filtered_users: Vec<String> = preserved_users
        .iter()
        .map(|u| u.trim())
        .filter(|u| !u.is_empty() && *u != root_raw)
        .map(str::to_string)
        .collect();
    let snapshot_content = format_compacted_snapshot_body(
        "[MID-TURN COMPACTED CONTEXT SNAPSHOT]",
        &filtered_users,
        summary,
    );

    messages.clear();
    messages.push(sys.clone());
    if let Some(root) = root {
        messages.push(root.clone());
    }
    messages.push(json!({
        "role": "user",
        "content": snapshot_content,
    }));
    messages.push(json!({
        "role": "assistant",
        "content": "Understood. Continuing work seamlessly from this compacted state."
    }));
    if tail.first().and_then(|m| m["role"].as_str()) == Some("tool") {
        let orphan_count = tail
            .iter()
            .take_while(|m| m["role"].as_str() == Some("tool"))
            .count();
        let synthetic_calls: Vec<Value> = tail[..orphan_count]
            .iter()
            .map(|m| {
                json!({
                    "id": m["tool_call_id"].as_str().unwrap_or("compacted"),
                    "type": "function",
                    "function": {"name": "context_note", "arguments": "{}"}
                })
            })
            .collect();
        messages.push(json!({
            "role": "assistant",
            "content": "(pre-compaction tool results retained for continuity)",
            "tool_calls": synthetic_calls
        }));
        messages.extend(tail.iter().take(orphan_count).cloned());
        messages.extend(tail.iter().skip(orphan_count).cloned());
    } else {
        messages.extend(tail.iter().cloned());
    }
}

/// Build cold-start resume history from a pre-filtered message list and optional compaction anchor.
pub fn build_resume_history(
    msgs: &[Value],
    anchor: Option<&Value>,
    cold_start_cap_tokens: usize,
) -> (String, usize, usize) {
    let mut working: Vec<Value> = msgs.to_vec();
    let root_msg: Option<Value> = working
        .iter()
        .find(|m| m["role"].as_str() == Some("user"))
        .filter(|m| !m["content"].as_str().unwrap_or("").trim().is_empty())
        .cloned();
    if let Some(ref rm) = root_msg {
        if let Some(rid) = rm["id"].as_str() {
            working.retain(|m| m["id"].as_str() != Some(rid));
        }
    }
    if let Some(a) = anchor {
        if let (Some(aid), Some(sum)) = (
            a.get("after_msg_id").and_then(|v| v.as_str()),
            a.get("summary").and_then(|v| v.as_str()),
        ) {
            if let Some(pos) = working.iter().position(|m| m["id"].as_str() == Some(aid)) {
                let mut preserved: Vec<String> = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                if let Some(arr) = a.get("preserved_user_messages").and_then(|v| v.as_array()) {
                    for u in arr.iter().filter_map(|v| v.as_str()) {
                        let t = u.trim();
                        if !t.is_empty() && seen.insert(t.to_string()) {
                            preserved.push(t.to_string());
                        }
                    }
                } else {
                    for m in &working[..=pos] {
                        if m["role"].as_str() != Some("user") {
                            continue;
                        }
                        let c = m["content"].as_str().unwrap_or("").trim();
                        if !is_framework_injected_user_message(c) && seen.insert(c.to_string()) {
                            preserved.push(c.to_string());
                        }
                    }
                }
                let snapshot_text = format_compacted_snapshot_body(
                    "[COMPACTED STATE SNAPSHOT]",
                    &preserved,
                    sum,
                );
                let mut sliced = vec![json!({
                    "role": "assistant",
                    "content": snapshot_text,
                    "tools": [],
                })];
                sliced.extend(working.into_iter().skip(pos + 1));
                working = sliced;
            }
        }
    }

    if working.is_empty() {
        if let Some(rm) = root_msg {
            let block = format!("### USER\n{}", rm["content"].as_str().unwrap_or("").trim());
            let full = format!(
                "The user is resuming an existing conversation. Below is the prior conversation history (1 message(s)). Continue naturally from this context without repeating prior answers.\n\n<prior_conversation_history>\n{block}\n</prior_conversation_history>"
            );
            let est_toks = (full.len() as f64 / 3.3) as usize;
            return (full, 1, est_toks);
        }
        return (String::new(), 0, 0);
    }
    let total_for_omission = working.len() + if root_msg.is_some() { 1 } else { 0 };

    if cold_start_cap_tokens == 0 {
        if let Some(rm) = root_msg.clone() {
            working.insert(0, rm);
        }
    } else {
        const CHARS_PER_TOK: f64 = 3.3;
        let cap_chars = (((cold_start_cap_tokens as f64) * CHARS_PER_TOK) as usize).saturating_sub(420);
        let anchor_present = working.len() > 1
            && working[0]["role"].as_str() == Some("assistant")
            && working[0]["content"]
                .as_str()
                .unwrap_or("")
                .starts_with("[COMPACTED STATE SNAPSHOT]");
        let mut used = 0usize;
        if let Some(ref rm) = root_msg {
            used += estimate_msg_chars(rm) + 4;
        }
        if anchor_present {
            used += estimate_msg_chars(&working[0]) + 4;
        }
        // Walk only the post-anchor slice in reverse (never skipping the newest item).
        let tail_slice = if anchor_present { &working[1..] } else { &working[..] };
        let mut kept_tail = 0usize;
        for m in tail_slice.iter().rev() {
            let block = estimate_msg_chars(m) + 4;
            if used + block > cap_chars {
                break;
            }
            used += block;
            kept_tail += 1;
        }
        let keep_from = working.len().saturating_sub(kept_tail);
        let mut trimmed: Vec<Value> = Vec::new();
        if let Some(ref rm) = root_msg {
            trimmed.push(rm.clone());
        }
        if anchor_present {
            trimmed.push(working[0].clone());
        }
        if keep_from < working.len() {
            trimmed.extend_from_slice(&working[keep_from..]);
        }
        if kept_tail > 0 {
            let body_start = if anchor_present { 1 } else { 0 };
            let dropped = &working[body_start..keep_from];
            let mut extra: Vec<Value> = Vec::new();
            let mut extra_used = 0usize;
            for m in dropped.iter().rev() {
                if m["role"].as_str() != Some("user") {
                    continue;
                }
                let block = estimate_msg_chars(m) + 4;
                if used + extra_used + block > cap_chars {
                    break;
                }
                extra_used += block;
                extra.push(m.clone());
            }
            if !extra.is_empty() {
                extra.reverse();
                let insert_at = trimmed.len().saturating_sub(kept_tail);
                for (i, m) in extra.into_iter().enumerate() {
                    trimmed.insert(insert_at + i, m);
                }
            }
        }
        if !trimmed.is_empty() {
            working = std::mem::take(&mut trimmed);
        }
    }

    let chars_per_tok = 3.3f64;
    let selected: Vec<String> = working
        .iter()
        .map(|m| {
            let role = if m["role"].as_str() == Some("user") {
                "USER"
            } else {
                "ASSISTANT"
            };
            let mut parts = vec![format!("### {role}")];
            if let Some(tools) = m["tools"].as_array() {
                for t in tools {
                    let tname = t["name"].as_str().unwrap_or("tool");
                    let targs = if !t["args"].is_null() {
                        t["args"].to_string()
                    } else {
                        t["arguments"].to_string()
                    };
                    let tres = t["result"].as_str().unwrap_or("");
                    let terr = t["error"].as_str().unwrap_or("");
                    let mut line = format!("[Tool `{tname}` args={targs}");
                    if !tres.is_empty() {
                        line.push_str(&format!(" -> {tres}"));
                    }
                    if !terr.is_empty() {
                        line.push_str(&format!(" ERROR={terr}"));
                    }
                    line.push(']');
                    parts.push(line);
                }
            }
            let content = m["content"].as_str().unwrap_or("").trim();
            if !content.is_empty() {
                parts.push(content.to_string());
            }
            parts.join("\n")
        })
        .collect();
    let count = selected.len();
    let omitted = total_for_omission.saturating_sub(count);
    let omit_note = if omitted > 0 {
        format!(", {omitted} older message(s) omitted to stay under the cold-start compaction cap")
    } else {
        String::new()
    };
    let full = format!(
        "The user is resuming an existing conversation. Below is the prior conversation history ({count} message(s){omit_note}). Continue naturally from this context without repeating prior answers.\n\n<prior_conversation_history>\n{}\n</prior_conversation_history>",
        selected.join("\n\n")
    );
    let est_toks = ((full.len() as f64) / chars_per_tok) as usize;
    (full, count, est_toks)
}

pub fn build_resume_history_from_db(
    db: &Database,
    cid: &str,
    exclude_ids: &HashSet<String>,
    token_budget: usize,
    compact_digest: bool,
    cold_start_cap_tokens: usize,
) -> (String, usize, usize) {
    let eff_cap = if cold_start_cap_tokens > 0 && token_budget != usize::MAX {
        cold_start_cap_tokens.min(token_budget)
    } else if cold_start_cap_tokens > 0 {
        cold_start_cap_tokens
    } else if token_budget != usize::MAX {
        token_budget
    } else {
        0
    };
    let msgs: Vec<Value> = db
        .get_messages(cid)
        .into_iter()
        .filter(|m| {
            !exclude_ids.contains(&m.id)
                && m.status != "streaming"
                && (m.role == "user" || m.role == "assistant")
                && !m.content.trim().is_empty()
        })
        .map(|m| {
            let tools_val = if compact_digest {
                json!([])
            } else {
                m.tools
            };
            json!({
                "id": m.id,
                "role": m.role,
                "content": m.content,
                "tools": tools_val,
            })
        })
        .collect();
    let anchor = db.get_setting(&format!("compaction_anchor:{cid}"));
    build_resume_history(&msgs, anchor.as_ref(), eff_cap)
}

/// Build in-context push/summary bookkeeping transcript reusing the main turn's exact prefix.
pub fn build_bookkeeping_messages(turn_messages: &[Value], final_reply: &str) -> Vec<Value> {
    if turn_messages.is_empty() {
        return Vec::new();
    }
    let mut out = turn_messages.to_vec();
    let trimmed = final_reply.trim();
    if !trimmed.is_empty() {
        let last_is_same_reply = out
            .iter()
            .rev()
            .find(|m| m["role"].as_str() == Some("assistant"))
            .and_then(|m| m["content"].as_str())
            .map(|c| c.trim() == trimmed)
            .unwrap_or(false);
        if !last_is_same_reply {
            let merge_prev_bare_assistant = out
                .last()
                .map(|m| m["role"].as_str() == Some("assistant") && m.get("tool_calls").is_none())
                .unwrap_or(false);
            if merge_prev_bare_assistant {
                if let Some(last) = out.last_mut() {
                    *last = json!({"role": "assistant", "content": final_reply});
                }
            } else {
                out.push(json!({"role": "assistant", "content": final_reply}));
            }
        }
    }
    out.push(json!({"role": "user", "content": PUSH_SUMMARY_BOOKKEEPING_ASK}));
    out
}

/// Determine whether `m` is the pinned root user request.
pub fn is_pinned_root_message(m: &Value) -> bool {
    if m["role"].as_str() != Some("user") {
        return false;
    }
    let content = m["content"].as_str().unwrap_or("").trim();
    if content.is_empty() {
        return false;
    }
    if content.starts_with(INITIAL_REQUEST_MARKER) {
        return true;
    }
    !is_framework_injected_user_message(content)
}

/// Strip trailing dangling `assistant` messages with unfulfilled `tool_calls`.
pub fn sanitize_live_transcript(messages: &[Value]) -> Vec<Value> {
    let mut out = messages.to_vec();
    while let Some(last) = out.last() {
        let is_dangling_tc = last["role"].as_str() == Some("assistant")
            && last
                .get("tool_calls")
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false);
        if is_dangling_tc {
            out.pop();
        } else {
            break;
        }
    }
    out
}

/// Build a warm continuation message array preserving the previous KV prefix.
pub fn prepare_continuation_messages(
    prior_transcript: &[Value],
    system_prompt: &str,
    new_prompt: &str,
) -> Option<Vec<Value>> {
    if prior_transcript.is_empty() || prior_transcript[0]["role"].as_str() != Some("system") {
        return None;
    }
    let mut out = sanitize_live_transcript(prior_transcript);
    if out.is_empty() || out[0]["role"].as_str() != Some("system") {
        return None;
    }
    // PREFIX INVARIANT (port of agy-local-web 25d2dc5): the stored system
    // message is NEVER rewritten on a warm continuation. The prompt is rebuilt
    // every turn and drifts (durable lessons, resume notes, skills, settings);
    // replacing message[0] would invalidate the whole KV prefix and force a
    // full re-prefill. A drifted prompt only takes effect on the next cold
    // start (new/compacted conversation).
    if out[0]["content"].as_str() != Some(system_prompt) {
        tracing::debug!(
            "warm continuation: system prompt drifted; keeping stored prompt to preserve KV prefix"
        );
    }
    out.push(json!({"role": "user", "content": new_prompt}));
    Some(out)
}

/// Build OpenAI-compatible request payload for in-context bookkeeping mirroring
/// `tools`, `tool_choice`, `parallel_tool_calls`, and `reasoning_effort` byte-for-byte
/// with the main turn step (never injects `reasoning_effort: "none"`).
pub fn build_bookkeeping_request_body(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    reasoning_level: &str,
    max_tokens: i64,
) -> Value {
    let mut body = json!({
        "model": model,
        "messages": messages,
        "max_tokens": max_tokens.max(1024),
        "temperature": 0.2,
        "stream": false,
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
        body["tool_choice"] = json!("auto");
        body["parallel_tool_calls"] = json!(true);
    }
    let r = reasoning_level.trim().to_ascii_lowercase();
    if !r.is_empty() && r != "default" && r != "auto" {
        body["reasoning_effort"] = json!(r);
    }
    body
}
