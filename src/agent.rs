use crate::backups;
use crate::config::AppConfig;
use crate::db::Database;
use crate::engine::{clean_model_display_name, EngineManager};
use crate::skills;
use crate::tools::{
    compute_approval_diff, detect_leaked_tool_call, execute_tool, extract_file_path_from_args,
    extract_leaked_tool_calls, file_modify_op, finalize_steps, format_plan_status,
    is_complete_step_status, is_file_modify_tool, is_spurious_cancel_chunk, needs_approval,
    normalize_steps, openai_tool_definitions, read_text_snapshot, reconcile_plan,
    auto_start_first_step, FileChangeEntry, PlanStep, ShellPool,
};
use anyhow::Result;
use futures_util::StreamExt;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex, Notify, oneshot};

#[derive(Debug, Clone)]
pub struct SseFrame {
    pub event: String,
    pub data: String,
}

// v2.2.11 (ported from agy-local-web v5.3.3): agy-CLI-style compaction
// preservation. The CLI never compacts the initial user request or the tool
// definitions — its compacted history is wrapped in <COMPACTED_HISTORY> with
// the initial request, latest checkpoint, user messages, and an action log
// preserved verbatim. The Windows build mirrors that contract: the root (first)
// user request of a conversation is PINNED as a first-class message right after
// the system prompt, and the mid-turn threshold compaction preserves it.
pub const COMPACTION_PROTOCOL: &str = "<compaction_protocol>\n\
     This conversation may be context-compacted as it grows. Compaction NEVER removes:\n\
     - the tool definitions (they are part of every API request and are never compacted);\n\
     - the initial user request (the <initial_user_request> message right after this system prompt);\n\
     - any later verbatim <user_message> blocks.\n\
     Everything between those anchors may be summarized into dense checkpoint notes.\n\
     After compaction, treat the pinned initial request plus the checkpoint notes as the authoritative task state and continue seamlessly — never restate or re-ask for compacted history.\n\
     </compaction_protocol>";

/// Marker prefix for the pinned root request message injected after the system
/// prompt (mirrors the agy CLI's INITIAL_USER_REQUEST preservation).
pub const INITIAL_REQUEST_MARKER: &str = "<initial_user_request>";

/// Audit H1 (v2.1.0, ported from agy-local-web v5.1.1): a tool call waiting on
/// human Allow/Deny review in the approval dock.
pub struct PendingApproval {
    pub id: String,
    pub conversation_id: String,
    pub tool_name: String,
    pub args: Value,
    pub diff: String,
    pub created_at: f64,
    tx: Arc<std::sync::Mutex<Option<oneshot::Sender<bool>>>>,
}

impl PendingApproval {
    pub fn resolve(&self, approved: bool) -> bool {
        if let Some(tx) = self.tx.lock().unwrap().take() {
            let _ = tx.send(approved);
            return true;
        }
        false
    }

    pub fn to_public_json(&self) -> Value {
        json!({
            "approval_id": self.id,
            "conversation_id": self.conversation_id,
            "name": self.tool_name,
            "tool_name": self.tool_name,
            "args": self.args,
            "diff": self.diff,
            "created_at": self.created_at,
        })
    }
}

pub struct LiveTurn {
    pub gen: u64,
    pub history: Mutex<Vec<SseFrame>>,
    pub tx: broadcast::Sender<SseFrame>,
    pub cancelled: AtomicBool,
    pub cancel_notify: Notify,
    pub finished: AtomicBool,
    /// v2.2.2: backup sets written for this turn (set dirs). The undo trail;
    /// pruned post-confirmation by the next user message's sweep.
    pub backup_sets: std::sync::Mutex<Vec<String>>,
    /// v2.2.5: anti-loop detection for streaming thinking output.
    pub loop_detector: Mutex<ThinkingLoopDetector>,
    /// v2.2.5: a loop was detected this turn — the next LLM request gets the
    /// hidden LOOP-RECOVERY notice appended so the model breaks the cycle.
    pub loop_notice_pending: AtomicBool,
}

impl LiveTurn {
    fn new(gen: u64) -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            gen,
            history: Mutex::new(Vec::new()),
            tx,
            cancelled: AtomicBool::new(false),
            cancel_notify: Notify::new(),
            finished: AtomicBool::new(false),
            backup_sets: std::sync::Mutex::new(Vec::new()),
            loop_detector: Mutex::new(ThinkingLoopDetector::new()),
            loop_notice_pending: AtomicBool::new(false),
        }
    }

    pub async fn emit(&self, event: &str, data: serde_json::Value) {
        let frame = SseFrame {
            event: event.to_string(),
            data: data.to_string(),
        };
        {
            let mut h = self.history.lock().await;
            if h.len() < 2000 {
                h.push(frame.clone());
            }
        }
        let _ = self.tx.send(frame);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }
}

pub struct QueuedPrompt {
    pub prompt: String,
    pub force_compact: bool,
}

#[derive(Clone)]
pub struct AgentRuntime {
    pub db: Arc<Database>,
    pub cfg: Arc<Mutex<AppConfig>>,
    pub engine: Arc<EngineManager>,
    pub active_turns: Arc<Mutex<HashMap<String, Arc<LiveTurn>>>>,
    pub queues: Arc<Mutex<HashMap<String, VecDeque<QueuedPrompt>>>>,
    pub gen_counter: Arc<AtomicU64>,
    pub http_client: reqwest::Client,
    pub shell_pool: ShellPool,
    /// Audit H1 (v2.1.0): pending tool-approval requests keyed by approval id.
    pub approvals: Arc<Mutex<HashMap<String, PendingApproval>>>,
    /// v2.2.1: one-shot LLM helper requests (sidebar titles, summaries) must never
    /// evict the main conversation's KV prefix from Strata's single slot. Each
    /// in-flight helper increments this counter; the main turn path checks it
    /// before calling engine ensure_loaded (which would POST /v1/load and can reset
    /// the slot, dumping the whole conversation out of engine memory).
    pub helper_llm_inflight: Arc<AtomicUsize>,
    /// v2.2.14 (ported from agy-local-web v5.3.7): first time each finished
    /// conversation's turn was observed done — sweep_finished_turns evicts
    /// LiveTurns (SSE history + broadcast channel) after a retention window.
    pub turn_done_since: Arc<Mutex<HashMap<String, f64>>>,
}

/// v2.2.1: RAII guard that marks a background one-shot LLM helper call
/// (sidebar title, summary) as in-flight for the lifetime of the request.
/// The main turn path checks this counter before calling engine ensure_loaded —
/// a POST /v1/load while a helper is mid-request can reset the single inference
/// slot and evict the whole conversation's KV prefix from engine memory (the
/// "brand new 20-200 token chat right after I finish" symptom). Decrements on
/// drop, even on panic or cancellation, so the counter can never leak.
pub struct HelperLlmGuard<'a>(&'a AtomicUsize);

impl<'a> HelperLlmGuard<'a> {
    pub fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for HelperLlmGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct ResolvedUpstream {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub is_local_managed: bool,
}

pub fn normalize_url_cmp(url: &str) -> String {
    let mut s = url.trim().trim_end_matches('/').to_lowercase();
    if let Some(stripped) = s.strip_suffix("/v1") {
        s = stripped.to_string();
    }
    s
}

/// Strip a trailing leaked tool-call fragment (`<tool_call>` / `<function=`) from
/// streamed accumulated content so `content_sync` sends the cleaned text (web parity).
pub fn strip_leaked_tool_call_text(content: &mut String) {
    // rfind runs on the lowercased copy; clamp to a char boundary before truncating
    // the original to avoid a panic when case folding shifts byte offsets.
    let low = content.to_ascii_lowercase();
    let pos = low.rfind("<tool_call>").or_else(|| low.rfind("<function="));
    if let Some(pos) = pos {
        let pos = floor_char_boundary(content, pos);
        content.truncate(pos);
        let trimmed_end = content.trim_end();
        let trimmed_len = floor_char_boundary(trimmed_end, trimmed_end.len());
        content.truncate(trimmed_len);
    }
}

/// Return the largest prefix of `s` that ends on a UTF-8 char boundary at or before `pos`.
/// `rfind` on a lowercased copy can yield indices that are not char boundaries in the
/// original string — clamp instead of panicking on `String::truncate`.
pub fn floor_char_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos.min(s.len());
    while p > 0 && !s.is_char_boundary(p) {
        p -= 1;
    }
    p
}

/// True when `text` contains a (possibly partial) leaked tool-call XML fragment.
/// Pruning must never slice these mid-tag: a half-written tool-call open tag in
/// persisted/replayed content is exactly what renders the false "Truncated /
/// unparsed tool call" warning card in the UI.
pub fn contains_leaked_tool_markup(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("tool_call") || low.contains("<function=") || low.contains("<parameter=")
}

/// Remove COMPLETE leaked tool-call blocks from accumulated content so the UI never
/// renders them as "Truncated / unparsed tool call" warnings. Incomplete fragments
/// are left for `strip_leaked_tool_call_text` (re-issue nudge path).
pub fn strip_complete_leaked_calls_text(content: &mut String) {
    let open_tag = "<tool" .to_string() + "_call>";
    let close_tag = "</" .to_string() + "tool_call>";
    let mut buf = std::mem::take(content);
    loop {
        let low = buf.to_ascii_lowercase();
        let Some(open_rel) = low.find(&open_tag) else { break };
        let Some(close_rel) = low.find(&close_tag) else { break };
        if close_rel + close_tag.len() <= open_rel {
            break;
        }
        let open = floor_char_boundary(&buf, open_rel);
        let close = floor_char_boundary(&buf, close_rel);
        let end = floor_char_boundary(&buf, (close + close_tag.len()).min(buf.len()));
        if open >= end {
            break;
        }
        buf.drain(open..end);
    }
    let trimmed_end = buf.trim_end();
    let trimmed_len = floor_char_boundary(trimmed_end, trimmed_end.len());
    buf.truncate(trimmed_len);
    *content = buf;
}

/// Rough token estimate for a chat-completions message list (ported from agy-local-web).
fn estimate_messages_tokens(messages: &[serde_json::Value]) -> usize {
    // v2.2.13 (port of agy-local-web v5.3.5): sum the raw argument/name string
    // lengths instead of re-serializing every tool_calls array per estimate.
    let chars: usize = messages
        .iter()
        .map(|m| {
            let mut n = m["content"].as_str().map_or(0, str::len);
            if let Some(serde_json::Value::Array(tcs)) = m.get("tool_calls") {
                for tc in tcs {
                    n += 24; // structural overhead approximation
                    n += tc["function"]["name"].as_str().map_or(0, str::len);
                    n += tc["function"]["arguments"].as_str().map_or(0, str::len);
                }
            }
            n
        })
        .sum();
    (chars as f64 / 3.5) as usize
}

/// Threshold compaction (v2.2.11, ported from agy-local-web v5.3.3): rewrite
/// the mid-turn message prefix into a dense snapshot with agy-CLI-style
/// preservation. Message layout is
///   [0] system prompt
///   [1] pinned <initial_user_request> (verbatim root ask) — OPTIONAL
///   [2..] resume-history wrapper + ack (optional), assistant/tool steps, current prompt
/// The pinned root request and the system prompt are NEVER compacted; tool
/// definitions live in the request payload and are never part of `messages`,
/// so they are untouched by construction (same guarantee the agy CLI gives via
/// its INITIAL_USER_REQUEST preservation).
///
/// Returns `Some((digest, split_at))` when there is something to compress
/// (digest = the compacted middle section, split_at = the index the kept tail
/// starts at) so the caller can run an LLM checkpoint summarization when one is
/// available; `None` means nothing was compressed and the payload is untouched.
/// A deterministic fallback snapshot is always written; the caller upgrades it
/// with an LLM checkpoint summary when one is available.
fn compact_messages_payload(
    messages: &mut Vec<serde_json::Value>,
    _system_prompt: &str,
) -> Option<(String, usize)> {
    let sys = messages.first().cloned();
    let Some(sys) = sys else {
        return None;
    };
    let root = if messages.len() > 1
        && messages[1]["role"].as_str() == Some("user")
        && messages[1]["content"].as_str().unwrap_or("").starts_with(INITIAL_REQUEST_MARKER)
    {
        Some(messages[1].clone())
    } else {
        None
    };
    let body_start = if root.is_some() { 2 } else { 1 };
    if messages.len() <= body_start + 4 {
        return None;
    }
    let split_at = messages.len().saturating_sub(4);
    // v5.0.8 (web): never cut between an assistant message carrying `tool_calls`
    // and its `tool` result messages — orphaned tool results make strict
    // upstreams reject the whole request. Slide the split point forward until
    // the tail starts on a safe boundary (no leading `tool` role).
    let mut split_at = split_at;
    while split_at < messages.len()
        && messages[split_at]["role"].as_str() == Some("tool")
    {
        split_at += 1;
    }
    if split_at >= messages.len() || split_at <= body_start {
        // Degenerate: nothing compressible between the preserved prefix and the
        // tail — leave the payload untouched.
        return None;
    }
    let middle = &messages[body_start..split_at];
    // v5.3.3 parity digest: USER messages verbatim, assistant text condensed,
    // tool outputs reduced to one-line action-log markers.
    let digest = build_compaction_digest(middle);
    if digest.trim().is_empty() {
        return None;
    }
    let tail: Vec<serde_json::Value> = messages[split_at..].to_vec();
    // Deterministic fallback snapshot; the caller upgrades it with an LLM
    // checkpoint summary (reusing the same split_at) when one is available.
    rebuild_compacted_messages(messages, &sys, root.as_ref(), "", &tail);
    Some((digest, split_at))
}

