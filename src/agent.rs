use crate::config::AppConfig;
use crate::db::Database;
use crate::engine::{clean_model_display_name, EngineManager};
use crate::skills;
use crate::tools::{
    detect_leaked_tool_call, execute_tool, finalize_steps, is_spurious_cancel_chunk, normalize_steps,
    openai_tool_definitions, FileChangeEntry, PlanStep,
};
use anyhow::Result;
use futures_util::StreamExt;
use regex::Regex;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex, Notify};

#[derive(Debug, Clone)]
pub struct SseFrame {
    pub event: String,
    pub data: String,
}

pub struct LiveTurn {
    pub gen: u64,
    pub history: Mutex<Vec<SseFrame>>,
    pub tx: broadcast::Sender<SseFrame>,
    pub cancelled: AtomicBool,
    pub cancel_notify: Notify,
    pub finished: AtomicBool,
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

impl AgentRuntime {
    pub fn new(db: Arc<Database>, cfg: Arc<Mutex<AppConfig>>, engine: Arc<EngineManager>) -> Arc<Self> {
        let http_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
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

    /// Generate or refresh the LLM-driven sidebar summary for a conversation.
    pub async fn refresh_conversation_summary(&self, cid: &str, allow_heuristic_fallback: bool) -> Option<String> {
        let conv = self.db.get_conversation(cid)?;
        let msgs = self.db.get_messages(cid);
        let turns: Vec<_> = msgs
            .iter()
            .filter(|m| (m.role == "user" || m.role == "assistant") && !m.content.trim().is_empty())
            .collect();
        if turns.is_empty() {
            return None;
        }
        let start_idx = turns.len().saturating_sub(8);
        let mut transcript_parts = Vec::new();
        for m in &turns[start_idx..] {
            let cleaned = clean_sidebar_text(&m.content, 650);
            if cleaned.is_empty() {
                continue;
            }
            let who = if m.role == "user" { "User" } else { "Assistant" };
            transcript_parts.push(format!("{}: {}", who, cleaned));
        }
        let transcript = transcript_parts.join("\n");
        if transcript.trim().is_empty() {
            return None;
        }

        let upstream = self.resolve_upstream(&conv.model).await;
        let can_call_llm = !upstream.base_url.trim().is_empty()
            && (!upstream.is_local_managed || self.engine.status().await.healthy);

        let mut summary = String::new();
        if can_call_llm {
            let sys_msg = "Summarize the conversation so far as ONE plain-text sentence for a sidebar preview (max 160 characters). No markdown, no quotes, no emojis, no leading 'Summary:'. State what the discussion is about or the current outcome. If an earlier summary is provided, fold in any new developments.";
            let prev_note = if !conv.summary.trim().is_empty() {
                format!("\n\nEarlier summary: {}", conv.summary.trim())
            } else {
                String::new()
            };
            let user_msg = format!("Conversation transcript:{}\n\n{}", prev_note, transcript);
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
            let mut req = self.http_client.post(&url).timeout(std::time::Duration::from_secs(20)).json(&body);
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
        let map = self.active_turns.lock().await;
        if let Some(turn) = map.get(cid) {
            if !turn.finished.load(Ordering::SeqCst) {
                turn.cancel();
                return true;
            }
        }
        false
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

    async fn run_turn_loop(
        self: Arc<Self>,
        cid: String,
        prompt: String,
        force_compact: bool,
        turn: Arc<LiveTurn>,
    ) {
        let _ = self.db.add_message(&cid, "user", &prompt, "done");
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

        let upstream = self.resolve_upstream(&conv.model).await;

        // Lazy-load managed llama.cpp on first inference message!
        if upstream.is_local_managed {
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

        let history = self.db.get_messages(&cid);
        let mut messages_payload = vec![json!({"role": "system", "content": system_prompt})];
        let max_hist = if force_compact { 8 } else { 40 };
        let hist_slice: Vec<_> = history
            .iter()
            .filter(|m| m.id != msg_id && !m.content.trim().is_empty())
            .collect();
        let skip = hist_slice.len().saturating_sub(max_hist);
        for m in hist_slice.into_iter().skip(skip) {
            messages_payload.push(json!({
                "role": if m.role == "user" { "user" } else { "assistant" },
                "content": m.content
            }));
        }

        let tools_schema = openai_tool_definitions();
        let mut acc_text = String::new();
        let mut acc_thoughts = String::new();
        let mut acc_tools: Vec<serde_json::Value> = Vec::new();
        let mut acc_segments: Vec<serde_json::Value> = Vec::new();
        let mut acc_changes: Vec<FileChangeEntry> = Vec::new();
        let mut steps: Vec<PlanStep> = Vec::new();
        let mut last_usage = json!({});
        let mut turn_errored = false;

        let url = format!("{}/chat/completions", upstream.base_url.trim_end_matches('/'));
        let reasoning_lvl = conv.reasoning_level.trim().to_lowercase();

        for _round in 0..16 {
            if turn.cancelled.load(Ordering::SeqCst) {
                break;
            }
            self.engine.touch_activity();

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
                    turn.emit("error", json!({"error": msg})).await;
                    break;
                }
                Err(e) => {
                    turn_errored = true;
                    let msg = format!("Failed to reach LLM upstream ({}): {}", url, e);
                    turn.emit("error", json!({"error": msg})).await;
                    break;
                }
            };

            let mut stream = resp.bytes_stream();
            let mut round_text = String::new();
            let mut round_tool_calls: HashMap<usize, (String, String, String)> = HashMap::new();
            let mut buf = String::new();
            let mut dropped_cancel_chunk = false;

            loop {
                if turn.cancelled.load(Ordering::SeqCst) {
                    break;
                }
                let next_chunk = tokio::select! {
                    _ = turn.cancel_notify.notified() => None,
                    c = stream.next() => c,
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
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(idx) = buf.find('\n') {
                    let line = buf[..idx].trim().to_string();
                    buf = buf[idx + 1..].to_string();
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
                                }
                            }
                            if let Some(txt) = delta.get("content").and_then(|v| v.as_str()) {
                                if is_spurious_cancel_chunk(txt) {
                                    dropped_cancel_chunk = true;
                                } else if !txt.is_empty() {
                                    if dropped_cancel_chunk {
                                        dropped_cancel_chunk = false;
                                        if !acc_text.is_empty() && !acc_text.ends_with('\n') && !txt.starts_with('\n') {
                                            round_text.push_str("\n\n");
                                            acc_text.push_str("\n\n");
                                            turn.emit("text", json!({"delta": "\n\n"})).await;
                                        }
                                    }
                                    round_text.push_str(txt);
                                    acc_text.push_str(txt);
                                    turn.emit("text", json!({"delta": txt})).await;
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
            }

            if turn.cancelled.load(Ordering::SeqCst) {
                break;
            }

            if !round_text.is_empty() {
                acc_segments.push(json!({"type": "text", "text": round_text}));
            }

            if round_tool_calls.is_empty() {
                if let Some((fn_name, fn_args)) = detect_leaked_tool_call(&round_text) {
                    let call_id = uuid::Uuid::new_v4().to_string()[..8].to_string();
                    round_tool_calls.insert(0, (call_id, fn_name, fn_args.to_string()));
                }
            }

            if round_tool_calls.is_empty() {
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

                let result_str = if tc_name == "update_steps" {
                    steps = normalize_steps(&args_val["steps"]);
                    turn.emit("steps", json!({"steps": steps})).await;
                    json!({"ok": true, "steps": steps}).to_string()
                } else {
                    let exec_res = execute_tool(tc_name, &args_val, &workspace, conv.allow_outside_reads).await;
                    if let Some(fc) = exec_res.file_change {
                        acc_changes.push(fc.clone());
                        turn.emit("file_changes", json!({"file_changes": acc_changes})).await;
                    }
                    exec_res.output
                };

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
                    "id": tc_id,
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
        if !steps.is_empty() {
            finalize_steps(&mut steps, turn_errored || was_cancelled);
            turn.emit("steps", json!({"steps": steps})).await;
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
            if final_status == "done" && !acc_text.trim().is_empty() {
                let this = self.clone();
                let cid_bg = cid.clone();
                tokio::spawn(async move {
                    let _ = this.refresh_conversation_summary(&cid_bg, true).await;
                });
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
            if let Some(last) = msgs.iter().rev().find(|m| m.role == "assistant") {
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
