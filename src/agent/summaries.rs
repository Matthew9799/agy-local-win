//! Conversation titles, in-context KV-reusing sidebar summaries, context usage probing, and fallback helpers.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::sanitize::{
    clean_push_text, clean_sidebar_text, format_clean_chat_title, strip_chat_meta_tags,
    strip_thinking_blocks,
};
use super::transcript::{build_bookkeeping_messages, build_resume_history_from_db};
use super::AgentRuntime;

impl AgentRuntime {
    pub fn schedule_conversation_title(self: &Arc<Self>, cid: &str) {
        {
            let mut inflight = lock_unpoison(&self.summary_inflight);
            if !inflight.insert(cid.to_string()) {
                return;
            }
        }
        struct InflightGuard {
            mgr: Arc<AgentRuntime>,
            cid: String,
        }
        impl Drop for InflightGuard {
            fn drop(&mut self) {
                lock_unpoison(&self.mgr.summary_inflight).remove(&self.cid);
            }
        }
        let this = self.clone();
        let cid_s = cid.to_string();
        tokio::spawn(async move {
            let _guard = InflightGuard {
                mgr: this.clone(),
                cid: cid_s.clone(),
            };
            let _ = this.generate_title_out_of_band(&cid_s, true).await;
        });
    }

    pub async fn generate_title_out_of_band(&self, cid: &str, force: bool) -> Value {
        let Some(conv) = self.db.get_conversation(cid) else {
            return json!({"ok": false, "error": "Conversation not found"});
        };
        if !force {
            let t = conv.title.trim();
            let is_generic =
                t.is_empty() || t == "New Chat" || t == "New Conversation" || t.starts_with("Chat ");
            if !is_generic {
                return json!({"ok": true, "title": t});
            }
        }
        let msgs: Vec<Value> = self
            .db
            .get_messages(cid)
            .into_iter()
            .filter(|m| !m.hidden && !m.content.trim().is_empty())
            .map(|m| json!({"role": m.role, "content": m.content}))
            .collect();
        if msgs.is_empty() {
            return json!({"ok": true, "title": conv.title});
        }
        let upstream = self.resolve_upstream(&conv.model).await;
        let can_call = !upstream.base_url.trim().is_empty()
            && (!upstream.is_local_managed || self.engine.ensure_loaded().await.is_ok());
        if !can_call {
            return json!({"ok": false, "error": "Upstream not ready"});
        }
        let transcript = conversation_summary_transcript(&msgs, 8, 700);
        let prompt = format!(
            "Generate ONE confident, succinct, grammatically clean chat title (3-5 words) in proper Title Case that directly names the user's core ask.\n\
             Rules:\n\
             - Preserve acronyms/names (Docker, FFmpeg, GPU, SSH, API, MCP, CI).\n\
             - No quotes inside the title, no trailing punctuation, no filler (\"Help With\", \"Discussion Of\", \"User Wants\").\n\
             - Examples: \"Run Docker FFmpeg Version\", \"Web Server Access Troubleshooting\", \"Install Sportarr Docker Container\".\n\
             Respond with ONLY a valid JSON object matching this exact schema (no markdown fences, no extra text):\n\
             {{\"title\": \"<3-5 word Title-Case title>\"}}\n\n{transcript}"
        );
        let raw = self.one_shot_completion(&upstream, &prompt, 64).await;
        let mut new_title = raw
            .as_deref()
            .map(|r| parse_json_or_text_title(&strip_chat_meta_tags(r)))
            .unwrap_or_default();
        // Small/local models sometimes parrot the prompt's example titles
        // verbatim ("Run Docker FFmpeg Version", …) or return nothing at all.
        // Fall back to a deterministic first-user-line title instead.
        if new_title.is_empty() || is_prompt_example_title(&new_title) {
            if let Some(first_user) = msgs.iter().find(|m| m["role"].as_str() == Some("user")) {
                let content = first_user["content"].as_str().unwrap_or("");
                let first_line = content
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("");
                new_title = format_clean_chat_title(&clean_push_text(first_line, 56));
            }
        }
        if new_title.is_empty() || is_prompt_example_title(&new_title) {
            return json!({"ok": false, "error": "No usable title from LLM"});
        }
        if new_title != conv.title {
            let _ = self.db.update_conversation(
                cid,
                Some(&new_title),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            self.emit_live_event_if_open(cid, "title", json!({"title": new_title}))
                .await;
        }
        json!({"ok": true, "title": new_title})
    }

    /// Generate or refresh the LLM-driven sidebar summary in-context (reusing the
    /// turn's KV cache prefix). Public callers acquire `conv_lock(cid)`.
    pub async fn refresh_conversation_summary(
        &self,
        cid: &str,
        allow_heuristic_fallback: bool,
    ) -> Option<String> {
        let _lock = self.conv_lock(cid).lock_owned().await;
        self.refresh_conversation_summary_locked(cid, None, &[], "", allow_heuristic_fallback)
            .await
    }

    pub(super) fn conv_lock(&self, cid: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = lock_unpoison(&self.conv_locks);
        if locks.len() >= 512 && !locks.contains_key(cid) {
            locks.retain(|_, v| Arc::strong_count(v) > 1 || v.try_lock().is_err());
        }
        locks
            .entry(cid.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Apply the title produced by the in-context bookkeeping call.
    /// Title only replaces generic/auto titles; a real user-named title is kept.
    async fn apply_bookkeeping_title(&self, cid: &str, conv: &crate::db::Conversation, title: &str) {
        if title.is_empty() || is_prompt_example_title(title) || title == conv.title {
            return;
        }
        let existing = conv.title.trim();
        let is_generic =
            existing.is_empty() || existing == "New Chat" || existing.starts_with("Chat ");
        let first_user_prompt_title = self
            .db
            .get_messages(cid)
            .iter()
            .filter(|m| m.role == "user")
            .count()
            <= 1;
        if !is_generic && !first_user_prompt_title {
            return;
        }
        let _ = self.db.update_conversation(
            cid,
            Some(title),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        self.emit_live_event_if_open(cid, "title", json!({"title": title}))
            .await;
    }

    pub(super) async fn emit_live_event_if_open(&self, cid: &str, event: &str, data: Value) {
        let turn_opt = { self.active_turns.lock().await.get(cid).cloned() };
        if let Some(t) = turn_opt {
            if !t.finished.load(std::sync::atomic::Ordering::SeqCst) {
                t.emit(event, data).await;
            }
        }
    }

    /// Refresh sidebar summary while caller ALREADY holds `conv_lock(cid)`.
    /// Prefers `turn_messages` (or cached `live_transcript`) so the KV prefix stays exact.
    pub(super) async fn refresh_conversation_summary_locked(
        &self,
        cid: &str,
        turn_messages: Option<&[Value]>,
        tools: &[Value],
        reasoning_level: &str,
        allow_heuristic_fallback: bool,
    ) -> Option<String> {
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
            && (!upstream.is_local_managed || self.engine.ensure_loaded().await.is_ok());

        let mut summary = String::new();
        let mut used_transcript: Option<Vec<Value>> = None;

        if can_call_llm {
            let reply_text = turns
                .iter()
                .rev()
                .find(|m| m.role == "assistant" && !m.hidden)
                .map(|m| m.content.as_str())
                .unwrap_or("");
            let base_transcript: Option<Vec<Value>> = turn_messages
                .map(|m| m.to_vec())
                .or_else(|| self.load_live_transcript(cid));

            let mut ctx_messages = if let Some(ref bt) = base_transcript {
                build_bookkeeping_messages(bt, reply_text)
            } else {
                Vec::new()
            };

            if ctx_messages.is_empty() {
                let (history_text, _, _) =
                    build_resume_history_from_db(&self.db, cid, &HashSet::new(), usize::MAX, false, 0);
                let workspace = if conv.workspace.trim().is_empty() {
                    self.cfg.lock().await.default_workspace.clone()
                } else {
                    PathBuf::from(&conv.workspace)
                };
                let system_prompt = self.build_turn_system_prompt(&conv, &workspace, false).await;
                ctx_messages.push(json!({"role": "system", "content": system_prompt}));
                if !history_text.is_empty() {
                    ctx_messages.push(json!({"role": "user", "content": history_text}));
                    ctx_messages.push(json!({
                        "role": "assistant",
                        "content": "Understood. I have reviewed the prior conversation context and will continue from here."
                    }));
                }
                ctx_messages.push(json!({
                    "role": "user",
                    "content": super::prompt::PUSH_SUMMARY_BOOKKEEPING_ASK
                }));
            }

            let eff_reasoning = if !reasoning_level.is_empty() {
                reasoning_level
            } else {
                &conv.reasoning_level
            };
            if let Some(raw) = self
                .context_bookkeeping_completion(
                    cid,
                    &ctx_messages,
                    tools,
                    eff_reasoning,
                    &upstream,
                    256,
                )
                .await
            {
                // Port of agy-local-web 25d2dc5: one in-context bookkeeping call
                // yields title + sidebar summary + push text as a JSON object.
                // The ask and reply are persisted as a hidden message pair so the
                // next turn continues from the same KV prefix.
                let (title, side, push) = parse_bookkeeping_reply(&raw);
                let cleaned = if !side.is_empty() {
                    clean_sidebar_text(&side, 160)
                } else if !push.is_empty() {
                    clean_sidebar_text(&push, 160)
                } else {
                    clean_sidebar_text(&raw, 160)
                };
                if !cleaned.is_empty() {
                    summary = cleaned.clone();
                    self.apply_bookkeeping_title(cid, &conv, &title).await;
                    if base_transcript.is_some() {
                        ctx_messages.push(json!({"role": "assistant", "content": raw.trim()}));
                        used_transcript = Some(ctx_messages);
                    }
                }
            }

            if !summary.is_empty() {
                let _ = self
                    .db
                    .add_message_with_flags(cid, "assistant", &summary, "done", true);
                if let Some(ut) = used_transcript {
                    self.save_live_transcript(cid, &ut);
                }
            }
        }

        if summary.is_empty() && allow_heuristic_fallback && conv.summary.trim().is_empty() {
            if let Some(last) = turns
                .iter()
                .rev()
                .find(|m| m.role == "assistant")
                .or_else(|| turns.last())
            {
                summary = clean_sidebar_text(&last.content, 160);
            }
        }

        if summary.is_empty() || summary == conv.summary {
            return if conv.summary.is_empty() {
                None
            } else {
                Some(conv.summary)
            };
        }
        let _ = self.db.set_conversation_summary(cid, &summary);
        self.emit_live_event_if_open(cid, "summary", json!({"summary": summary}))
            .await;
        Some(summary)
    }

    pub async fn context_usage(&self, cid: &str) -> Value {
        let cfg = self.cfg.lock().await.clone();
        let msgs = self.db.get_messages(cid);
        let est_chars: usize = msgs.iter().map(|m| m.content.len() + m.thoughts.len()).sum();
        let est_tokens = (est_chars as u64) / 4;

        let mut prompt_tokens = est_tokens;
        let mut ctx_window = cfg.engine.ctx_size as u64;
        for m in msgs.iter().rev() {
            if let Some(pt) = m.usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
                if pt > 0 {
                    prompt_tokens =
                        pt + m.usage.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                    break;
                }
            }
        }

        let mut source = if prompt_tokens > 0 {
            "message"
        } else {
            "estimate"
        };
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
}

/// Parse the in-context bookkeeping reply into (title, sidebar summary, push
/// text). Falls back to treating a non-JSON reply as the summary sentence
/// (older prompt versions and degenerate model output stay compatible).
pub fn parse_bookkeeping_reply(raw: &str) -> (String, String, String) {
    let cleaned = strip_thinking_blocks(&strip_chat_meta_tags(raw));
    let t = cleaned.trim();
    if let (Some(a), Some(b)) = (t.find('{'), t.rfind('}')) {
        if b > a {
            if let Ok(v) = serde_json::from_str::<Value>(&t[a..=b]) {
                let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
                let title = format_clean_chat_title(g("title"));
                let side = clean_push_text(g("summary"), 140);
                let mut push = clean_push_text(g("push"), 140);
                if push.is_empty() {
                    push = side.clone();
                }
                return (title, side, push);
            }
        }
    }
    (String::new(), String::new(), clean_push_text(t, 140))
}

pub fn parse_json_or_text_title(raw: &str) -> String {
    let cleaned = strip_thinking_blocks(raw);
    let trimmed = cleaned.trim();
    if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if end > start {
                if let Ok(v) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                    if let Some(t) = v.get("title").and_then(|x| x.as_str()) {
                        let fmt = format_clean_chat_title(t);
                        if !fmt.is_empty() && !is_prompt_example_title(&fmt) {
                            return fmt;
                        }
                    }
                }
            }
        }
    }
    parse_title_and_summary(trimmed).0
}

/// Small/local models sometimes parrot the examples baked into the title
/// prompt verbatim ("Run Docker FFmpeg Version", "Install Sportarr Docker
/// Container", …). Those are boilerplate, never real conversation titles.
fn is_prompt_example_title(t: &str) -> bool {
    matches!(
        t.trim().to_ascii_lowercase().as_str(),
        "run docker ffmpeg version"
            | "web server access troubleshooting"
            | "install sportarr docker container"
    )
}

pub fn conversation_summary_transcript(messages: &[Value], max_msgs: usize, per_msg: usize) -> String {
    let start = messages.len().saturating_sub(max_msgs);
    messages[start..]
        .iter()
        .filter_map(|m| {
            let role = m["role"].as_str().unwrap_or("user").to_ascii_uppercase();
            let text = m["content"].as_str().unwrap_or("").trim();
            if text.is_empty() {
                None
            } else {
                Some(format!("{role}: {}", truncate_chars(text, per_msg)))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn parse_title_and_summary(raw: &str) -> (String, String) {
    let cleaned = strip_thinking_blocks(&strip_chat_meta_tags(raw));
    let trimmed = cleaned.trim();
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if end > start {
            if let Ok(v) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                let t = v
                    .get("title")
                    .and_then(|x| x.as_str())
                    .map(format_clean_chat_title)
                    .unwrap_or_default();
                let s = v
                    .get("summary")
                    .and_then(|x| x.as_str())
                    .map(|x| clean_push_text(x, 140))
                    .unwrap_or_default();
                let t = if t.is_empty() || is_prompt_example_title(&t) {
                    String::new()
                } else {
                    t
                };
                if !t.is_empty() || !s.is_empty() {
                    return (t, s);
                }
            }
        }
    }
    let mut title = String::new();
    let mut summary = String::new();
    for line in trimmed.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if low.starts_with("title:") {
            title = format_clean_chat_title(&t[6..]);
        } else if low.starts_with("summary:") {
            summary = clean_push_text(&t[8..], 140);
        }
    }
    if title.is_empty() {
        if let Some(first_non_empty) = trimmed.lines().map(str::trim).find(|l| !l.is_empty()) {
            title = format_clean_chat_title(first_non_empty);
        }
    }
    (title, summary)
}

pub fn fallback_push_summary(reply_text: &str) -> String {
    let stripped = strip_thinking_blocks(reply_text);
    let plain_lines: Vec<String> = stripped
        .lines()
        .map(|l| {
            l.trim()
                .trim_start_matches(['#', '*', '-', '>', ' '])
                .replace("**", "")
                .replace('`', "")
        })
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .collect();
    let cleaned = clean_push_text(&plain_lines.join(" "), 130);
    if cleaned.is_empty() {
        "Task completed.".to_string()
    } else {
        cleaned
    }
}

pub fn draft_tool_action_summary(prompt: &str, tool_call: &Value) -> String {
    let fname = tool_call["function"]["name"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let args: Value = serde_json::from_str(
        tool_call["function"]["arguments"].as_str().unwrap_or("{}"),
    )
    .unwrap_or_else(|_| json!({}));
    let target = [
        "Path",
        "path",
        "file_path",
        "DirectoryPath",
        "SearchPath",
        "CommandLine",
        "command",
        "Query",
        "query",
    ]
    .iter()
    .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
    .unwrap_or("")
    .trim();
    let short_target = target.rsplit(['/', '\\']).next().unwrap_or(target).trim();
    let action = match fname.as_str() {
        "read_file" | "view_file" if !short_target.is_empty() => format!("Inspecting {short_target}"),
        "edit_file" | "replace_file_content" if !short_target.is_empty() => {
            format!("Updating {short_target}")
        }
        "create_file" | "write_file" | "write_to_file" if !short_target.is_empty() => {
            format!("Writing {short_target}")
        }
        "run_command" if !target.is_empty() => format!("Running {}", clean_push_text(target, 64)),
        "grep_search" | "search_directory" | "find_file" | "find_by_name" | "list_dir"
        | "list_directory" => {
            if !short_target.is_empty() {
                format!("Searching {short_target}")
            } else {
                "Scanning workspace files".to_string()
            }
        }
        _ => String::new(),
    };
    let p_clean = clean_push_text(prompt, 72);
    if action.is_empty() {
        p_clean
    } else if p_clean.is_empty() {
        action
    } else {
        clean_push_text(&format!("{action} — {p_clean}"), 120)
    }
}