/// v2.2.11 (ported from agy-local-web v5.3.3): rebuild the message array after
/// a mid-turn compaction. The system prompt and the pinned initial user request
/// are ALWAYS preserved verbatim at the head; the compacted middle is replaced
/// by the snapshot + ack; the tail is re-attached with the v5.0.8
/// orphaned-tool-result guard. An empty `summary` selects the deterministic
/// fallback text (no LLM available).
pub fn rebuild_compacted_messages(
    messages: &mut Vec<serde_json::Value>,
    sys: &serde_json::Value,
    root: Option<&serde_json::Value>,
    summary: &str,
    tail: &[serde_json::Value],
) {
    messages.clear();
    messages.push(sys.clone());
    // v5.3.3 parity: the pinned initial user request survives EVERY compaction,
    // verbatim, exactly like the agy CLI's INITIAL_USER_REQUEST preservation.
    if let Some(root) = root {
        messages.push(root.clone());
    }
    let snapshot_body = if summary.trim().is_empty() {
        "The conversation exceeded the operator-set compaction limit. Earlier turns were compacted to keep the session inside the context window. Continue the task from the recent messages below; do not restate the compacted history.".to_string()
    } else {
        summary.trim().to_string()
    };
    messages.push(json!({
        "role": "user",
        "content": format!("[MID-TURN COMPACTED CONTEXT SNAPSHOT]\n{snapshot_body}")
    }));
    messages.push(json!({
        "role": "assistant",
        "content": "Understood — continuing from the compacted snapshot."
    }));
    // v5.0.8 (web): the synthetic assistant ack above has no `tool_calls`, so
    // the tail must not begin with orphaned `tool` results; if sliding didn't
    // fully clear them, re-attach them under a synthetic assistant message
    // instead of dropping them.
    if tail.first().and_then(|m| m["role"].as_str()) == Some("tool") {
        let orphan_count = tail
            .iter()
            .take_while(|m| m["role"].as_str() == Some("tool"))
            .count();
        let synthetic_calls: Vec<serde_json::Value> = tail[..orphan_count]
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

/// v2.2.11 (ported from agy-local-web v5.3.3): build the preservation-tiered
/// digest of the compacted middle section (agy CLI USER_MESSAGES / ACTION_LOG
/// parity). USER messages verbatim (framework-injected context condensed to one
/// line), assistant text condensed, tool outputs omitted to size markers.
pub fn build_compaction_digest(middle: &[serde_json::Value]) -> String {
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
                if content.starts_with("<prior_conversation_history>")
                    || content.contains("The user is resuming an existing conversation")
                    || content.starts_with("[LOOP-RECOVERY NOTICE]")
                    || content.starts_with("[BOOKKEEPING]")
                    || content.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]")
                    || content.starts_with("[COMPACTED STATE SNAPSHOT]")
                {
                    // Framework-injected context, not the user's own words —
                    // one line is enough; the pinned root carries the real ask.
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
                        action_log.push(format!("call {name}"));
                    }
                }
            }
            "tool" => {
                // Tool OUTPUT is the bulk being omitted (agy CLI parity): record
                // only that a result came back, plus its size.
                let len = content.chars().count();
                action_log.push(format!("tool_result({len} chars)"));
            }
            _ => {}
        }
    }
    if !action_log.is_empty() {
        let log = action_log.join("; ");
        digest_parts.push(format!("<action_log>\n{}\n</action_log>", truncate_chars(&log, 1_500)));
    }
    digest_parts.join("\n\n")
}

/// Rough char cost of one persisted message as rendered by `build_resume_history`
/// (role header + tool lines + content). Used for cold-start cap arithmetic.
fn estimate_msg_chars(m: &serde_json::Value) -> usize {
    let mut n = 12; // "### USER" / "### ASSISTANT" + newline
    if let Some(tools) = m["tools"].as_array() {
        for t in tools {
            n += t["name"].as_str().unwrap_or("tool").len()
                + t["args"].to_string().len()
                + t["result"].as_str().unwrap_or("").len()
                + t["error"].as_str().unwrap_or("").len()
                + 12;
        }
    }
    n + m["content"].as_str().unwrap_or("").trim().len()
}

/// v2.2.0 cold-resume history builder (ported from agy-local-web v5.1.2):
/// replay prior DB messages into a single transcript block, honoring any
/// persisted compaction anchor, then — when `cold_start_cap_tokens` > 0 — trim
/// OLDEST messages back until the transcript fits the cap (a fraction of the
/// UI-set compaction limit) so resuming a large, already-compacted conversation
/// never exceeds context on the first upstream request. The compaction snapshot
/// (index 0 after the anchor splice) is always preserved.
/// v2.2.11 (ported from agy-local-web v5.3.3, agy-CLI parity): the root (first)
/// user request is pinned at the head of the replay and survives the cap
/// verbatim; when the contiguous tail leaves room, older USER messages are kept
/// too (USER_MESSAGES parity).
pub fn build_resume_history(
    msgs: &[serde_json::Value],
    anchor: Option<&serde_json::Value>,
    cold_start_cap_tokens: usize,
) -> (String, usize, usize) {
    let mut msgs: Vec<serde_json::Value> = msgs.to_vec();
    // v2.2.11: pin the root (first) user request — removed from the working set
    // so the cap arithmetic can account for it separately, then re-inserted at
    // the head of the replay (uncapped) or explicitly (capped rebuild below).
    let root_msg: Option<serde_json::Value> = msgs
        .iter()
        .find(|m| m["role"].as_str() == Some("user"))
        .filter(|m| !m["content"].as_str().unwrap_or("").trim().is_empty())
        .cloned();
    if root_msg.is_some() {
        let root_id = msgs
            .iter()
            .find(|m| m["role"].as_str() == Some("user"))
            .and_then(|m| m["id"].as_str().map(str::to_string));
        if let Some(rid) = root_id {
            msgs.retain(|m| m["id"].as_str() != Some(rid.as_str()));
        }
    }
    if let Some(a) = anchor {
        if let (Some(aid), Some(sum)) = (
            a.get("after_msg_id").and_then(|v| v.as_str()),
            a.get("summary").and_then(|v| v.as_str()),
        ) {
            if let Some(pos) = msgs.iter().position(|m| m["id"].as_str() == Some(aid)) {
                let mut sliced = vec![json!({
                    "role": "assistant",
                    "content": format!("[COMPACTED STATE SNAPSHOT]\n{sum}"),
                    "tools": [],
                })];
                sliced.extend(msgs.into_iter().skip(pos + 1));
                msgs = sliced;
            }
        }
    }
    if msgs.is_empty() {
        // Nothing but the pinned root: still emit it so the replay is never
        // silently empty when a root request exists.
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
    let total_for_omission = msgs.len() + if root_msg.is_some() { 1 } else { 0 };

    // v2.2.11: uncapped replays re-insert the pinned root at the head; the
    // capped path places it explicitly in the trimmed rebuild below.
    if cold_start_cap_tokens == 0 {
        if let Some(rm) = root_msg.clone() {
            msgs.insert(0, rm);
        }
    }

    // Cold-start cap: keep the newest messages that fit, always preserving the
    // compacted-state snapshot when present so resumed sessions never lose
    // their compressed state.
    if cold_start_cap_tokens > 0 {
        const CHARS_PER_TOK: f64 = 3.3;
        // Reserve room for the fixed resume wrapper (~250 chars) + join
        // separators so the FINAL estimated token count stays under the cap.
        let cap_chars = (((cold_start_cap_tokens as f64) * CHARS_PER_TOK) as usize).saturating_sub(420);
        let anchor_present = msgs.len() > 1
            && msgs[0]["role"].as_str() == Some("assistant")
            && msgs[0]["content"]
                .as_str()
                .unwrap_or("")
                .starts_with("[COMPACTED STATE SNAPSHOT]");
        // v2.2.11: the pinned root counts against the same budget the tail walk
        // uses, so reserve its size up front.
        let mut used = 0usize;
        if let Some(ref rm) = root_msg {
            used += estimate_msg_chars(rm) + 4;
        }
        if anchor_present {
            used += estimate_msg_chars(&msgs[0]) + 4;
        }
        let mut kept_tail = 0usize;
        for m in msgs.iter().rev().skip(if anchor_present { 1 } else { 0 }) {
            let block = estimate_msg_chars(m) + 4;
            if used + block > cap_chars {
                break;
            }
            used += block;
            kept_tail += 1;
        }
        // Rebuild explicitly: keep the pinned root + the snapshot (index 0) plus
        // the newest kept_tail messages, or simply the newest kept_tail messages
        // when there is no snapshot.
        let keep_from = msgs.len().saturating_sub(kept_tail);
        let mut trimmed: Vec<serde_json::Value> = Vec::new();
        if let Some(ref rm) = root_msg {
            trimmed.push(rm.clone());
        }
        if anchor_present {
            trimmed.push(msgs[0].clone());
        }
        if keep_from < msgs.len() {
            trimmed.extend_from_slice(&msgs[keep_from..]);
        }
        // v2.2.11: user-message preference pass — if the contiguous tail left
        // room on the table, keep older USER messages (the user's own words)
        // from the dropped region, newest-first until the room is exhausted
        // (agy CLI USER_MESSAGES parity). Re-inserted chronologically immediately
        // before the kept tail; only ever ADDS messages.
        if kept_tail > 0 {
            let body_start = if anchor_present { 1 } else { 0 };
            let dropped = &msgs[body_start..keep_from];
            let mut extra: Vec<serde_json::Value> = Vec::new();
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
                extra.reverse(); // chronological order
                let insert_at = trimmed.len().saturating_sub(kept_tail);
                for (i, m) in extra.into_iter().enumerate() {
                    trimmed.insert(insert_at + i, m);
                }
            }
        }
        if !trimmed.is_empty() {
            msgs = std::mem::take(&mut trimmed);
        }
    }

    let chars_per_tok = 3.3f64;
    let mut selected_rev: Vec<String> = Vec::new();
    for m in msgs.iter().rev() {
        let role = if m["role"].as_str() == Some("user") {
            "USER"
        } else {
            "ASSISTANT"
        };
        let mut parts = vec![format!("### {role}")];
        if let Some(tools) = m["tools"].as_array() {
            for t in tools {
                let tname = t["name"].as_str().unwrap_or("tool");
                let targs = t["args"].to_string();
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
        selected_rev.push(parts.join("\n"));
    }
    let selected: Vec<String> = selected_rev.into_iter().rev().collect();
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

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

pub fn clean_sidebar_text(raw: &str, max_chars: usize) -> String {
    let think_re = Regex::new(r"(?is)<think>[\s\S]*?</think>").unwrap();
    let stripped = think_re.replace_all(raw, " ");
    let mut flat = stripped
        .replace("```json", " ")
        .replace("```", " ")
        .replace(['\r', '\n', '\t'], " ");
    flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = flat
        .trim()
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .trim();
    let without_prefix = if trimmed.to_lowercase().starts_with("summary:") {
        trimmed[8..].trim()
    } else {
        trimmed
    };
    truncate_chars(without_prefix, max_chars)
}

pub fn parse_title_and_summary(raw: &str) -> (String, String) {
    let think_re = Regex::new(r"(?is)<think>[\s\S]*?</think>").unwrap();
    let no_think = think_re.replace_all(raw, "");
    let fenced = no_think
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    let mut title = String::new();
    let mut summary = String::new();

    if let (Some(start), Some(end)) = (fenced.find('{'), fenced.rfind('}')) {
        if end > start {
            if let Ok(obj) = serde_json::from_str::<serde_json::Value>(&fenced[start..=end]) {
                if let Some(t) = obj.get("title").and_then(|v| v.as_str()) {
                    title = clean_sidebar_text(t, 48).trim_end_matches('.').trim().to_string();
                }
                if let Some(s) = obj.get("summary").and_then(|v| v.as_str()) {
                    summary = clean_sidebar_text(s, 115);
                }
            }
        }
    }

    if title.is_empty() && summary.is_empty() {
        for ln in fenced.lines() {
            let low = ln.trim().to_lowercase();
            if low.starts_with("title:") {
                if let Some((_, rest)) = ln.split_once(':') {
                    title = clean_sidebar_text(rest, 48).trim_end_matches('.').trim().to_string();
                }
            } else if low.starts_with("summary:") {
                if let Some((_, rest)) = ln.split_once(':') {
                    summary = clean_sidebar_text(rest, 115);
                }
            }
        }
    }

    if title.is_empty() && summary.is_empty() {
        if let Some(first_line) = fenced.lines().find(|l| !l.trim().is_empty()) {
            title = clean_sidebar_text(first_line, 48).trim_end_matches('.').trim().to_string();
        }
    }

    if !title.is_empty()
        && !summary.is_empty()
        && summary.trim_end_matches('.').eq_ignore_ascii_case(title.trim_end_matches('.'))
    {
        summary.clear();
    }
    (title, summary)
}

/// Remove complete `<think>...</think>` blocks (or truncate an unclosed trailing block).
pub fn strip_thinking_blocks(raw: &str) -> String {
    // v2.2.13 (port of agy-local-web v5.3.5): single lowercase pass + one linear
    // walk (the old loop re-lowercased the whole remainder per block — O(n^2)).
    // to_ascii_lowercase preserves byte length, so `low` indexes align with `raw`.
    let low = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < low.len() {
        if low[i..].starts_with("<think>") {
            match low[i + 7..].find("</think>") {
                Some(rel) => i = i + 7 + rel + 8,
                None => break, // unclosed block: drop the tail
            }
            continue;
        }
        match low[i..].find("<think>") {
            Some(rel) => {
                out.push_str(&raw[i..i + rel]);
                i += rel;
            }
            None => {
                out.push_str(&raw[i..]);
                break;
            }
        }
    }
    out.trim().to_string()
}

/// Flatten + strip a raw LLM string into a clean single-line notification/title snippet.
pub fn clean_push_text(raw: &str, max_len: usize) -> String {
    let stripped = strip_thinking_blocks(raw);
    let joined = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim_matches(|c| c == '"' || c == '\'' || c == '`');
    if trimmed.chars().count() <= max_len {
        return trimmed.to_string();
    }
    let mut s = truncate_chars(trimmed, max_len.saturating_sub(1));
    s.push('\u{2026}');
    s
}

/// Format a raw string into a confident Title-Case chat title with preserved acronyms.
pub fn format_clean_chat_title(raw: &str) -> String {
    let mut s = clean_push_text(raw, 80);
    let low = s.to_ascii_lowercase();
    if let Some(rest) = low
        .strip_prefix("title:")
        .or_else(|| low.strip_prefix("chat title:"))
    {
        let off = s.len() - rest.len();
        s = s[off..].trim().to_string();
    }
    s = s
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '*' | '_' | '-' | ' '))
        .trim_end_matches(|c: char| matches!(c, '.' | ':' | ';' | '!' | '?'))
        .trim()
        .to_string();
    if s.is_empty() {
        return String::new();
    }

    let formatted: Vec<String> = s
        .split_whitespace()
        .map(|w| {
            let lower = w.to_ascii_lowercase();
            match lower.as_str() {
                "ffmpeg" => return "FFmpeg".to_string(),
                "docker" => return "Docker".to_string(),
                "sqlite" => return "SQLite".to_string(),
                "github" => return "GitHub".to_string(),
                "openai" => return "OpenAI".to_string(),
                "rocm" => return "ROCm".to_string(),
                "gpu" | "cpu" | "ram" | "vram" | "api" | "ssh" | "cli" | "ui" | "ux" | "sse"
                | "mcp" | "llm" | "ai" | "sql" | "json" | "yaml" | "toml" | "html" | "css"
                | "js" | "ts" | "http" | "https" | "dns" | "tls" | "ssl" | "os" | "cuda"
                | "gguf" => return lower.to_ascii_uppercase(),
                _ => {}
            }
            // Preserve intentional mixed/uppercase technical identifiers like "Sportarr", "llama.cpp", "iOS"
            let has_inner_upper = w.chars().skip(1).any(|c| c.is_ascii_uppercase());
            if has_inner_upper {
                return w.to_string();
            }
            let mut chars = w.chars();
            match chars.next() {
                Some(first) if first.is_ascii_lowercase() => {
                    format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
                }
                _ => w.to_string(),
            }
        })
        .collect();

    let joined = formatted.join(" ");
    if joined.chars().count() <= 56 {
        return joined;
    }
    let mut out = String::new();
    for word in formatted {
        let next_len = if out.is_empty() {
            word.chars().count()
        } else {
            out.chars().count() + 1 + word.chars().count()
        };
        if next_len > 56 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&word);
    }
    if out.is_empty() {
        truncate_chars(&joined, 56)
    } else {
        out
    }
}

/// Parse a legacy `[[CHAT_META: title="..." | summary="..."]]` payload.
pub fn parse_chat_meta_tag(raw: &str) -> (String, String) {
    let mut title = String::new();
    let mut summary = String::new();
    let extract_val = |s: &str| -> String {
        let t = s.trim();
        let unq = if ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('\'') && t.ends_with('\'')))
            && t.len() >= 2
        {
            &t[1..t.len() - 1]
        } else {
            t
        };
        clean_push_text(unq, 140)
    };
    for part in raw.split('|') {
        let p = part.trim();
        let low = p.to_ascii_lowercase();
        if let Some(rest) = low.strip_prefix("title=").or_else(|| low.strip_prefix("title:")) {
            let offset = p.len() - rest.len();
            title = format_clean_chat_title(&extract_val(&p[offset..]));
        } else if let Some(rest) = low.strip_prefix("summary=").or_else(|| low.strip_prefix("summary:")) {
            let offset = p.len() - rest.len();
            summary = extract_val(&p[offset..]);
        }
    }
    (title, summary)
}

/// v2.2.5: anti-loop detection constants for streaming thinking output (the
/// repetition-trap detector). Port of agy-local-web v5.2.1.
pub const LOOP_DETECTION_WINDOW: usize = 500;
pub const LOOP_DETECTION_MIN_CYCLE: usize = 3;
pub const LOOP_DETECTION_MAX_CYCLE: usize = 200;
pub const LOOP_DETECTION_THRESHOLD: f64 = 0.75;
/// Cooldown between repeat alerts for the SAME ongoing loop episode.
pub const LOOP_DETECTION_COOLDOWN_SECS: f64 = 20.0;
/// System notice prepended to the NEXT LLM request when thinking was detected
/// looping mid-turn (hidden restart — never rendered in the UI).
pub const LOOP_RESTART_NOTICE: &str = "[LOOP-RECOVERY NOTICE] Your previous response detected that your thinking output had entered a repetition loop (the same phrase/cycle repeated many times within the last few hundred characters). Do NOT resume that line of thought: restate the current task state in one or two fresh sentences, then proceed directly with a concrete next step (a tool call or a concise answer). Never repeat text you already produced.";

/// Result of a confident repetition scan over the rolling thinking window.
#[derive(Debug, Clone)]
pub struct LoopScanInfo {
    pub cycle: usize,
    pub repeats: usize,
    pub coverage: f64,
    pub phases: usize,
    pub confidence: f64,
    pub sample: String,
}

/// v2.2.5: client-side dynamic-programming repetition detector for thinking
/// deltas (port of agy-local-web v5.2.1 `ThinkingLoopDetector`).
///
/// Keeps a rolling window of the last LOOP_DETECTION_WINDOW thought characters
/// and, after each feed, scans every period p (3..=min(max_cycle, n/3)) for
/// the longest run of byte-identical p-sized blocks ending at the window tail:
///
///   * coverage   = (run+1)*p / n — how much of the recent window the
///                  repetition explains;
///   * phases     = number of independent phase offsets (0..p-1) whose
///                  characters are ALL identical across the covered span —
///                  guards against false positives on legitimately repetitive
///                  text (tables, code lists) where only one alignment lines up;
///   * confidence = coverage * phase_bonus, capped at 1.0 (1 phase -> 0.8,
///                  2 -> 0.9, 3+ -> 1.0).
///
/// Confidence >= LOOP_DETECTION_THRESHOLD reports a loop episode. One report
/// per episode, with cooldown-gated re-alerts while the loop continues.
pub struct ThinkingLoopDetector {
    window: usize,
    threshold: f64,
    cooldown: std::time::Duration,
    min_cycle: usize,
    max_cycle: usize,
    buf: String,
    last_report: Option<std::time::Instant>,
    episodes: u32,
}

impl ThinkingLoopDetector {
    pub fn new() -> Self {
        Self {
            window: LOOP_DETECTION_WINDOW,
            threshold: LOOP_DETECTION_THRESHOLD,
            cooldown: std::time::Duration::from_secs_f64(LOOP_DETECTION_COOLDOWN_SECS),
            min_cycle: LOOP_DETECTION_MIN_CYCLE,
            max_cycle: LOOP_DETECTION_MAX_CYCLE,
            buf: String::new(),
            last_report: None,
            episodes: 0,
        }
    }

    /// Append a thought delta, trimming the rolling window to `window` chars.
    pub fn feed(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.buf.push_str(delta);
        if self.buf.len() > self.window {
            // Keep only the tail; clip at a char boundary so UTF-8 stays valid.
            let cut = self.buf.len() - self.window;
            let cut = floor_char_boundary(&self.buf, cut);
            self.buf.drain(..cut);
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.last_report = None;
        self.episodes = 0;
    }

    /// Scan the current window; returns Some(info) on a confident repetition
    /// (cooldown-gated per episode), None otherwise.
    pub fn scan(&mut self) -> Option<LoopScanInfo> {
        let text = self.buf.as_str();
        let n = text.len();
        let max_p = self.max_cycle.min(n / 3);
        if n < self.min_cycle * 3 || max_p < self.min_cycle {
            return None;
        }
        let bytes = text.as_bytes();
        let mut best: Option<LoopScanInfo> = None;
        // Search periods shortest-first: the classic repetition trap is a small
        // cycle. For each period p, walk backwards in p-sized blocks from the
        // tail counting consecutive byte-identical blocks; longest run wins.
        for p in self.min_cycle..=max_p {
            let tail = &bytes[n - p..];
            let mut run = 0usize;
            let mut i = n as isize - 2 * p as isize;
            while i >= 0 {
                let start = i as usize;
                if &bytes[start..start + p] == tail {
                    run += 1;
                    i -= p as isize;
                } else {
                    break;
                }
            }
            if run < 1 {
                continue;
            }
            let covered = (run + 1) * p;
            let coverage = covered as f64 / n as f64;
            // Independent phase agreement across the covered span.
            let span_start = (i as isize + p as isize).max(0) as usize;
            let body = &bytes[span_start..span_start + covered];
            let mut phases = 0usize;
            for o in 0..p {
                let seg = &body[o.min(body.len())..];
                if seg.len() < 2 {
                    continue;
                }
                let first = seg[0];
                if seg.iter().step_by(p).all(|&c| c == first) {
                    phases += 1;
                }
            }
            let phase_bonus = if phases <= 1 {
                0.8
            } else if phases == 2 {
                0.9
            } else {
                1.0
            };
            let confidence = (coverage * phase_bonus).min(1.0);
            let cand = LoopScanInfo {
                cycle: p,
                repeats: run + 1,
                coverage: (coverage * 1000.0).round() / 1000.0,
                phases,
                confidence: (confidence * 1000.0).round() / 1000.0,
                sample: text[n - p..].chars().take(80).collect(),
            };
            let better = match &best {
                None => true,
                Some(b) => cand.confidence > b.confidence,
            };
            if better {
                best = Some(cand);
            }
        }
        let best = best?;
        if best.confidence < self.threshold {
            return None;
        }
        if let Some(last) = self.last_report {
            if last.elapsed() < self.cooldown {
                return None;
            }
        }
        self.episodes += 1;
        self.last_report = Some(std::time::Instant::now());
        Some(best)
    }
}

impl Default for ThinkingLoopDetector {
    fn default() -> Self {
        Self::new()
    }
}

/// Stateful zero-latency stream prefix filter for `[[CHAT_TITLE: ...]]` and `[[CHAT_META: title="..." ...]]`.
pub struct StreamMetaParser {
    enabled: bool,
    decided: bool,
    buf: String,
}

impl StreamMetaParser {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            decided: !enabled,
            buf: String::new(),
        }
    }

    /// Push a streamed text delta. Returns `(Some((title, summary)), visible_text)` once
    /// a leading `[[CHAT_TITLE:...]]` or `[[CHAT_META:...]]` tag completes, or `(None, visible_text)`.
    pub fn push(&mut self, delta: &str) -> (Option<(String, String)>, String) {
        if !self.enabled || self.decided {
            return (None, delta.to_string());
        }
        self.buf.push_str(delta);
        let trimmed = self.buf.trim_start();
        if trimmed.is_empty() {
            if self.buf.len() >= 24 {
                self.decided = true;
                return (None, std::mem::take(&mut self.buf));
            }
            return (None, String::new());
        }
        const P_TITLE: &str = "[[chat_title:";
        const P_META: &str = "[[chat_meta:";
        let low_head: String = trimmed
            .chars()
            .take(P_TITLE.len())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let matched_prefix = if low_head.starts_with(P_TITLE) {
            Some(P_TITLE)
        } else if low_head.starts_with(P_META) {
            Some(P_META)
        } else {
            None
        };
        let Some(prefix) = matched_prefix else {
            let could_match = P_TITLE.starts_with(&low_head) || P_META.starts_with(&low_head);
            if could_match && self.buf.len() < 48 {
                return (None, String::new());
            }
            self.decided = true;
            return (None, std::mem::take(&mut self.buf));
        };
        let prefix_byte_len: usize = trimmed.chars().take(prefix.len()).map(|c| c.len_utf8()).sum();
        if let Some(rel_end) = trimmed[prefix_byte_len..].find("]]") {
            let inner = &trimmed[prefix_byte_len..prefix_byte_len + rel_end];
            let parsed = if prefix == P_TITLE {
                (format_clean_chat_title(inner), String::new())
            } else {
                let (t, _) = parse_chat_meta_tag(inner);
                (format_clean_chat_title(&t), String::new())
            };
            let after = &trimmed[prefix_byte_len + rel_end + 2..];
            let visible = after.trim_start_matches(['\r', '\n']).to_string();
            self.buf.clear();
            self.decided = true;
            return (Some(parsed), visible);
        }
        if self.buf.len() > 280 {
            self.decided = true;
            return (None, std::mem::take(&mut self.buf));
        }
        (None, String::new())
    }

    pub fn finish(&mut self) -> String {
        if self.buf.is_empty() {
            String::new()
        } else {
            self.decided = true;
            std::mem::take(&mut self.buf)
        }
    }
}

impl AgentRuntime {
    pub fn new(db: Arc<Database>, cfg: Arc<Mutex<AppConfig>>, engine: Arc<EngineManager>) -> Arc<Self> {
        // Use connect_timeout instead of a fixed whole-request timeout so large
        // 60k-100k+ token prefills and long multi-minute streams are governed by
        // per-chunk idle timeouts instead (ported from agy-local-web v5.0.4).
        let http_client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(20))
            .build()
            .unwrap_or_default();
        Arc::new(Self {
            db,
            cfg,
            engine,
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            queues: Arc::new(Mutex::new(HashMap::new())),
            gen_counter: Arc::new(AtomicU64::new(1)),
            http_client,
            shell_pool: ShellPool::new(),
            approvals: Arc::new(Mutex::new(HashMap::new())),
            helper_llm_inflight: Arc::new(AtomicUsize::new(0)),
            turn_done_since: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub async fn resolve_upstream(&self, conv_model: &str) -> ResolvedUpstream {
        let cfg = self.cfg.lock().await.clone();
        let local_base = cfg.llama_base_url();
        if let Some(conn) = self.db.get_setting("llm_connection") {
            let ptype = conn["type"].as_str().unwrap_or("llama_cpp");
            let url = conn["base_url"].as_str().unwrap_or("").trim().trim_end_matches('/').to_string();
            let api_key = conn["api_key"].as_str().unwrap_or("").to_string();
            let conn_model = conn["model"].as_str().unwrap_or("auto");
            let is_custom = !url.is_empty()
                && (ptype != "llama_cpp" || normalize_url_cmp(&url) != normalize_url_cmp(&local_base));
            if is_custom {
                let model = if !conv_model.is_empty() && conv_model != "auto" {
                    conv_model.to_string()
                } else {
                    conn_model.to_string()
                };
                return ResolvedUpstream {
                    base_url: url,
                    api_key,
                    model,
                    is_local_managed: false,
                };
            }
        }
        let fallback_model = if !conv_model.is_empty() && conv_model != "auto" {
            conv_model.to_string()
        } else if !cfg.engine.model_path.is_empty() {
            let clean = clean_model_display_name(&cfg.engine.model_path);
            if clean.is_empty() {
                "auto".to_string()
            } else {
                clean
            }
        } else {
            "auto".to_string()
        };
        ResolvedUpstream {
            base_url: local_base,
            api_key: String::new(),
            model: fallback_model,
            is_local_managed: true,
        }
    }

    async fn emit_live_event_if_open(&self, cid: &str, event: &str, data: serde_json::Value) {
        let turn_opt = { self.active_turns.lock().await.get(cid).cloned() };
        if let Some(t) = turn_opt {
            if !t.finished.load(Ordering::SeqCst) {
                t.emit(event, data).await;
            }
        }
    }

    async fn generate_initial_sidebar_meta(
        &self,
        cid: &str,
        first_prompt: &str,
        upstream: &ResolvedUpstream,
        turn: &LiveTurn,
    ) {
        // v2.2.1: mark this helper request in-flight so the main turn path
        // skips its Strata ensure_loaded probe (which POSTs /v1/load and can
        // reset the single slot, evicting the conversation's KV prefix).
        let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);

        let text = first_prompt.trim();
        if text.is_empty() || upstream.base_url.trim().is_empty() {
            return;
        }
        let sys_msg = "You are naming a new chat in a sidebar that shows TWO distinct lines: a short header title and a very short subtitle summary underneath it. Return ONLY valid JSON with two keys: {\"title\": \"...\", \"summary\": \"...\"}. Rules: `title` must be a punchy 2-5 word header (max 42 chars, no trailing period). `summary` must be a very short 1-sentence subtitle (6-14 words, max 95 chars) describing what the user is asking for, and MUST NOT repeat the title verbatim. Plain text only, no markdown or emojis.";
        let prompt_clip = truncate_chars(text, 700);
        let user_msg = format!("Opening message:\n{}", prompt_clip);

        let url = format!("{}/chat/completions", upstream.base_url.trim_end_matches('/'));
        let body = json!({
            "model": if upstream.model.is_empty() { "auto" } else { &upstream.model },
            "messages": [
                {"role": "system", "content": sys_msg},
                {"role": "user", "content": user_msg}
            ],
            "max_tokens": 256,
            "temperature": 0.3,
            "stream": false
        });
        let mut req = self.http_client.post(&url).timeout(std::time::Duration::from_secs(14)).json(&body);
        if !upstream.api_key.is_empty() {
            req = req.bearer_auth(&upstream.api_key);
        }
        if let Ok(resp) = req.send().await {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<serde_json::Value>().await {
                    let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
                    let (title, summary) = parse_title_and_summary(raw);
                    if !title.is_empty() {
                        let _ = self.db.update_conversation(cid, Some(&title), None, None, None, None, None, None, None, None, None);
                        turn.emit("title", json!({"title": title})).await;
                    }
                    if !summary.is_empty() {
                        let _ = self.db.set_conversation_summary(cid, &summary);
                        turn.emit("summary", json!({"summary": summary})).await;
                    }
                }
            }
        }
    }

    /// v2.2.11 (ported from agy-local-web v5.3.3): minimal one-shot non-streaming
    /// chat completion used by the mid-turn compaction checkpoint. Returns None
    /// on any transport/HTTP/parse failure so callers can fall back to the
    /// deterministic snapshot text. Callers wrap this in a HelperLlmGuard.
    async fn one_shot_chat_completion(
        &self,
        upstream: &ResolvedUpstream,
        prompt: &str,
        max_tokens: i64,
    ) -> Option<String> {
        if upstream.base_url.trim().is_empty() {
            return None;
        }
        let url = format!("{}/chat/completions", upstream.base_url.trim_end_matches('/'));
        let body = json!({
            "model": if upstream.model.is_empty() { "auto" } else { &upstream.model },
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": max_tokens.max(256),
            "temperature": 0.2,
            "stream": false
        });
        let mut req = self.http_client.post(&url).timeout(std::time::Duration::from_secs(30)).json(&body);
        if !upstream.api_key.is_empty() {
            req = req.bearer_auth(&upstream.api_key);
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
        let cleaned = strip_thinking_blocks(raw).trim().to_string();
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    }

    /// Generate or refresh the LLM-driven sidebar summary for a conversation.
    pub async fn refresh_conversation_summary(&self, cid: &str, allow_heuristic_fallback: bool) -> Option<String> {
        // v2.2.3 (port of agy-local-web v5.1.6): the summary is generated IN
        // THE CHAT CONTEXT — a real chat/completions request whose transcript
        // is the conversation's own replayed history (build_resume_history)
        // plus a bookkeeping ask, sent with the SAME system prompt the main
        // turn uses so the engine reuses the conversation's cached KV prefix
        // instead of treating the helper as a brand-new chat and evicting it.
        // The response is persisted as a HIDDEN message (never rendered) and
        // folded into the conversations.summary sidebar field.
        let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);

        let conv = self.db.get_conversation(cid)?;
        let msgs = self.db.get_messages(cid);
        let turns: Vec<_> = msgs
            .iter()
            .filter(|m| (m.role == "user" || m.role == "assistant") && !m.content.trim().is_empty())
            .collect();
        if turns.is_empty() {
            return None;
        }

        let upstream = self.resolve_upstream(&conv.model).await;
        let can_call_llm = !upstream.base_url.trim().is_empty()
            && (!upstream.is_local_managed || self.engine.status().await.healthy);

        let mut summary = String::new();
        if can_call_llm {
            // In-context transcript: the same history replay the main turn
            // uses (done rows, hidden bookkeeping rows included so the prefix
            // stays warm), rendered through build_resume_history.
            let history: Vec<serde_json::Value> = msgs
                .iter()
                .filter(|m| m.status == "done" && (m.role == "user" || m.role == "assistant") && !m.content.trim().is_empty())
                .map(|m| json!({"id": m.id, "role": m.role, "content": m.content, "tools": m.tools}))
                .collect();
            let (history_text, _count, _est) = build_resume_history(&history, None, 0);

            let workspace = if conv.workspace.trim().is_empty() {
                self.cfg.lock().await.default_workspace.clone()
            } else {
                PathBuf::from(&conv.workspace)
            };
            let system_prompt = self.build_turn_system_prompt(&conv, &workspace, false).await;

            let mut ctx_messages: Vec<serde_json::Value> =
                vec![json!({"role": "system", "content": system_prompt})];
            if !history_text.is_empty() {
                ctx_messages.push(json!({"role": "user", "content": history_text}));
                ctx_messages.push(json!({
                    "role": "assistant",
                    "content": "Understood. I have reviewed the prior conversation context and will continue from here."
                }));
            }
            let prev_note = if !conv.summary.trim().is_empty() {
                format!(" Earlier sidebar summary: {}", conv.summary.trim())
            } else {
                String::new()
            };
            ctx_messages.push(json!({"role": "user", "content": format!(
                "[BOOKKEEPING] Internal housekeeping request — do NOT answer this as a chat turn, do NOT address the user, and do NOT repeat any prior work.{prev_note}\n\
                 Summarize the conversation so far as ONE plain-text sentence for a sidebar preview (max 160 characters). No markdown, no quotes, no emojis, no leading 'Summary:'. State what the discussion is about or the current outcome. If an earlier summary is provided, fold in any new developments.\n\
                 Reply with ONLY that one sentence."
            )}));

            let url = format!("{}/chat/completions", upstream.base_url.trim_end_matches('/'));
            let body = json!({
                "model": if upstream.model.is_empty() { "auto" } else { &upstream.model },
                "messages": ctx_messages,
                "max_tokens": 256,
                "temperature": 0.3,
                "stream": false
            });
            let mut req = self.http_client.post(&url).timeout(std::time::Duration::from_secs(60)).json(&body);
            if !upstream.api_key.is_empty() {
                req = req.bearer_auth(&upstream.api_key);
            }
            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<serde_json::Value>().await {
                        let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
                        summary = clean_sidebar_text(raw, 160);
                    }
                }
            }

            // v2.2.3: persist the summary as a HIDDEN bookkeeping message so
            // every later request in this conversation replays it (KV prefix
            // stays warm) while the chat UI never renders it.
            if !summary.is_empty() {
                let _ = self.db.add_message_with_flags(cid, "assistant", &summary, "done", true);
            }
        }

        if summary.is_empty() && allow_heuristic_fallback && conv.summary.trim().is_empty() {
            if let Some(last) = turns.iter().rev().find(|m| m.role == "assistant").or_else(|| turns.last()) {
                summary = clean_sidebar_text(&last.content, 160);
            }
        }

        if summary.is_empty() || summary == conv.summary {
            return if conv.summary.is_empty() { None } else { Some(conv.summary) };
        }
        let _ = self.db.set_conversation_summary(cid, &summary);
        self.emit_live_event_if_open(cid, "summary", json!({"summary": summary})).await;
        Some(summary)
    }

    pub async fn is_running(&self, cid: &str) -> bool {
        let map = self.active_turns.lock().await;
        map.get(cid).map(|t| !t.finished.load(Ordering::SeqCst)).unwrap_or(false)
    }

    /// v2.2.14 (ported from agy-local-web v5.3.7 leak fix): evict finished
    /// LiveTurns older than the retention window. Each LiveTurn holds up to
    /// 2000 buffered SSE frames plus a broadcast channel; without this they
    /// accumulate for the process lifetime (one per conversation).
    pub fn sweep_finished_turns(&self) {
        const TURN_RETENTION_SECS: f64 = 2.0 * 3600.0;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let cids: Vec<String> = match self.active_turns.try_lock() {
            Ok(map) => map.keys().cloned().collect(),
            Err(_) => return,
        };
        for cid in cids {
            let is_done = match self.active_turns.try_lock() {
                Ok(map) => map.get(&cid).map(|t| t.finished.load(Ordering::SeqCst)).unwrap_or(false),
                Err(_) => continue,
            };
            if !is_done {
                if let Ok(mut m) = self.turn_done_since.try_lock() {
                    m.remove(&cid);
                }
                continue;
            }
            let first_done = {
                let mut m = match self.turn_done_since.try_lock() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                *m.entry(cid.clone()).or_insert(now)
            };
            if now - first_done >= TURN_RETENTION_SECS {
                if let Ok(mut m) = self.turn_done_since.try_lock() {
                    m.remove(&cid);
                }
                if let Ok(mut map) = self.active_turns.try_lock() {
                    map.remove(&cid);
                }
            }
        }
    }

    pub async fn get_turn_gen(&self, cid: &str) -> u64 {
        let map = self.active_turns.lock().await;
        map.get(cid).map(|t| t.gen).unwrap_or(0)
    }

    pub async fn get_queue(&self, cid: &str) -> Vec<String> {
        let q = self.queues.lock().await;
        q.get(cid)
            .map(|dq| dq.iter().map(|i| i.prompt.clone()).collect())
            .unwrap_or_default()
    }

    pub async fn clear_queue(&self, cid: &str) {
        self.queues.lock().await.remove(cid);
    }

    pub async fn cancel_turn(&self, cid: &str) -> bool {
        let cancelled = {
            let map = self.active_turns.lock().await;
            match map.get(cid) {
                Some(turn) if !turn.finished.load(Ordering::SeqCst) => {
                    turn.cancel();
                    true
                }
                _ => false,
            }
        };
        // Audit H1 (v2.1.0): cancelling a turn also rejects any pending approvals
        // for that conversation, so a parked turn terminates promptly instead of
        // waiting out the 300s approval timeout.
        let ids: Vec<String> = self
            .approvals
            .lock()
            .await
            .iter()
            .filter(|(_, a)| a.conversation_id == cid)
            .map(|(k, _)| k.clone())
            .collect();
        for aid in ids {
            self.resolve_approval(&aid, false).await;
        }
        cancelled
    }

    /// Audit H1 (v2.1.0): pending approval requests for a conversation (UI dock).
    pub async fn list_pending_approvals(&self, cid: &str) -> Vec<Value> {
        self.approvals
            .lock()
            .await
            .values()
            .filter(|a| a.conversation_id == cid)
            .map(|a| a.to_public_json())
            .collect()
    }

    /// Audit H1 (v2.1.0): resolve a pending approval (Allow = true / Deny = false).
    /// Emits `approval_resolved` on the live turn when one is active.
    pub async fn resolve_approval(&self, approval_id: &str, approved: bool) -> bool {
        let item = self.approvals.lock().await.remove(approval_id);
        let Some(ap) = item else {
            return false;
        };
        let ok = ap.resolve(approved);
        let turn_opt = { self.active_turns.lock().await.get(&ap.conversation_id).cloned() };
        if let Some(t) = turn_opt {
            if !t.finished.load(Ordering::SeqCst) {
                t.emit(
                    "approval_resolved",
                    json!({"approval_id": approval_id, "approved": approved}),
                )
                .await;
            }
        }
        ok
    }

    /// Audit H1 (v2.1.0): park the turn until the operator Allow/Denies the tool
    /// call (300s timeout) or the turn is cancelled. Returns whether approved.
    async fn request_approval(
        &self,
        cid: &str,
        turn: &Arc<LiveTurn>,
        tool_name: &str,
        args: &Value,
        diff: &str,
    ) -> bool {
        let aid = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        let ap = PendingApproval {
            id: aid.clone(),
            conversation_id: cid.to_string(),
            tool_name: tool_name.to_string(),
            args: args.clone(),
            diff: diff.to_string(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
            tx: Arc::new(std::sync::Mutex::new(Some(tx))),
        };
        let pub_json = ap.to_public_json();
        self.approvals.lock().await.insert(aid.clone(), ap);
        turn.emit("approval_required", pub_json).await;

        // Park until the operator decides, the turn is cancelled, or 300s elapse.
        // (tokio::sync::Notify is not Clone, so cancellation is observed by polling
        // the turn's cancelled flag — parity with agy-local-web's select! behavior.)
        let turn_for_poll = turn.clone();
        let res = tokio::select! {
            _ = async {
                loop {
                    if turn_for_poll.cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            } => false,
            _ = tokio::time::sleep(std::time::Duration::from_secs(300)) => false,
            r = rx => r.unwrap_or(false),
        };
        self.approvals.lock().await.remove(&aid);
        res
    }

    pub async fn subscribe_turn(&self, cid: &str) -> Option<(Vec<SseFrame>, broadcast::Receiver<SseFrame>, bool)> {
        let turn = {
            let map = self.active_turns.lock().await;
            map.get(cid).cloned()
        }?;
        let history = turn.history.lock().await.clone();
        let rx = turn.tx.subscribe();
        let finished = turn.finished.load(Ordering::SeqCst);
        Some((history, rx, finished))
    }

    /// Start a new turn or enqueue it if one is already active for `cid`. Returns `(gen, was_queued)`.
    pub async fn start_or_queue(self: &Arc<Self>, cid: &str, prompt: &str, force_compact: bool) -> Result<(u64, bool)> {
        if self.is_running(cid).await {
            let mut qs = self.queues.lock().await;
            qs.entry(cid.to_string()).or_default().push_back(QueuedPrompt {
                prompt: prompt.to_string(),
                force_compact,
            });
            let g = self.get_turn_gen(cid).await;
            return Ok((g, true));
        }
        let gen = self.start_turn(cid, prompt, force_compact).await?;
        Ok((gen, false))
    }

    pub async fn start_turn(self: &Arc<Self>, cid: &str, prompt: &str, force_compact: bool) -> Result<u64> {
        let gen = self.gen_counter.fetch_add(1, Ordering::SeqCst);
        let initial_turn = Arc::new(LiveTurn::new(gen));
        {
            let mut map = self.active_turns.lock().await;
            map.insert(cid.to_string(), initial_turn.clone());
        }

        let this = self.clone();
        let cid_owned = cid.to_string();
        let mut cur_prompt = prompt.to_string();
        let mut cur_compact = force_compact;
        let mut cur_turn = initial_turn;

        tokio::spawn(async move {
            loop {
                this.clone()
                    .run_turn_loop(cid_owned.clone(), cur_prompt, cur_compact, cur_turn.clone())
                    .await;
                cur_turn.finished.store(true, Ordering::SeqCst);

                if cur_turn.cancelled.load(Ordering::SeqCst) {
                    break;
                }
                let next_opt = {
                    let mut qs = this.queues.lock().await;
                    qs.get_mut(&cid_owned).and_then(|dq| dq.pop_front())
                };
                let Some(next) = next_opt else {
                    break;
                };
                let next_gen = this.gen_counter.fetch_add(1, Ordering::SeqCst);
                let next_turn = Arc::new(LiveTurn::new(next_gen));
                {
                    let mut map = this.active_turns.lock().await;
                    map.insert(cid_owned.clone(), next_turn.clone());
                }
                cur_prompt = next.prompt;
                cur_compact = next.force_compact;
                cur_turn = next_turn;
            }
        });

        Ok(gen)
    }

    pub async fn context_usage(&self, cid: &str) -> serde_json::Value {
        let cfg = self.cfg.lock().await.clone();
        let msgs = self.db.get_messages(cid);
        let est_chars: usize = msgs.iter().map(|m| m.content.len() + m.thoughts.len()).sum();
        let est_tokens = (est_chars as u64) / 4;

        let mut prompt_tokens = est_tokens;
        let mut ctx_window = cfg.engine.ctx_size as u64;
        for m in msgs.iter().rev() {
            if let Some(pt) = m.usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
                if pt > 0 {
                    prompt_tokens = pt + m.usage.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                    break;
                }
            }
        }

        let mut source = if prompt_tokens > 0 { "message" } else { "estimate" };
        let mut is_est = prompt_tokens == est_tokens && prompt_tokens > 0;
        if let Some((live_past, live_ctx)) = self.engine.probe_live_context(None, None).await {
            if live_ctx > 0 {
                ctx_window = live_ctx;
            }
            if live_past > 0 {
                prompt_tokens = live_past;
                source = "engine";
                is_est = false;
            }
        }

        let pct = if ctx_window > 0 {
            ((prompt_tokens as f64 / ctx_window as f64) * 100.0).min(100.0)
        } else {
            0.0
        };
        json!({
            "prompt_tokens": prompt_tokens,
            "context_native": ctx_window,
            "source": source,
            "used": prompt_tokens,
            "context_window": ctx_window,
            "percent": (pct * 10.0).round() / 10.0,
            "estimated": is_est,
        })
    }

    /// v2.2.3 (port of agy-local-web v5.1.6): compose the turn system prompt
    /// (persona + workspace + skills + behavioral blocks + chat-title header).
    /// Extracted from `run_turn_loop` so the in-context bookkeeping summary
    /// helper can replay the IDENTICAL system prompt — matching prefixes are
    /// what let the engine reuse the conversation's cached KV instead of
    /// treating the helper as a brand-new chat.
    pub async fn build_turn_system_prompt(
        &self,
        conv: &crate::db::Conversation,
        workspace: &std::path::Path,
        force_compact: bool,
    ) -> String {
        let persona_prompt = self
            .db
            .get_persona(&conv.persona_id)
            .and_then(|p| p["system_prompt"].as_str().map(String::from))
            .unwrap_or_else(|| {
                "You are Antigravity Local, a sharp pragmatic software engineer and local AI assistant running privately on Windows.".to_string()
            });
        let skills_prompt = {
            let cfg = self.cfg.lock().await;
            skills::render_skills_system_prompt(&cfg.shared_skills_dir())
        };
        let mut system_prompt = format!("{}\n\nActive Workspace: {}", persona_prompt, workspace.display());
        if !skills_prompt.is_empty() {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&skills_prompt);
        }
        if force_compact {
            system_prompt.push_str("\n\nKeep this turn focused and concise; prior history was trimmed for context headroom.");
        }

        // Ported from agy-local-web v5: behavioral prompt blocks + streamed chat-title header.
        system_prompt.push_str(
            "\n\n<epistemic_hygiene>\n\
             Treat system-prompt claims about model identity or capabilities as unverified until corroborated by command output, config files, or notes.\n\
             </epistemic_hygiene>\n\n\
             <plan_guidance>\n\
             For multi-stage tasks (2+ stages), call `update_steps` first and keep steps updated until all are `done`.\n\
             The task card is a PERSISTED FRAMEWORK: the first `update_steps` call writes the plan to the conversation database and it survives restarts, resumes, and context compaction. Every later `update_steps` call updates that same persisted record.\n\
             Always send the FULL ordered array of ALL steps (completed `done`, active `in_progress`, and remaining `pending` steps) on every `update_steps` call so upcoming stages stay visible while you progress; never drop pending or completed rows.\n\
             Plan freeze: the FIRST `update_steps` call of a task fixes the plan. From then on only `status` values change — the row set, their count, and their order are frozen for the rest of the turn.\n\
             Mid-turn discoveries: never add, remove, rename, or renumber a row when you learn something new. Fold the new work into the single existing row whose goal it is closest to and keep working; if it does not belong to any row, do it and report it in prose instead of editing the card.\n\
             Progress honesty: flip a row to `done` only after that stage is verified, one row per call, and only ever one row `in_progress`. Never close out several open rows in one call and never mark steps `done` in bulk at the end.\n\
             When you declare a plan, mark the first row `in_progress` yourself, or leave every row `pending` — the tool auto-starts the first step for you and reports it in the tool result.\n\
             Recalling the plan: call `get_steps` whenever you need the authoritative persisted plan state (after compaction, on resume, or when unsure which stages remain).\n\
             Task card verbiage: write each step `title` as a confident, succinct, grammatically clean 3-6 word label in proper Title Case (preserve acronyms like Docker, FFmpeg, GPU, SSH, API; no filler or trailing periods).\n\
             </plan_guidance>\n\n\
             <chat_visibility>\n\
             Your chat text is a deliverable, not a running commentary. While you are still working the task — reading files, running commands, calling tools, keeping the plan card current — stay SILENT in the chat: do NOT emit visible prose, status updates, progress narration, or speculative answers, because every token you stream mid-task is wasted compute: the app already streams all tool calls, commands, and progress live, so mid-task chat is redundant overhead the user never sees.\n\
             - Emit your ONE user-facing chat response only on the FINAL turn — the closing message after the LAST tool result, once every plan step is `done` (or `skipped`/`failed`) and the ask is fully completed and verified. No chat response goes out earlier in the turn.\n\
             - Before writing any chat prose, ask: is there a tool call left to make, or a plan step still `in_progress` or `pending`? If yes — write ZERO prose and make the next tool call (and `update_steps`) instead. A text-only reply while steps remain open is a contract violation.\n\
             - Intermediate progress belongs in the persisted task card (`update_steps`), the activity stream, and tool calls — never in chat text.\n\
             - Do NOT end the turn with a text-only message while any plan step is still `in_progress` or `pending`; keep calling tools (and `update_steps`) until the work is actually finished.\n\
             - If the user asks a direct conversational question that needs no tools, answer it normally — this rule targets mid-task narration during multi-stage work, not ordinary replies.\n\
             - The final response may be thorough and well structured, but carries only results, decisions, and verification — not play-by-play narration of how you got there.\n\
             </chat_visibility>\n\n\
             <section_formatting>\n\
             When structuring answers, summaries, or artifacts with section headings, use confident, succinct, properly capitalized Title-Case headings that directly state the topic (preserve technical acronyms like Docker, FFmpeg, GPU, SSH, API; no filler phrases, quotes, or trailing colons/periods).\n\
             </section_formatting>",
        );
        system_prompt.push_str(
            "\n\n<conversation_title>\n\
             At the very start of your response (first line, before any visible prose), emit a single compact hidden header:\n\
             [[CHAT_TITLE: <3-5 word Title-Case label>]]\n\
             Style rules:\n\
             - Confident, direct, grammatically correct, and properly capitalized in Title Case.\n\
             - Succinctly capture the core task or ask (preserve acronyms/names like Docker, FFmpeg, GPU, SSH, API).\n\
             - Never include quotes, trailing periods, or filler prefixes (no \"Help with\", \"Question about\", or \"Checking\").\n\
             - Reference examples:\n\
               Run Docker FFmpeg Version\n\
               Uninstall Unsloth And Daemon\n\
               Web Server Access Troubleshooting\n\
               Install Sportarr Docker Container\n\
             The UI strips this line automatically and updates the sidebar chat title as you stream.\n\
             </conversation_title>",
        );
        // v2.2.11 (ported from agy-local-web v5.3.3): the compaction protocol is
        // part of the system prompt so every request (and every post-compaction
        // continuation) knows the preservation contract: tool definitions and the
        // pinned initial user request are never compacted.
        system_prompt.push_str("\n\n");
        system_prompt.push_str(COMPACTION_PROTOCOL);
        system_prompt
    }

    async fn run_turn_loop(
        self: Arc<Self>,
        cid: String,
        prompt: String,
        force_compact: bool,
        turn: Arc<LiveTurn>,
    ) {
        let _ = self.db.add_message(&cid, "user", &prompt, "done");
        // v2.2.2: post-confirmation backup cleanup (ported from agy-local-web
        // v5.1.4). A new user message is explicit proof the user saw the
        // previous turn's file changes and moved on, so backup sets older than
        // the 24h grace window can be pruned. Never touches the current turn's
        // sets (created after the message timestamp) — those stay until the
        // next confirmation.
        {
            let db = self.db.clone();
            tokio::task::spawn_blocking(move || {
                let removed = backups::sweep_backups(&db);
                if removed > 0 {
                    tracing::info!(removed, "pruned confirmed stale file backup sets");
                }
            });
        }
        let assistant_msg = match self.db.add_message(&cid, "assistant", "", "streaming") {
            Ok(m) => m,
            Err(e) => {
                turn.emit("error", json!({"error": e.to_string()})).await;
                return;
            }
        };
        let msg_id = assistant_msg.id.clone();

        let mut is_new_conv = false;
        if let Some(conv) = self.db.get_conversation(&cid) {
            is_new_conv = conv.title == "New Conversation" || conv.title == "New Chat" || conv.title.trim().is_empty();
            if is_new_conv {
                let first_part = prompt
                    .split("[Attached")
                    .next()
                    .unwrap_or(&prompt)
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or(&prompt);
                let snippet: String = first_part.trim().chars().take(48).collect();
                let clean = snippet.trim();
                if !clean.is_empty() {
                    // Placeholder only — the authoritative Title-Case title arrives from
                    // generate_initial_sidebar_meta or a streamed [[CHAT_TITLE: ...]] header.
                    let _ = self.db.update_conversation(&cid, Some(clean), None, None, None, None, None, None, None, None, None);
                    turn.emit("title", json!({"title": clean})).await;
                }
            }
        }

        turn.emit("start", json!({"message_id": msg_id, "conversation_id": cid, "gen": turn.gen})).await;

        let conv = match self.db.get_conversation(&cid) {
            Some(c) => c,
            None => {
                turn.emit("error", json!({"error": "Conversation not found"})).await;
                return;
            }
        };

        // Audit H1 (v2.1.0, ported from agy-local-web v5.1.1): the approval gate is
        // derived from the per-conversation flags and actually enforced:
        //  - allow_all_tools = false (new default) -> "standard" mode: file-modifying
        //    tools and run_command/send_command_input require human approval.
        //  - review_file_edits = true -> file-modifying tools ALWAYS require inline
        //    Allow/Deny review, even when auto-approve (yolo) is ON.
        // The effective mode is echoed to the UI via an "approval_mode" event so the
        // operator can always see whether the agent is running unattended.
        let allow_all = conv.allow_all_tools;
        let review_edits = conv.review_file_edits;
        let approval_mode = if allow_all { "yolo" } else { "standard" };
        let review_file_edits = review_edits;
        turn.emit(
            "approval_mode",
            json!({
                "mode": approval_mode,
                "allow_all_tools": allow_all,
                "review_file_edits": review_edits,
            }),
        )
        .await;

        let upstream = self.resolve_upstream(&conv.model).await;

        // Lazy-load managed llama.cpp on first inference message!
        if upstream.is_local_managed {
            // v2.2.1: never POST /v1/load while a background one-shot helper (sidebar
            // title / summary) is in flight. A load can reset the single inference slot
            // and evict the main conversation's KV prefix — the exact mechanism behind
            // "brand new 20-200 token chat right after I finish" dumping the whole
            // conversation out of engine memory. Wait briefly instead; if a helper is
            // still running, skip the probe (the model is evidently up — the helper
            // just talked to it) and let the turn proceed warm.
            let mut waited = 0;
            while self.helper_llm_inflight.load(Ordering::SeqCst) > 0 && waited < 40 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                waited += 1;
            }
            if self.helper_llm_inflight.load(Ordering::SeqCst) == 0 {
                let cfg_snap = self.cfg.lock().await.clone();
                if cfg_snap.engine.lazy_load {
                    turn.emit("thought", json!({"delta": "Waking local llama.cpp engine..."})).await;
                    if let Err(e) = self.engine.ensure_loaded().await {
                        let err = format!("Engine load failed: {}", e);
                        let _ = self.db.update_message(&msg_id, &err, "", &json!([]), &json!([]), &json!({}), &json!([]), "error");
                        turn.emit("error", json!({"error": err})).await;
                        return;
                    }
                }
            } else {
                tracing::info!("turn start: helper LLM call still in flight; skipping engine load probe to protect KV slot");
            }
        }
        self.engine.touch_activity();

        if is_new_conv && !prompt.trim().is_empty() {
            let can_init_meta = !upstream.is_local_managed || self.engine.status().await.healthy;
            if can_init_meta {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    self.generate_initial_sidebar_meta(&cid, &prompt, &upstream, &turn),
                )
                .await;
            }
        }

        let workspace = if conv.workspace.trim().is_empty() {
            self.cfg.lock().await.default_workspace.clone()
        } else {
            PathBuf::from(&conv.workspace)
        };

        // Compose persona + shared skills system prompt
        // v2.2.3: extracted into build_turn_system_prompt so the in-context
        // bookkeeping summary helper can replay the IDENTICAL prefix (KV reuse).
        let system_prompt = self
            .build_turn_system_prompt(&conv, &workspace, force_compact)
            .await;

        // Only allow streamed [[CHAT_TITLE:...]] to replace the sidebar title for new chats.
        let allow_ai_title = is_new_conv
            || conv.title.trim().is_empty()
            || conv.title == "New Chat"
            || conv.title == "New Conversation"
            || conv.title.starts_with("Chat ");
        let mut meta_from_llm = false;

        // v2.2.0 (ported from agy-local-web v5.1.2): cold-resume guard. When a turn
        // starts by reconstructing history from the DB (picking a conversation back
        // up cold), replay it verbatim but cap the replay at 75% of the UI-set
        // compaction limit so the first request always leaves headroom for the
        // system prompt, tool schemas, the new prompt, and generation before the
        // mid-turn threshold compaction takes over at 100%.
        let compaction_limit = self
            .db
            .get_setting("llm_connection")
            .and_then(|c| c["compaction_token_threshold"].as_i64())
            .filter(|t| *t >= 4_000)
            .unwrap_or(96_000) as usize;
        let cold_start_cap = (compaction_limit / 4) * 3;

        let history_raw = self.db.get_messages(&cid);
        let history: Vec<serde_json::Value> = history_raw
            .iter()
            .filter(|m| {
                // Only completed turns replay: a previously interrupted (error /
                // cancelled) assistant row is exactly the kind of dead weight that
                // pushes a cold resume over the context limit.
                m.id != msg_id
                    && m.status == "done"
                    && (m.role == "user" || m.role == "assistant")
                    && !m.content.trim().is_empty()
            })
            .map(|m| {
                json!({
                    "id": m.id,
                    "role": m.role,
                    "content": m.content,
                    "tools": m.tools,
                })
            })
            .collect();
        // v2.2.11 (ported from agy-local-web v5.3.3): the root (first) user
        // request is pinned verbatim as a first-class message below, so exclude
        // it from the history replay — no cap can then trim it away.
        let root_msg_id: Option<String> = history_raw
            .iter()
            .find(|m| m.role == "user" && !m.content.trim().is_empty())
            .map(|m| m.id.clone());
        let history_for_replay: Vec<serde_json::Value> = if let Some(ref rid) = root_msg_id {
            history
                .into_iter()
                .filter(|m| m["id"].as_str() != Some(rid.as_str()))
                .collect()
        } else {
            history
        };
        // The Windows build has no persisted compaction anchors yet (compaction is
        // payload-only), so the anchor parameter stays None; the cold-start cap
        // still applies to the raw transcript.
        let (history_text, _hist_count, _) = build_resume_history(&history_for_replay, None, cold_start_cap);
        let mut messages_payload = vec![json!({"role": "system", "content": system_prompt})];
        // v2.2.11: pin the root request verbatim right after the system prompt
        // (agy CLI INITIAL_USER_REQUEST parity). Skipped on the very first turn,
        // where the current prompt IS the root request.
        if let Some(ref rid) = root_msg_id {
            if let Some(rm) = history_raw.iter().find(|m| &m.id == rid) {
                if rm.content != prompt {
                    messages_payload.push(json!({
                        "role": "user",
                        "content": format!("{INITIAL_REQUEST_MARKER}\n{}\n</initial_user_request>", rm.content)
                    }));
                }
            }
        }
        if !history_text.is_empty() {
            messages_payload.push(json!({"role": "user", "content": history_text}));
            messages_payload.push(json!({"role": "assistant", "content": "Understood. I have reviewed the prior conversation context and will continue from here."}));
        }
        messages_payload.push(json!({"role": "user", "content": prompt}));
        // No SSE compaction event here: the cold-start cap only trims the DB
        // replay (the persisted history is never rewritten), so firing the
        // compaction banner would misrepresent what happened. If the capped
        // payload still exceeds the full limit, the mid-turn threshold
        // compaction inside the step loop below collapses it before the first
        // upstream request — exactly the same safety net as the web build.

        let tools_schema = openai_tool_definitions();
        let mut acc_text = String::new();
        let mut acc_thoughts = String::new();
        let mut acc_tools: Vec<serde_json::Value> = Vec::new();
        let mut acc_segments: Vec<serde_json::Value> = Vec::new();
        let mut acc_changes: Vec<FileChangeEntry> = Vec::new();
        let mut steps: Vec<PlanStep> = Vec::new();
        // v2.2.4: rehydrate the persisted task card. A plan with still-open rows
        // survives restarts, cancels, and steers — the user sees the same
        // checklist they had before. A fully-completed plan is NOT rehydrated:
        // a fresh task in the same conversation gets a fresh card.
        {
            let persisted = self.db.plan_steps_get(&cid);
            if !persisted.is_empty() && persisted.iter().any(|s| !is_complete_step_status(s["status"].as_str().unwrap_or(""))) {
                steps = persisted
                    .iter()
                    .map(|v| PlanStep {
                        title: v["title"].as_str().unwrap_or("").to_string(),
                        status: v["status"].as_str().unwrap_or("pending").to_string(),
                    })
                    .collect();
                let json_rows: Vec<Value> = steps.iter().map(crate::tools::step_to_json).collect();
                turn.emit("steps", json!({"steps": json_rows})).await;
                // v2.2.6: persist the rehydrated card into the message segments so
                // a mid-turn reload still renders the checklist (the persisted
                // segment stream previously never carried steps at all).
                acc_segments.push(json!({"type": "steps", "steps": json_rows}));
            }
        }
        let mut last_usage = json!({});
        let mut turn_errored = false;
        let mut auto_compactions = 0u8;
        // ---- v5.0.4/v5.0.6/v5.0.7 ports: stall + completion guards ----
        // v2.1.0 (ported from agy-local-web v5.1.0): proactive context management is
        // driven SOLELY by the UI-set "Compaction Limit" (Settings -> LLM Connection
        // -> llm_connection.compaction_token_threshold). When the limit is reached a
        // single mid-turn compaction rewrites the prefix into a dense snapshot — the
        // only permitted context rewrite. All older-pruning paths are gone
        // (soft-limit tool-output pruning, leaked-retry pruning), because in-place
        // rewrites of tool outputs / assistant text change the conversation prefix
        // and break upstream KV/prompt-cache reuse.
        let mut length_retries = 0u8;
        let mut bg_wait_retries = 0u8;
        let mut holistic_retries = 0u8;
        let mut leaked_retries = 0u8;
        let mut active_bg_cmds: HashMap<String, String> = HashMap::new();
        let mut completed_naturally = false;
        let mut loop_error: Option<String> = None;
        let mut meta_parser = StreamMetaParser::new(true);

        let url = format!("{}/chat/completions", upstream.base_url.trim_end_matches('/'));
        let reasoning_lvl = conv.reasoning_level.trim().to_lowercase();

        // Ported from agy-local-web v5.0.7: raised step cap (240) with the same
        // cancel check and activity heartbeat.
        for _round in 0..240 {
            if turn.cancelled.load(Ordering::SeqCst) {
                break;
            }
            self.engine.touch_activity();

            // v5.0.6: prune finished background commands and auto-wait on any still
            // running before issuing the next LLM call (ported from agy-local-web).
            active_bg_cmds.retain(|id, _| {
                !self
                    .shell_pool
                    .bg_status_snapshot(id)
                    .map(|(done, _, _)| done)
                    .unwrap_or(true)
            });
            if !active_bg_cmds.is_empty() && bg_wait_retries < 16 {
                bg_wait_retries += 1;
                let summary_list: Vec<String> = active_bg_cmds
                    .values()
                    .map(|c| truncate_chars(c, 48))
                    .collect();
                turn.emit(
                    "status",
                    json!({"stage": "waiting_command", "detail": format!("Waiting for running command: {}\u{2026}", summary_list.join(", "))}),
                )
                .await;
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
                let mut cancelled_wait = false;
                loop {
                    let any_done = active_bg_cmds.keys().any(|id| {
                        self.shell_pool
                            .bg_status_snapshot(id)
                            .map(|(done, _, _)| done)
                            .unwrap_or(true)
                    });
                    if any_done || tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::select! {
                        _ = turn.cancel_notify.notified() => {
                            cancelled_wait = true;
                            break;
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                    }
                }
                if cancelled_wait {
                    for id in active_bg_cmds.keys() {
                        self.shell_pool.terminate_bg(id);
                    }
                    turn_errored = true;
                    completed_naturally = true;
                    break;
                }
                let mut updates = Vec::new();
                let mut finished_ids = Vec::new();
                for (id, cmd) in &active_bg_cmds {
                    if let Some((done, _code, out)) = self.shell_pool.bg_status_snapshot(id) {
                        if !done {
                            let st = "still running".to_string();
                            updates.push(format!(
                                "Command `{}` ({}) \u{2014} {}:\n{}",
                                truncate_chars(cmd, 80),
                                id,
                                st,
                                if out.is_empty() { "(no output yet)".to_string() } else { truncate_chars(&out, 4_000) }
                            ));
                        } else {
                            finished_ids.push(id.clone());
                        }
                    }
                }
                for id in finished_ids {
                    active_bg_cmds.remove(&id);
                }
                if !updates.is_empty() {
                    messages_payload.push(json!({
                        "role": "user",
                        "content": format!(
                            "System notice: Do NOT end this conversation while commands/tasks are still pending. Here is the updated status of your background command(s):\n\n{}\n\nInspect the results, wait with `command_status` if anything is still running, fix any failures, and complete the entire task wholistically.",
                            updates.join("\n\n")
                        )
                    }));
                    continue;
                }
            }

            // Threshold compaction only (v2.2.11, ported from agy-local-web v5.3.3):
            // at the UI-set Compaction Limit a single mid-turn compaction rewrites
            // the prefix into a dense snapshot WITH agy-CLI-style preservation:
            // the system prompt, the pinned initial user request, and the tool
            // definitions (request payload) are never compacted; USER messages
            // survive verbatim inside the checkpoint digest. No tool-output /
            // assistant-text pruning happens anywhere below — the user keeps the
            // full transcript verbatim so the LLM engine's KV/prompt-cache prefix
            // stays stable until this compaction.
            {
                let est = estimate_messages_tokens(&messages_payload);
                if est >= compaction_limit && auto_compactions < 2 {
                    auto_compactions += 1;
                    turn.emit(
                        "compaction",
                        json!({"active": true, "mode": "auto", "detail": format!("Compacting mid-turn context at {} token limit (~{} tokens)", compaction_limit, est)}),
                    )
                    .await;
                    // v2.2.11: try an LLM checkpoint summarization of the compacted
                    // middle (best-effort; the deterministic fallback snapshot text is
                    // used when the engine is unreachable). The helper is marked
                    // in-flight so the main turn path never probes engine load while
                    // it runs (KV-slot protection, same as the web build).
                    let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);
                    let compacted = compact_messages_payload(&mut messages_payload, &system_prompt);
                    if let Some((digest, _split_at)) = compacted {
                        let summary_prompt = format!(
                            "You are compressing an active coding session. Below is the middle of the conversation. The INITIAL USER REQUEST is preserved separately and does NOT need summarizing.\n\
                             Produce a dense factual checkpoint of ONLY this middle section: files read/edited, exact task progress, decisions made, errors hit, and verified outputs.\n\
                             Keep every concrete identifier (paths, versions, commands, numbers). Omit pleasantries. Plain text, no preamble:\n\n{}",
                            truncate_chars(&digest, 24_000)
                        );
                        if let Some(summary) = self
                            .one_shot_chat_completion(&upstream, &summary_prompt, 1_500)
                            .await
                        {
                            // Upgrade the deterministic fallback snapshot with the LLM
                            // checkpoint, reusing the SAME preserved prefix and tail
                            // (split_at) the first pass computed — never re-derive them.
                            let sys = messages_payload.first().cloned().unwrap_or_else(|| json!({"role": "system", "content": system_prompt}));
                            let root = if messages_payload.len() > 1
                                && messages_payload[1]["role"].as_str() == Some("user")
                                && messages_payload[1]["content"].as_str().unwrap_or("").starts_with(INITIAL_REQUEST_MARKER)
                            {
                                Some(messages_payload[1].clone())
                            } else {
                                None
                            };
                            // After the first pass the tail sits at the end of the
                            // rebuilt payload: [sys, (root), snapshot, ack, tail...].
                            let prefix_len = 4 + if root.is_some() { 1 } else { 0 };
                            let tail: Vec<serde_json::Value> = messages_payload
                                .iter()
                                .skip(prefix_len)
                                .cloned()
                                .collect();
                            rebuild_compacted_messages(&mut messages_payload, &sys, root.as_ref(), &summary, &tail);
                        }
                    }
                    turn.emit(
                        "compaction",
                        json!({"active": false, "mode": "auto"}),
                    )
                    .await;
                }
            }

            // v2.2.5 hidden restart: when an earlier round's thinking stream was
            // detected looping, inject the recovery notice ONCE as a trailing
            // user message (the whole prefix stays byte-identical, so the KV
            // cache survives) and clear the detector window so a fresh loop in
            // a later round can still be caught.
            let mut loop_reported = false;
            if turn.loop_notice_pending.swap(false, Ordering::SeqCst) {
                turn.loop_detector.lock().await.reset();
                tracing::info!(cid = %cid, "injecting LOOP-RECOVERY notice after detected thinking loop");
                messages_payload.push(json!({"role": "user", "content": LOOP_RESTART_NOTICE}));
            }

            let mut body = json!({
                "model": upstream.model,
                "messages": messages_payload,
                "tools": tools_schema,
                "tool_choice": "auto",
                "stream": true,
                "stream_options": {"include_usage": true},
            });
            if !reasoning_lvl.is_empty() && reasoning_lvl != "default" && reasoning_lvl != "auto" {
                body["reasoning_effort"] = json!(reasoning_lvl);
            }

            let mut req = self.http_client.post(&url).json(&body);
            if !upstream.api_key.is_empty() {
                req = req.bearer_auth(&upstream.api_key);
            }

            let resp = tokio::select! {
                _ = turn.cancel_notify.notified() => break,
                res = req.send() => res,
            };

            let resp = match resp {
                Ok(r) if r.status().is_success() => r,
                Ok(r) => {
                    let st = r.status();
                    let err_txt = r.text().await.unwrap_or_default();
                    turn_errored = true;
                    let msg = format!("Upstream LLM error ({}): {}", st, err_txt);
                    loop_error = Some(msg.clone());
                    turn.emit("error", json!({"error": msg})).await;
                    completed_naturally = true;
                    break;
                }
                Err(e) => {
                    turn_errored = true;
                    let msg = format!("Failed to reach LLM upstream ({}): {}", url, e);
                    loop_error = Some(msg.clone());
                    turn.emit("error", json!({"error": msg})).await;
                    completed_naturally = true;
                    break;
                }
            };

            let mut stream = resp.bytes_stream();
            // v5.0.4: per-chunk idle timeout — 600s before the first byte (large prefill),
            // 180s between subsequent chunks — instead of a fixed whole-request timeout.
            let mut received_any = false;
            let mut round_finish_reason: Option<String> = None;
            let mut round_text = String::new();
            let mut round_tool_calls: HashMap<usize, (String, String, String)> = HashMap::new();
            let mut buf = String::new();
            let mut dropped_cancel_chunk = false;

            loop {
                if turn.cancelled.load(Ordering::SeqCst) {
                    break;
                }
                let idle_dur = if received_any {
                    std::time::Duration::from_secs(180)
                } else {
                    std::time::Duration::from_secs(600)
                };
                let next_chunk = tokio::select! {
                    _ = turn.cancel_notify.notified() => None,
                    res = tokio::time::timeout(idle_dur, stream.next()) => match res {
                        Ok(c) => c,
                        Err(_) => {
                            turn_errored = true;
                            let msg = format!("Stream idle timeout after {}s — upstream stopped responding mid-response.", idle_dur.as_secs());
                            turn.emit("error", json!({"error": msg})).await;
                            break;
                        }
                    },
                };
                let Some(chunk_res) = next_chunk else {
                    break;
                };
                let bytes = match chunk_res {
                    Ok(b) => b,
                    Err(e) => {
                        turn_errored = true;
                        turn.emit("error", json!({"error": e.to_string()})).await;
                        break;
                    }
                };
                received_any = true;
                buf.push_str(&String::from_utf8_lossy(&bytes));
                // v2.2.13 (port of agy-local-web v5.3.5): consume lines via an
                // offset and re-slice ONCE per chunk — the old per-newline
                // buf = buf[idx+1..].to_string() copied the whole remainder per
                // line (O(n^2) on long streamed steps).
                let mut consumed = 0usize;
                while let Some(idx) = buf[consumed..].find('\n').map(|i| i + consumed) {
                    let line = buf[consumed..idx].trim().to_string();
                    consumed = idx + 1;
                    if !line.starts_with("data:") {
                        continue;
                    }
                    let payload_str = line[5..].trim();
                    if payload_str == "[DONE]" {
                        continue;
                    }
                    let Ok(ev) = serde_json::from_str::<serde_json::Value>(payload_str) else {
                        continue;
                    };
                    if let Some(u) = ev.get("usage").filter(|v| !v.is_null()) {
                        last_usage = u.clone();
                        turn.emit("usage", json!({"usage": u})).await;
                    }
                    // v5.0.4: capture finish_reason for truncated-output (length) recovery
                    if let Some(fr) = ev
                        .get("choices")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|c| c.get("finish_reason"))
                        .and_then(|v| v.as_str())
                    {
                        round_finish_reason = Some(fr.to_string());
                    }
                    if let Some(choices) = ev.get("choices").and_then(|v| v.as_array()) {
                        if let Some(delta) = choices.first().and_then(|c| c.get("delta")) {
                            if let Some(rc) = delta
                                .get("reasoning_content")
                                .or_else(|| delta.get("reasoning"))
                                .and_then(|v| v.as_str())
                            {
                                if !rc.is_empty() && !is_spurious_cancel_chunk(rc) {
                                    acc_thoughts.push_str(rc);
                                    turn.emit("thought", json!({"delta": rc})).await;
                                    // v2.2.5: anti-loop detection on the streaming
                                    // thinking output. Feed the rolling 500-char
                                    // window and scan; on a confident hit, emit the
                                    // banner event ONCE per round and arm the hidden
                                    // restart notice for the next LLM request.
                                    let mut det = turn.loop_detector.lock().await;
                                    det.feed(rc);
                                    if !loop_reported && det.scan().is_some() {
                                        loop_reported = true;
                                        turn.loop_notice_pending.store(true, Ordering::SeqCst);
                                        drop(det);
                                        tracing::warn!(cid = %cid, "thinking loop detected — emitting loop_detected + arming restart notice");
                                        turn.emit(
                                            "loop_detected",
                                            json!({
                                                "active": true,
                                                "detail": "Thinking output is repeating itself — recovery notice queued for the next step.",
                                            }),
                                        ).await;
                                    }
                                }
                            }
                            if let Some(txt) = delta.get("content").and_then(|v| v.as_str()) {
                                if is_spurious_cancel_chunk(txt) {
                                    dropped_cancel_chunk = true;
                                } else if !txt.is_empty() {
                                    let (parsed_meta, visible) = meta_parser.push(txt);
                                    if let Some((m_title, _m_summary)) = parsed_meta {
                                        if !m_title.is_empty() && allow_ai_title {
                                            let _ = self.db.update_conversation(&cid, Some(&m_title), None, None, None, None, None, None, None, None, None);
                                            turn.emit("title", json!({"title": m_title})).await;
                                            meta_from_llm = true;
                                        }
                                    }
                                    if !visible.is_empty() {
                                        if dropped_cancel_chunk {
                                            dropped_cancel_chunk = false;
                                            if !acc_text.is_empty() && !acc_text.ends_with('\n') && !visible.starts_with('\n') {
                                                round_text.push_str("\n\n");
                                                acc_text.push_str("\n\n");
                                                turn.emit("text", json!({"delta": "\n\n"})).await;
                                            }
                                        }
                                        round_text.push_str(&visible);
                                        acc_text.push_str(&visible);
                                        turn.emit("text", json!({"delta": visible})).await;
                                    }
                                }
                            }
                            if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                                for tc in tcs {
                                    let idx_tc = tc["index"].as_u64().unwrap_or(0) as usize;
                                    let entry = round_tool_calls.entry(idx_tc).or_insert_with(|| {
                                        (
                                            tc["id"].as_str().unwrap_or("").to_string(),
                                            tc["function"]["name"].as_str().unwrap_or("").to_string(),
                                            String::new(),
                                        )
                                    });
                                    if let Some(id_s) = tc["id"].as_str().filter(|s| !s.is_empty()) {
                                        entry.0 = id_s.to_string();
                                    }
                                    if let Some(nm) = tc["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                                        entry.1 = nm.to_string();
                                    }
                                    if let Some(arg) = tc["function"]["arguments"].as_str() {
                                        entry.2.push_str(arg);
                                    }
                                }
                            }
                        }
                    }
                }
                if consumed > 0 {
                    buf.drain(..=consumed - 1);
                }
            }

            if turn.cancelled.load(Ordering::SeqCst) {
                break;
            }

            // v5.0.4: truncated-output recovery — when the model hit max_tokens mid
            // response, nudge it to continue instead of finalizing a half answer.
            let is_length_stop = round_finish_reason
                .as_deref()
                .map(|f| f == "length")
                .unwrap_or(false);
            if round_tool_calls.is_empty() && is_length_stop && length_retries < 3 {
                length_retries += 1;
                messages_payload.push(json!({
                    "role": "assistant",
                    "content": round_text,
                }));
                messages_payload.push(json!({
                    "role": "user",
                    "content": "System notice: Your previous generation was cut short mid-response (`finish_reason=length`). Continue directly from where you stopped and finish the answer cleanly. Do not repeat what you already said.",
                }));
                continue;
            }

            // v5.0.5: recover complete leaked <tool_call> blocks that arrived as plain text
            // (llama.cpp XML parser choking on large/nested arguments), emitting proper
            // tool_call events so the UI stays in sync with what actually executes.
            if round_tool_calls.is_empty() {
                let (clean_text, leaked_calls) = extract_leaked_tool_calls(&round_text);
                if !leaked_calls.is_empty() {
                    // v5.0.8: capture the FULL pre-recovery round length, not just the
                    // current round's — earlier rounds' text also lives in acc_text, so
                    // dropping only `synced_len` chars left the raw leaked XML tail in
                    // acc_text (persisted + replayed), rendering the false "Truncated /
                    // unparsed tool call" warning card in the UI.
                    let synced_len = acc_text.chars().count();
                    let mut idx = 0usize;
                    for lc in leaked_calls {
                        let fname = lc["function"]["name"].as_str().unwrap_or("tool").to_string();
                        let fargs = lc["function"]["arguments"].clone();
                        let tid = format!("leak_{}", uuid::Uuid::new_v4().to_string()[..8].to_string());
                        turn.emit("tool_call", json!({
                            "id": tid,
                            "name": fname,
                            "arguments": fargs,
                        })).await;
                        round_tool_calls.insert(idx, (tid, fname, fargs.to_string()));
                        idx += 1;
                    }
                    // v5.0.5: the raw (leaky) round_text was already streamed into
                    // acc_text; swap its tail for the cleaned version and content_sync.
                    let n = acc_text.chars().count();
                    let drop = synced_len.min(n);
                    if drop >= n {
                        acc_text.clear();
                    } else if drop > 0 {
                        let byte_start = acc_text.char_indices().rev().nth(drop - 1).map(|(i, _)| i).unwrap_or(0);
                        acc_text.drain(byte_start..);
                    }
                    acc_text.push_str(&clean_text);
                    round_text = clean_text;
                    turn.emit("content_sync", json!({"content": acc_text})).await;
                    if !round_text.is_empty() {
                        acc_segments.push(json!({"type": "text", "text": round_text}));
                        turn.emit("text", json!({"delta": round_text})).await;
                    }
                }
            } else {
                // v5.0.8: even when nothing was recovered, scrub COMPLETE leaked
                // tool-call blocks that remain in accumulated/streamed content so the
                // UI never renders a false "Truncated / unparsed tool call" warning
                // for well-formed XML the parser could not (or need not) re-execute.
                let open_tag = "<tool".to_string() + "_call>";
                let close_tag = "</".to_string() + "tool_call>";
                if round_text.contains(&open_tag) && round_text.contains(&close_tag) {
                    let mut scrubbed = round_text.clone();
                    strip_complete_leaked_calls_text(&mut scrubbed);
                    if scrubbed != round_text {
                        round_text = scrubbed;
                        let mut acc = acc_text.clone();
                        strip_complete_leaked_calls_text(&mut acc);
                        acc_text = acc;
                        turn.emit("content_sync", json!({"content": acc_text})).await;
                    }
                }
            }

            // v5.0.5: truncated/unclosed leaked call — nudge the model to re-issue
            // the tool call natively (up to 3 times) instead of executing it as text.
            if round_tool_calls.is_empty() {
                if let Some(leaked) = detect_leaked_tool_call(&round_text) {
                    if leaked_retries < 3 {
                        leaked_retries += 1;
                        // v2.1.0 (agy-local-web v5.1.0 parity): no pruning here — the
                        // prefix must stay stable for KV/prompt-cache reuse; the
                        // threshold compaction above is the only permitted rewrite.
                        strip_leaked_tool_call_text(&mut acc_text);
                        let synced = acc_text.clone();
                        turn.emit("content_sync", json!({"content": synced})).await;
                        messages_payload.push(json!({
                            "role": "assistant",
                            "content": round_text,
                        }));
                        messages_payload.push(json!({
                            "role": "user",
                            "content": format!("System notice: Your tool call for `{leaked}` was truncated mid-stream or unclosed. Split large changes into smaller separate `{leaked}` calls (1-2 small Target/Replacement chunks per call) and re-issue natively.")
                        }));
                        continue;
                    }
                }
            }

            // Legacy single-call fallback (kept for older leaked formats extract misses)
            if round_tool_calls.is_empty() {
                if let Some(fn_name) = detect_leaked_tool_call(&round_text) {
                    let call_id = uuid::Uuid::new_v4().to_string()[..8].to_string();
                    round_tool_calls.insert(0, (call_id, fn_name, json!({}).to_string()));
                }
            }

            if !round_text.is_empty() {
                acc_segments.push(json!({"type": "text", "text": round_text}));
            }

            if round_tool_calls.is_empty() {
                // v5.0.7: prevent premature exit when the plan still has active/pending
                // steps or the answer ends with a dangling colon.
                if holistic_retries < 4 && !turn.cancelled.load(Ordering::SeqCst) {
                    let has_open_steps =
                        steps.iter().any(|s| s.status == "in_progress" || s.status == "pending");
                    let dangling_colon = round_text.trim_end().ends_with(':');
                    if has_open_steps || dangling_colon {
                        holistic_retries += 1;
                        let nudge = if dangling_colon && !has_open_steps {
                            "Your previous response ended with a dangling colon or was cut off. Finish the thought completely in one clean response."
                        } else {
                            "System notice: your task plan still has active or pending steps. Do not stop yet — continue working through the remaining steps now, or explicitly mark them done/skipped with update_steps if they are no longer needed."
                        };
                        messages_payload.push(json!({
                            "role": "assistant",
                            "content": round_text,
                        }));
                        messages_payload.push(json!({
                            "role": "user",
                            "content": nudge,
                        }));
                        continue;
                    }
                }
                completed_naturally = true;
                messages_payload.push(json!({
                    "role": "assistant",
                    "content": round_text,
                }));
                break;
            }

            let mut sorted_keys: Vec<usize> = round_tool_calls.keys().copied().collect();
            sorted_keys.sort();
            let mut assistant_tc_msg = Vec::new();
            let mut tool_results_msgs = Vec::new();

            for k in sorted_keys {
                if turn.cancelled.load(Ordering::SeqCst) {
                    break;
                }
                let (tc_id_raw, tc_name, tc_args_raw) = &round_tool_calls[&k];
                let tc_id = if tc_id_raw.is_empty() {
                    uuid::Uuid::new_v4().to_string()[..8].to_string()
                } else {
                    tc_id_raw.clone()
                };
                let args_val: serde_json::Value = serde_json::from_str(tc_args_raw).unwrap_or_else(|_| json!({}));

                turn.emit(
                    "tool_call",
                    json!({"id": tc_id, "name": tc_name, "arguments": args_val}),
                )
                .await;

                // Audit H1 (v2.1.0): approval gate. In standard mode file-modifying
                // tools and run_command/send_command_input park on a human decision;
                // review_file_edits additionally gates file modifications even in yolo.
                let approved = if (review_file_edits && is_file_modify_tool(tc_name))
                    || needs_approval(approval_mode, tc_name)
                {
                    let diff = compute_approval_diff(tc_name, &args_val, &workspace.to_string_lossy());
                    self.request_approval(&cid, &turn, tc_name, &args_val, &diff).await
                } else {
                    true
                };

                let result_str = if tc_name == "update_steps" {
                    let norm = normalize_steps(&args_val["steps"]);
                    // v2.2.4: the card is locked once declared — reconcile the
                    // incoming payload instead of blindly replacing it, so a
                    // re-planned/short/bulk-closed payload can't desync the
                    // table the user is watching.
                    let (merged, note) = reconcile_plan(&steps, &norm);
                    // v2.2.10 (port of agy-local-web v5.3.2): when the model
                    // declares a plan and leaves every row pending, auto-start
                    // the first step so the table opens with real momentum.
                    let (merged, auto_started) = auto_start_first_step(&merged);
                    steps = merged.clone();
                    turn.emit("steps", json!({"steps": merged})).await;
                    // v2.2.4: persist the reconciled card so it survives restarts,
                    // resumes, and context compaction; `get_steps` reads it back.
                    let json_rows: Vec<Value> = steps.iter().map(crate::tools::step_to_json).collect();
                    let _ = self.db.plan_steps_set(&cid, &json_rows);
                    // v2.2.6: keep the persisted segment stream in sync with the
                    // live card (replace the previous steps segment) so a reload
                    // mid-turn renders the up-to-date checklist.
                    if let Some(seg) = acc_segments.iter_mut().find(|s| s["type"].as_str() == Some("steps")) {
                        *seg = json!({"type": "steps", "steps": json_rows});
                    } else {
                        acc_segments.push(json!({"type": "steps", "steps": json_rows}));
                    }
                    let mut out = json!({"ok": true, "steps": json_rows});
                    if let Some(n) = note {
                        out["note"] = json!(n);
                    }
                    if let Some(t) = auto_started {
                        out["auto_started"] = json!(t);
                    }
                    out.to_string()
                } else if tc_name == "get_steps" {
                    // v2.2.4: authoritative plan state straight from the DB.
                    // Prefer the in-memory card when it is ahead of the DB
                    // (same process, just written); otherwise read the DB.
                    let db_rows = self.db.plan_steps_get(&cid);
                    let mem_rows: Vec<PlanStep> = steps.clone();
                    let rows: Vec<PlanStep> = if !mem_rows.is_empty() {
                        mem_rows
                    } else {
                        db_rows
                            .iter()
                            .map(|v| PlanStep {
                                title: v["title"].as_str().unwrap_or("").to_string(),
                                status: v["status"].as_str().unwrap_or("pending").to_string(),
                            })
                            .collect()
                    };
                    format_plan_status(&rows)
                } else if !approved {
                    json!({"error": "Tool execution denied by user."}).to_string()
                } else {
                    // v2.2.2: backup-before-write (ported from agy-local-web
                    // v5.1.4). For destructive ops, mirror the pre-write bytes
                    // into the turn's backup set BEFORE the tool runs. Backup
                    // failure never blocks the edit — it only skips the undo copy.
                    let backup_set_dir = if is_file_modify_tool(tc_name) {
                        extract_file_path_from_args(&args_val, &workspace).and_then(|target_path| {
                            let op = file_modify_op(tc_name, &target_path)?;
                            let pre = read_text_snapshot(&target_path, 32 * 1024 * 1024);
                            // Subagent child conversations never receive user
                            // messages, so link their backup sets to the parent
                            // conversation for post-confirmation pruning.
                            let parent_cid = self.db.subagent_parent_of(&cid);
                            let turn_id = format!("gen{}", turn.gen);
                            let set_dir = backups::record_backup(
                                &self.db,
                                &cid,
                                &turn_id,
                                op,
                                &target_path,
                                pre.as_deref(),
                                parent_cid.as_deref(),
                            )?;
                            let dir_s = set_dir.display().to_string();
                            if let Ok(mut sets) = turn.backup_sets.lock() {
                                if !sets.contains(&dir_s) {
                                    sets.push(dir_s.clone());
                                }
                            }
                            Some(dir_s)
                        })
                    } else {
                        None
                    };
                    if backup_set_dir.is_some() {
                        tracing::info!(cid = %cid, tool = %tc_name, "file backup recorded before write");
                    }

                    let exec_res = execute_tool(tc_name, &args_val, &workspace, conv.allow_outside_reads, &self.shell_pool).await;
                    if let Some(fc) = exec_res.file_change {
                        acc_changes.push(fc.clone());
                        turn.emit("file_changes", json!({"file_changes": acc_changes})).await;
                    }
                    exec_res.output
                };

                // v5.0.6: track background commands so the loop can auto-wait on them
                // and the model can query them via command_status / send_command_input.
                if tc_name.eq_ignore_ascii_case("run_command") {
                    if let Some(id_rest) = result_str.strip_prefix("Command still running in background (CommandId: ") {
                        if let Some(end_paren) = id_rest.find(')') {
                            let bg_id = id_rest[..end_paren].trim().to_string();
                            let cmd_str = args_val["CommandLine"]
                                .as_str()
                                .or_else(|| args_val["command"].as_str())
                                .unwrap_or("")
                                .trim();
                            let is_explicit_daemon = cmd_str.ends_with('&')
                                || cmd_str.contains("nohup ")
                                || cmd_str.contains("setsid ");
                            if !bg_id.is_empty() && !is_explicit_daemon {
                                active_bg_cmds.insert(bg_id, cmd_str.to_string());
                            }
                        }
                    }
                } else if matches!(
                    tc_name.to_ascii_lowercase().as_str(),
                    "command_status" | "send_command_input"
                ) {
                    if let Some(cmd_id) = args_val["CommandId"]
                        .as_str()
                        .or_else(|| args_val["command_id"].as_str())
                        .map(str::trim)
                    {
                        let terminated = tc_name.eq_ignore_ascii_case("send_command_input")
                            && args_val["Terminate"].as_bool().unwrap_or(false);
                        if terminated
                            || self
                                .shell_pool
                                .bg_status_snapshot(cmd_id)
                                .map(|(done, _, _)| done)
                                .unwrap_or(true)
                        {
                            active_bg_cmds.remove(cmd_id);
                        }
                    }
                }

                turn.emit(
                    "tool_result",
                    json!({"id": tc_id, "name": tc_name, "result": result_str}),
                )
                .await;

                acc_tools.push(json!({
                    "id": tc_id,
                    "name": tc_name,
                    "arguments": args_val,
                    "result": result_str,
                }));
                acc_segments.push(json!({
                    "type": "tool",
                    "tool_id": tc_id,
                    "name": tc_name,
                    "arguments": args_val,
                    "result": result_str,
                }));

                assistant_tc_msg.push(json!({
                    "id": tc_id,
                    "type": "function",
                    "function": {"name": tc_name, "arguments": tc_args_raw}
                }));
                tool_results_msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": tc_id,
                    "content": result_str
                }));
            }

            messages_payload.push(json!({
                "role": "assistant",
                "content": round_text,
                "tool_calls": assistant_tc_msg
            }));
            messages_payload.extend(tool_results_msgs);
            self.engine.touch_activity();
        }

        let was_cancelled = turn.cancelled.load(Ordering::SeqCst);
        // v5.0.7: if we exhausted the 240-round cap without a natural completion,
        // surface it as an error instead of a silently truncated "done".
        if !completed_naturally && !was_cancelled && !turn_errored {
            turn_errored = true;
            let cap_msg = "Turn reached maximum 240 step iterations before completing all tasks.".to_string();
            loop_error = Some(cap_msg.clone());
            turn.emit("error", json!({"error": cap_msg})).await;
        }
        if let Some(err) = &loop_error {
            if acc_text.trim().is_empty() {
                acc_text = format!("Error: {err}");
                turn.emit("text", json!({"delta": format!("Error: {err}")})).await;
            }
        }
        // Flush any buffered partial meta-tag text so nothing is swallowed on short streams.
        let trailing_meta = meta_parser.finish();
        if !trailing_meta.is_empty() {
            acc_text.push_str(&trailing_meta);
            acc_segments.push(json!({"type": "text", "text": trailing_meta}));
            turn.emit("text", json!({"delta": trailing_meta})).await;
        }
        if !steps.is_empty() {
            finalize_steps(&mut steps, turn_errored || was_cancelled);
            turn.emit("steps", json!({"steps": steps})).await;
            // v2.2.4: persist the settled card (turn ended; the stored snapshot is
            // the conversation's final plan state).
            let json_rows: Vec<Value> = steps.iter().map(crate::tools::step_to_json).collect();
            let _ = self.db.plan_steps_set(&cid, &json_rows);
            // v2.2.6: persist the settled card into the message segments so the
            // stored message renders the final checklist after a reload.
            if let Some(seg) = acc_segments.iter_mut().find(|s| s["type"].as_str() == Some("steps")) {
                *seg = json!({"type": "steps", "steps": json_rows});
            } else {
                acc_segments.push(json!({"type": "steps", "steps": json_rows}));
            }
        }

        let final_status = if was_cancelled {
            "cancelled"
        } else if turn_errored {
            "error"
        } else {
            "done"
        };
        let changes_json = serde_json::to_value(&acc_changes).unwrap_or_else(|_| json!([]));
        let _ = self.db.update_message(
            &msg_id,
            &acc_text,
            &acc_thoughts,
            &json!(acc_tools),
            &json!(acc_segments),
            &last_usage,
            &changes_json,
            final_status,
        );

        if was_cancelled {
            turn.emit("cancelled", json!({"message_id": msg_id})).await;
        } else {
            turn.emit(
                "done",
                json!({
                    "message_id": msg_id,
                    "usage": last_usage,
                    "steps": steps,
                    "file_changes": changes_json,
                }),
            )
            .await;
            if final_status == "done" && !acc_text.trim().is_empty() && !meta_from_llm {
                // Ported from agy-local-web v5: skip the background sidebar refresh when the
                // model already streamed an authoritative [[CHAT_TITLE: ...]] header this turn.
                // v2.2.3 (port of agy-local-web v5.1.5 HARD-ONCE): the sidebar summary is
                // generated exactly ONCE — on the first message of a new conversation. That
                // one update is delivered by generate_initial_sidebar_meta plus the streamed
                // [[CHAT_TITLE: ...]] header (zero extra requests). This background pass is
                // only a safety net for the rare first turn where the title is STILL generic
                // at turn end. A conversation whose summary is already set is NEVER
                // re-summarized in the background: no recurring per-turn transcript scans
                // and no stray post-turn LLM call that could hit the engine as a "brand
                // new chat" and evict the conversation's KV prefix (the reported
                // memory-dump symptom). Supersedes the v2.2.1 >= 2-new-messages throttle.
                let needs_summary = match self.db.get_conversation(&cid) {
                    Some(c) => c.summary.trim().is_empty(),
                    None => false,
                };
                if needs_summary {
                    let this = self.clone();
                    let cid_bg = cid.clone();
                    tokio::spawn(async move {
                        let _ = this.refresh_conversation_summary(&cid_bg, true).await;
                    });
                }
            }
        }
    }

    pub async fn launch_subagent(
        self: &Arc<Self>,
        parent_cid: &str,
        title: &str,
        role: &str,
        prompt: &str,
        batch_id: &str,
    ) -> Result<serde_json::Value> {
        let parent = self
            .db
            .get_conversation(parent_cid)
            .ok_or_else(|| anyhow::anyhow!("Parent conversation not found"))?;
        let child = self.db.create_conversation(
            &format!("[Subagent] {}", title),
            &parent.workspace,
            &parent.backend,
            &parent.model,
            &parent.persona_id,
            &parent.reasoning_level,
            parent.allow_all_tools,
            parent.allow_outside_reads,
            parent.review_file_edits,
        )?;
        let run = self
            .db
            .subagent_run_create(parent_cid, &child.id, batch_id, title, role, prompt)?;
        let run_id = run["id"].as_str().unwrap_or("").to_string();
        let child_cid = child.id.clone();
        let this = self.clone();
        let full_prompt = format!("[Role: {}]\n{}", role, prompt);

        tokio::spawn(async move {
            if let Err(e) = this.start_turn(&child_cid, &full_prompt, false).await {
                let _ = this.db.subagent_run_finish(&run_id, "error", "", &e.to_string());
                return;
            }
            // Wait until child turn completes
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if !this.is_running(&child_cid).await {
                    break;
                }
            }
            let msgs = this.db.get_messages(&child_cid);
            // v2.2.3: hidden bookkeeping rows never represent a visible turn —
            // the subagent result must come from the last VISIBLE assistant row.
            if let Some(last) = msgs.iter().rev().filter(|m| !m.hidden).find(|m| m.role == "assistant") {
                if last.status == "done" {
                    let _ = this.db.subagent_run_finish(&run_id, "done", &last.content, "");
                } else {
                    let _ = this.db.subagent_run_finish(&run_id, &last.status, &last.content, "Subagent stopped");
                }
            }
        });
        Ok(run)
    }

    pub async fn auto_resume_interrupted(self: &Arc<Self>) {
        let interrupted = self.db.recover_orphaned_state();
        let enabled = self
            .db
            .get_setting("auto_resume")
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| self.cfg.try_lock().map(|c| c.auto_resume).unwrap_or(true));
        if !enabled {
            return;
        }
        for cid in interrupted {
            let _ = self
                .start_or_queue(&cid, "Continue from the previous interrupted response where you left off.", false)
                .await;
        }
    }
}
