//! Conversation turn queuing, multi-step tool loop orchestration, parallel tool execution,
//! approval/question gating, share_file dispatch, compaction recovery, and startup auto-resume.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::backups;
use crate::config::AppConfig;
use crate::engine::clean_model_display_name;
use crate::tools::{
    apply_step_operations, auto_start_next_pending_step, build_file_diff_entry,
    builtin_tool_schemas, capture_pre_shell_state, collect_post_shell_changes,
    compute_approval_diff_with_policy, detect_leaked_tool_call, execute_share_file,
    execute_sync_fs_tool_with_tid, extract_file_path_from_args, extract_leaked_tool_calls,
    file_modify_op_with_args, finalize_steps, format_ask_user_answer_result, format_plan_status,
    format_plan_sync_reminder, is_complete_step_status, is_file_modify_tool, needs_approval,
    parse_ask_user_args, parse_step_operations, read_text_snapshot, step_to_json, truncate_chars,
    PlanStep, PreShellFileState, ToolExecResult, DIFF_SNAPSHOT_MAX_BYTES,
};
use crate::mcp::McpToolSpec;
use crate::tools::{
    activate_deferred_tools, is_unknown_tool_result, parse_unknown_tool_name, partition_mcp_tools,
    search_deferred_tools, DeferredToolEntry, MCP_SEARCH_TOOL_NAME,
};
use crate::util::{lock_unpoison, now_ts};

use super::live_turn::{LiveTurn, PendingApproval, PendingQuestion, QueuedPrompt, SseFrame};
use super::llm::{StepOutcome, StreamStepMetaCtx};
use super::prompt::{COMPACT_MARKER, INITIAL_REQUEST_MARKER};
use super::sanitize::{
    clean_push_text, contains_leaked_meta_tag, strip_chat_meta_tags,
    strip_complete_leaked_calls_text, strip_leaked_tool_call_text,
};
use super::transcript::{
    build_resume_history_from_db, estimate_messages_tokens, prepare_continuation_messages,
};
use super::{AgentRuntime, HelperLlmGuard};

const MAX_CONV_LOCKS: usize = 512;
const MAX_LIVE_TRANSCRIPTS: usize = 128;
const MAX_TERM_LRU: usize = 256;

/// Max deferred tools whose schemas `mcp_search` activates per call
/// (port of agy-local-web v5.6.0).
const MCP_SEARCH_ACTIVATE_LIMIT: usize = 5;

/// v5.6.0 (port): per-turn mutable deferred-tool state shared across the turn
/// loop (Mutex guard so `&mut` catalog updates are visible to every later
/// step's request build):
/// - `0`: remaining deferred catalog entries (activated tools are removed)
/// - `1`: activated tool names (idempotence across repeated activations)
/// - `2`: full JSON schemas loaded on demand, appended to each request
type DeferredTurnState = (Vec<DeferredToolEntry>, Vec<String>, Vec<Value>);

/// v5.6.1 (port): render the self-describing recovery result for a deferred
/// MCP tool called before its schema was advertised. Pure rendering half so it
/// is unit-testable without a live turn: takes the catalog / activated names
/// and the call args directly.
fn deferred_dead_end_result(
    fn_name: &str,
    args_val: &Value,
    catalog: &[DeferredToolEntry],
    activated: &[String],
) -> String {
    let requested = args_val
        .get("query")
        .or_else(|| args_val.get("Query"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let hits = match &requested {
        Some(q) => search_deferred_tools(catalog, q),
        None => search_deferred_tools(catalog, ""),
    };
    let mut out = format!(
        "Error: `{fn_name}` is not a callable tool — the runtime has no schema for it \
         (lazy MCP tools are only callable once their schema has been advertised)."
    );
    if let Some(q) = &requested {
        out.push_str(&format!(
            "\nCatalog search for `{q}` returned {} match(es): {}",
            hits.len(),
            if hits.is_empty() {
                "none".to_string()
            } else {
                hits.iter()
                    .map(|h| h["name"].as_str().unwrap_or("").to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
    }
    if !catalog.is_empty() {
        let names: Vec<String> = catalog.iter().map(|d| d.exposed_name.clone()).collect();
        out.push_str(&format!(
            "\nRemaining deferred catalog ({}): {}",
            names.len(),
            names.join(", ")
        ));
    }
    if !activated.is_empty() {
        out.push_str(&format!(
            "\nAlready activated this turn: {}",
            activated.join(", ")
        ));
    }
    out.push_str(
        "\nRecover: call `mcp_search` with the capability keywords to load the schema, \nthen call the tool by its exact exposed name.",
    );
    out
}

fn is_tool_error_output(out: &str) -> bool {
    out.starts_with("Error:") || out.starts_with("Error ") || out.starts_with("Tool panicked:")
}

fn is_plan_bookkeeping_tool(low: &str) -> bool {
    matches!(low, "update_steps" | "get_steps")
}

fn is_parallel_read_fs_tool(low: &str) -> bool {
    matches!(
        low,
        "read_file"
            | "view_file"
            | "list_directory"
            | "list_dir"
            | "find_file"
            | "find_by_name"
            | "search_directory"
            | "grep_search"
            | "command_status"
    )
}

fn parse_subagent_call_args(args_val: &Value, default_ws: &str) -> (String, String, String, String, bool) {
    let sub_prompt = args_val["Prompt"]
        .as_str()
        .or_else(|| args_val["prompt"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let sub_role = args_val["Role"]
        .as_str()
        .or_else(|| args_val["role"].as_str())
        .unwrap_or("Researcher")
        .to_string();
    let sub_model = args_val["Model"]
        .as_str()
        .or_else(|| args_val["model"].as_str())
        .unwrap_or("")
        .to_string();
    let sub_ws = args_val["Workspace"]
        .as_str()
        .or_else(|| args_val["workspace"].as_str())
        .unwrap_or(default_ws)
        .to_string();
    let sub_ro = args_val["ReadOnly"]
        .as_bool()
        .or_else(|| args_val["read_only"].as_bool())
        .unwrap_or(false);
    (sub_prompt, sub_role, sub_model, sub_ws, sub_ro)
}

struct TurnRunCtx<'a> {
    cid: &'a str,
    turn: &'a Arc<LiveTurn>,
    workspace: String,
    approval_mode: String,
    review_file_edits: bool,
    allow_outside_reads: bool,
    read_only: bool,
    allow_subagents: bool,
    orchestrator_only: bool,
    /// Discovered MCP tool specs for this turn, keyed by exposed name.
    mcp_map: HashMap<String, McpToolSpec>,
    /// Full MCP tool specs — the schema source for on-demand activation.
    mcp_all: Vec<McpToolSpec>,
    /// v5.6.0: mutable deferred-tool state shared across the whole turn.
    /// std::sync (not tokio) mutex: every critical section is pure in-memory
    /// access with no await while held, matching the web repo. A tokio
    /// mutex here forced `blocking_lock()` in sync contexts, which panics
    /// when called from inside an async runtime worker thread.
    deferred_state: Arc<std::sync::Mutex<DeferredTurnState>>,
    prompt: &'a str,
    assistant_msg_id: String,
    subagent_run_id: &'a str,
}

struct TurnArtifacts<'a> {
    acc_text: &'a mut String,
    acc_thoughts: &'a mut String,
    acc_tools: &'a mut Vec<Value>,
    acc_segments: &'a mut Vec<Value>,
    acc_changes: &'a mut Vec<Value>,
    steps: &'a mut Vec<PlanStep>,
    file_snapshots: &'a mut HashMap<String, Option<String>>,
    edited_file_order: &'a mut Vec<String>,
    shared_files: &'a mut Vec<Value>,
    last_usage: &'a Value,
    active_bg_cmds: &'a mut HashMap<String, String>,
    bg_shell_states: &'a mut HashMap<String, PreShellFileState>,
    steps_since_plan_update: &'a mut u32,
}

impl AgentRuntime {
    pub async fn is_running(&self, cid: &str) -> bool {
        let map = self.active_turns.lock().await;
        map.get(cid)
            .map(|t| !t.finished.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    /// Evict finished `LiveTurn`s after retention window and cap internalCaches.
    pub fn sweep_finished_turns(&self) {
        const TURN_RETENTION_SECS: f64 = 2.0 * 3600.0;
        let now = now_ts();
        let active_cids: HashSet<String>;
        if let Ok(map) = self.active_turns.try_lock() {
            active_cids = map.keys().cloned().collect();
        } else {
            return;
        }
        for cid in &active_cids {
            let is_done = match self.active_turns.try_lock() {
                Ok(map) => map
                    .get(cid)
                    .map(|t| t.finished.load(Ordering::SeqCst))
                    .unwrap_or(false),
                Err(_) => continue,
            };
            if !is_done {
                if let Ok(mut m) = self.turn_done_since.try_lock() {
                    m.remove(cid);
                }
                continue;
            }
            let first_done = {
                let Ok(mut m) = self.turn_done_since.try_lock() else {
                    continue;
                };
                *m.entry(cid.clone()).or_insert(now)
            };
            if now - first_done >= TURN_RETENTION_SECS {
                if let Ok(mut m) = self.turn_done_since.try_lock() {
                    m.remove(cid);
                }
                if let Ok(mut map) = self.active_turns.try_lock() {
                    let still_done = map
                        .get(cid)
                        .map(|t| t.finished.load(Ordering::SeqCst))
                        .unwrap_or(false);
                    if still_done {
                        map.remove(cid);
                    }
                }
            }
        }
        {
            let mut lts = lock_unpoison(&self.live_transcripts);
            if lts.len() > MAX_LIVE_TRANSCRIPTS {
                lts.retain(|k, _| active_cids.contains(k));
                if lts.len() > MAX_LIVE_TRANSCRIPTS {
                    let excess = lts.len() - MAX_LIVE_TRANSCRIPTS;
                    let drop_keys: Vec<String> = lts.keys().take(excess).cloned().collect();
                    for k in drop_keys {
                        lts.remove(&k);
                    }
                }
            }
        }
        {
            let mut locks = lock_unpoison(&self.conv_locks);
            if locks.len() > MAX_CONV_LOCKS {
                locks.retain(|k, v| {
                    active_cids.contains(k) || Arc::strong_count(v) > 1 || v.try_lock().is_err()
                });
            }
        }
        {
            let mut tlru = lock_unpoison(&self.term_lru);
            if tlru.len() > MAX_TERM_LRU {
                tlru.retain(|k, _| active_cids.contains(k));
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
        let turn_opt = { self.active_turns.lock().await.get(cid).cloned() };
        if let Some(t) = turn_opt {
            if !t.finished.load(Ordering::SeqCst) {
                t.interrupt_for_queue.store(false, Ordering::SeqCst);
                t.emit("queue_update", json!({"queue": []})).await;
            }
        }
    }

    async fn has_queued_prompt(&self, cid: &str) -> bool {
        let q = self.queues.lock().await;
        q.get(cid).map(|dq| !dq.is_empty()).unwrap_or(false)
    }

    pub async fn cancel_turn(&self, cid: &str) -> bool {
        self.queues.lock().await.remove(cid);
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
        let qids: Vec<String> = self
            .pending_questions
            .lock()
            .await
            .iter()
            .filter(|(_, q)| q.conversation_id == cid)
            .map(|(k, _)| k.clone())
            .collect();
        for qid in qids {
            self.resolve_question(&qid, None).await;
        }
        cancelled
    }

    pub async fn reset_conversation(&self, cid: &str) {
        self.cancel_turn(cid).await;
        self.invalidate_live_transcript(cid);
        lock_unpoison(&self.conv_locks).remove(cid);
        if let Some(tid) = lock_unpoison(&self.term_lru).remove(cid) {
            self.shell_pool.kill_term(&tid);
        }
    }

    pub async fn list_pending_approvals(&self, cid: &str) -> Vec<Value> {
        self.approvals
            .lock()
            .await
            .values()
            .filter(|a| a.conversation_id == cid)
            .map(|a| a.to_public_json())
            .collect()
    }

    pub async fn resolve_approval(&self, approval_id: &str, approved: bool) -> bool {
        let item = self.approvals.lock().await.remove(approval_id);
        let Some(ap) = item else {
            return false;
        };
        let ok = ap.resolve(approved);
        self.emit_live_event_if_open(
            &ap.conversation_id,
            "approval_resolved",
            json!({"approval_id": approval_id, "approved": approved}),
        )
        .await;
        ok
    }

    pub async fn list_pending_questions(&self, cid: &str) -> Vec<Value> {
        self.pending_questions
            .lock()
            .await
            .values()
            .filter(|q| q.conversation_id == cid)
            .map(|q| q.to_public_json())
            .collect()
    }

    pub async fn resolve_question(&self, question_id: &str, answer: Option<Value>) -> bool {
        let item = self.pending_questions.lock().await.remove(question_id);
        let Some(pq) = item else {
            return false;
        };
        let answered = answer.is_some();
        let ok = pq.resolve(answer);
        self.emit_live_event_if_open(
            &pq.conversation_id,
            "question_resolved",
            json!({
                "question_id": question_id,
                "answered": answered,
                "skipped": !answered,
            }),
        )
        .await;
        ok
    }

    async fn request_approval(
        &self,
        cid: &str,
        turn: &Arc<LiveTurn>,
        tool_name: &str,
        args: &Value,
        diff: &str,
    ) -> bool {
        let aid = Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        let ap = PendingApproval::new_with_sender(
            aid.clone(),
            cid.to_string(),
            tool_name.to_string(),
            args.clone(),
            diff.to_string(),
            now_ts(),
            tx,
        );
        let pub_json = ap.to_public_json();
        self.approvals.lock().await.insert(aid.clone(), ap);
        turn.emit("approval_required", pub_json).await;

        let res = tokio::select! {
            _ = turn.cancel_notify.notified() => false,
            _ = tokio::time::sleep(Duration::from_secs(300)) => false,
            r = rx => r.unwrap_or(false),
        };
        let was_pending = self.approvals.lock().await.remove(&aid).is_some();
        if was_pending {
            turn.emit(
                "approval_resolved",
                json!({"approval_id": aid, "approved": false, "cancelled": turn.cancelled.load(Ordering::SeqCst)}),
            )
            .await;
        }
        res
    }

    async fn request_user_question(
        &self,
        cid: &str,
        turn: &Arc<LiveTurn>,
        tool_call_id: &str,
        args: &Value,
        tool_err: &mut String,
    ) -> String {
        let (title, questions) = match parse_ask_user_args(args) {
            Ok(parsed) => parsed,
            Err(err) => {
                *tool_err = err.clone();
                return err;
            }
        };
        let qid = Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        let pq = PendingQuestion::new_with_sender(
            qid.clone(),
            cid.to_string(),
            tool_call_id.to_string(),
            title,
            questions.clone(),
            now_ts(),
            tx,
        );
        let pub_json = pq.to_public_json();
        self.pending_questions.lock().await.insert(qid.clone(), pq);
        turn.emit("question_required", pub_json).await;

        enum WaitOutcome {
            Cancelled,
            TimedOut,
            Resolved(Option<Value>),
        }
        let outcome = tokio::select! {
            _ = turn.cancel_notify.notified() => WaitOutcome::Cancelled,
            _ = tokio::time::sleep(Duration::from_secs(600)) => WaitOutcome::TimedOut,
            r = rx => WaitOutcome::Resolved(r.unwrap_or(None)),
        };
        let was_still_pending = self.pending_questions.lock().await.remove(&qid).is_some();
        match outcome {
            WaitOutcome::Cancelled => {
                if was_still_pending {
                    turn.emit(
                        "question_resolved",
                        json!({"question_id": qid, "answered": false, "skipped": true}),
                    )
                    .await;
                }
                *tool_err = "Cancelled by user.".to_string();
                "Cancelled by user.".to_string()
            }
            WaitOutcome::TimedOut => {
                if was_still_pending {
                    turn.emit(
                        "question_resolved",
                        json!({"question_id": qid, "answered": false, "skipped": false, "timeout": true}),
                    )
                    .await;
                }
                json!({
                    "status": "timed_out",
                    "note": "User did not respond within 10 minutes."
                })
                .to_string()
            }
            WaitOutcome::Resolved(Some(submission)) => {
                format_ask_user_answer_result(&questions, &submission)
            }
            WaitOutcome::Resolved(None) => json!({
                "status": "skipped",
                "note": "User dismissed the prompt without answering. Proceed with reasonable defaults or ask again only if strictly blocked."
            })
            .to_string(),
        }
    }

    pub async fn subscribe_turn(
        &self,
        cid: &str,
    ) -> Option<(Vec<SseFrame>, broadcast::Receiver<SseFrame>, bool)> {
        let turn = {
            let map = self.active_turns.lock().await;
            map.get(cid).cloned()
        }?;
        let history = turn.history.lock().await.clone();
        let rx = turn.tx.subscribe();
        let finished = turn.finished.load(Ordering::SeqCst);
        Some((history, rx, finished))
    }

    /// Start a new turn or queue/steer it if one is already active for `cid`.
    /// Returns `(gen, was_queued)`.
    pub async fn start_or_queue(
        self: &Arc<Self>,
        cid: &str,
        raw_prompt: &str,
        force_compact: bool,
    ) -> Result<(u64, bool)> {
        let marker_compact = raw_prompt.starts_with(COMPACT_MARKER);
        let eff_compact = force_compact || marker_compact;
        let prompt = if marker_compact {
            raw_prompt[COMPACT_MARKER.len()..].trim_start().to_string()
        } else {
            raw_prompt.to_string()
        };

        let existing_turn = { self.active_turns.lock().await.get(cid).cloned() };
        if let Some(existing) = existing_turn {
            if !existing.finished.load(Ordering::SeqCst) {
                let queue_view: Vec<String>;
                {
                    let mut qs = self.queues.lock().await;
                    let dq = qs.entry(cid.to_string()).or_default();
                    if dq.len() < 16 {
                        dq.push_back(QueuedPrompt {
                            prompt: prompt.clone(),
                            force_compact: eff_compact,
                        });
                    }
                    queue_view = dq.iter().map(|i| i.prompt.clone()).collect();
                }
                existing.interrupt_for_queue.store(true, Ordering::SeqCst);
                existing.emit("queue_update", json!({"queue": queue_view})).await;
                if existing.running_tools.load(Ordering::SeqCst) == 0 {
                    existing.interrupted_for_queue.store(true, Ordering::SeqCst);
                    existing.cancel_notify.notify_waiters();
                }
                return Ok((existing.gen, true));
            }
        }
        let gen = self.start_turn(cid, &prompt, eff_compact).await?;
        Ok((gen, false))
    }

    pub async fn start_turn(
        self: &Arc<Self>,
        cid: &str,
        prompt: &str,
        force_compact: bool,
    ) -> Result<u64> {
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
                    let item = qs.get_mut(&cid_owned).and_then(|dq| dq.pop_front());
                    if qs.get(&cid_owned).map(|dq| dq.is_empty()).unwrap_or(false) {
                        qs.remove(&cid_owned);
                    }
                    item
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

    async fn run_turn_loop(
        self: Arc<Self>,
        cid: String,
        prompt: String,
        force_compact: bool,
        turn: Arc<LiveTurn>,
    ) {
        self.execute_single_turn(
            &cid,
            &turn,
            &prompt,
            force_compact,
            None,
            false,
            "",
            "",
        )
        .await;
    }

    fn build_initial_turn_messages(
        &self,
        ctx: &TurnRunCtx<'_>,
        system_prompt: &str,
        user_msg_id: &str,
        compaction_limit: usize,
    ) -> Vec<Value> {
        let cid = ctx.cid;
        let prompt = ctx.prompt;
        let warm = if ctx.subagent_run_id.is_empty() {
            self.load_live_transcript(cid)
                .and_then(|prior| prepare_continuation_messages(&prior, system_prompt, prompt))
        } else {
            None
        };
        if let Some(cont) = warm {
            return cont;
        }

        let cold_start_cap = (compaction_limit / 4) * 3;
        let all_db_msgs = self.db.get_messages(cid);
        let root_msg = all_db_msgs
            .iter()
            .find(|m| m.role == "user" && !m.content.trim().is_empty())
            .cloned();
        let mut exclude_ids: HashSet<String> = HashSet::from([ctx.assistant_msg_id.clone()]);
        if !user_msg_id.is_empty() {
            exclude_ids.insert(user_msg_id.to_string());
        }
        if let Some(ref rm) = root_msg {
            exclude_ids.insert(rm.id.clone());
        }
        let history_ctx =
            build_resume_history_from_db(&self.db, cid, &exclude_ids, usize::MAX, false, cold_start_cap);

        let mut cold = vec![json!({"role": "system", "content": system_prompt})];
        let root_is_current = if let Some(ref rm) = root_msg {
            if !user_msg_id.is_empty() {
                rm.id == user_msg_id
            } else {
                rm.content == prompt
            }
        } else {
            false
        };
        if let Some(ref rm) = root_msg {
            if !root_is_current {
                cold.push(json!({
                    "role": "user",
                    "content": format!("{INITIAL_REQUEST_MARKER}\n{}\n</initial_user_request>", rm.content)
                }));
            }
        }
        if !history_ctx.0.is_empty() {
            cold.push(json!({"role": "user", "content": history_ctx.0}));
            cold.push(json!({
                "role": "assistant",
                "content": "Understood. I have reviewed the prior conversation context and will continue from here."
            }));
        }
        // v5.5.2: server-side plan-recall backstop — re-anchor the model on the
        // authoritative task card immediately after a compaction/resume so work
        // does not resume out of order.
        let plan_steps: Vec<PlanStep> = self
            .db
            .plan_steps_get(cid)
            .iter()
            .map(|v| PlanStep {
                title: v["title"].as_str().unwrap_or("").to_string(),
                status: v["status"].as_str().unwrap_or("pending").to_string(),
            })
            .collect();
        if !plan_steps.is_empty() {
            cold.push(json!({
                "role": "user",
                "content": format!(
                    "[PLAN RE-ANCHOR] Context was compacted/resumed. This is the authoritative persisted plan — work strictly in this row order and call `get_steps` if you need to confirm state:\n{}",
                    format_plan_status(&plan_steps)
                ),
                "hidden": 1,
            }));
        }
        cold.push(json!({"role": "user", "content": prompt}));
        cold
    }

    async fn wait_active_bg_commands(
        &self,
        turn: &Arc<LiveTurn>,
        active_bg_cmds: &mut HashMap<String, String>,
    ) -> Option<String> {
        let summary_list: Vec<String> = active_bg_cmds
            .values()
            .map(|c| truncate_chars(c, 48))
            .collect();
        turn.emit(
            "status",
            json!({"stage": "waiting_command", "detail": format!("Waiting for running command: {}…", summary_list.join(", "))}),
        )
        .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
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
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
        if cancelled_wait {
            for id in active_bg_cmds.keys() {
                self.shell_pool.terminate_bg(id);
            }
            return None;
        }
        let mut updates = Vec::new();
        let mut finished_ids = Vec::new();
        for (id, cmd) in active_bg_cmds.iter() {
            if let Some((done, code, out)) = self.shell_pool.bg_status_snapshot(id) {
                let st = if done {
                    finished_ids.push(id.clone());
                    format!("finished (ExitCode: {})", code.unwrap_or(-1))
                } else {
                    "still running".to_string()
                };
                updates.push(format!(
                    "Command `{}` ({}) — {}:\n{}",
                    truncate_chars(cmd, 80),
                    id,
                    st,
                    if out.is_empty() {
                        "(no output yet)".to_string()
                    } else {
                        out
                    }
                ));
            } else {
                finished_ids.push(id.clone());
            }
        }
        for id in finished_ids {
            active_bg_cmds.remove(&id);
        }
        if updates.is_empty() {
            Some(String::new())
        } else {
            Some(format!(
                "System notice: Do NOT end this conversation while commands/tasks are still pending. Here is the updated status of your background command(s):\n\n{}\n\nInspect the results, wait with `command_status` if anything is still running, fix any failures, and complete the entire task wholistically.",
                updates.join("\n\n")
            ))
        }
    }

    fn record_changed_paths_into_turn(
        &self,
        arts: &mut TurnArtifacts<'_>,
        entries: Vec<(String, Option<String>)>,
    ) {
        for (path_str, before_opt) in entries {
            if !arts.file_snapshots.contains_key(&path_str) {
                arts.file_snapshots.insert(path_str.clone(), before_opt);
                arts.edited_file_order.push(path_str);
            }
        }
    }

    fn refresh_turn_file_changes(&self, arts: &mut TurnArtifacts<'_>, workspace: &str) {
        if arts.file_snapshots.is_empty() {
            arts.acc_changes.clear();
            return;
        }
        let mut items: Vec<(String, Option<String>)> = arts
            .file_snapshots
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        items.sort_by_key(|(p, _)| {
            arts.edited_file_order
                .iter()
                .position(|o| o == p)
                .unwrap_or(usize::MAX)
        });
        let mut entries = Vec::new();
        for (p_str, before) in &items {
            let p = Path::new(p_str);
            let after = read_text_snapshot(p, DIFF_SNAPSHOT_MAX_BYTES);
            if before.is_some() && after.is_none() && p.is_file() {
                // Existing file larger than DIFF_SNAPSHOT_MAX_BYTES: skip rather than misreporting as deleted.
                continue;
            }
            if let Some(d) = build_file_diff_entry(p, workspace, before.as_deref(), after.as_deref())
            {
                entries.push(d);
            }
        }
        entries.sort_by_key(|f| {
            let fp = f["path"].as_str().unwrap_or("");
            arts.edited_file_order
                .iter()
                .position(|p| p == fp)
                .unwrap_or(usize::MAX)
        });
        arts.acc_changes.retain(|f| {
            let fp = f["path"].as_str().unwrap_or("");
            !items.iter().any(|(p, _)| p == fp) && entries.iter().all(|e| e["path"].as_str() != Some(fp))
        });
        arts.acc_changes.extend(entries);
        arts.acc_changes.sort_by_key(|f| {
            let fp = f["path"].as_str().unwrap_or("");
            arts.edited_file_order
                .iter()
                .position(|p| p == fp)
                .unwrap_or(usize::MAX)
        });
    }

    /// v5.5.0 (port of agy-local-web 6e3efd5): merge a subagent worker's collected
    /// file snapshots into the parent conversation's live turn tracking, recomputing
    /// the parent's file-change diffs.
    pub(crate) async fn merge_subagent_file_changes(
        &self,
        parent_cid: &str,
        child_snapshots: HashMap<String, Option<String>>,
        child_order: Vec<String>,
    ) {
        if parent_cid.is_empty() || child_snapshots.is_empty() {
            return;
        }
        let Some(parent_turn) = self.active_turns.lock().await.get(parent_cid).cloned() else {
            return;
        };
        let parent_ws = self
            .db
            .get_conversation(parent_cid)
            .map(|c| c.workspace)
            .unwrap_or_default();
        let mut ordered = Vec::with_capacity(child_snapshots.len());
        let mut remaining = child_snapshots;
        for p in child_order {
            if let Some(snap) = remaining.remove(&p) {
                ordered.push((p, snap));
            }
        }
        for (p, snap) in remaining {
            ordered.push((p, snap));
        }
        if ordered.is_empty() {
            return;
        }
        {
            let mut g = lock_unpoison(&parent_turn.file_snapshots);
            for (path_str, before_opt) in ordered {
                if !g.contains_key(&path_str) {
                    g.insert(path_str.clone(), before_opt);
                    lock_unpoison(&parent_turn.edited_file_order).push(path_str);
                }
            }
        }
        let (snaps, order) = {
            let g = lock_unpoison(&parent_turn.file_snapshots);
            if g.is_empty() {
                return;
            }
            let mut items: Vec<(String, Option<String>)> =
                g.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let ord = lock_unpoison(&parent_turn.edited_file_order).clone();
            items.sort_by_key(|(p, _)| {
                ord.iter().position(|o| o == p).unwrap_or(usize::MAX)
            });
            (items, ord)
        };
        let ws = parent_ws;
        let computed = tokio::task::spawn_blocking(move || {
            let mut entries = Vec::new();
            for (p_str, before) in &snaps {
                let p = Path::new(p_str);
                let after = read_text_snapshot(p, DIFF_SNAPSHOT_MAX_BYTES);
                if before.is_some() && after.is_none() && p.is_file() {
                    // Existing file larger than DIFF_SNAPSHOT_MAX_BYTES: skip rather than misreporting as deleted.
                    continue;
                }
                if let Some(d) = build_file_diff_entry(p, &ws, before.as_deref(), after.as_deref())
                {
                    entries.push(d);
                }
            }
            entries.sort_by_key(|f| {
                let fp = f["path"].as_str().unwrap_or("");
                order.iter().position(|p| p == fp).unwrap_or(usize::MAX)
            });
            entries
        })
        .await
        .unwrap_or_default();
        let mut g = lock_unpoison(&parent_turn.file_changes);
        *g = computed;
    }

    async fn reconcile_bg_shell_ids(
        &self,
        arts: &mut TurnArtifacts<'_>,
        workspace: &str,
        done_ids: Vec<String>,
    ) {
        for cmd_id in done_ids {
            if let Some(pre) = arts.bg_shell_states.remove(&cmd_id) {
                let changed =
                    tokio::task::spawn_blocking(move || collect_post_shell_changes(&pre))
                        .await
                        .unwrap_or_default();
                self.record_changed_paths_into_turn(arts, changed);
            }
        }
        self.refresh_turn_file_changes(arts, workspace);
    }

    async fn handle_shell_tool_post_exec(
        &self,
        ctx: &TurnRunCtx<'_>,
        fn_name: &str,
        args_val: &Value,
        out: &str,
        pre_shell: Option<PreShellFileState>,
        arts: &mut TurnArtifacts<'_>,
    ) {
        if fn_name.eq_ignore_ascii_case("run_command") {
            if let Some(id_rest) = out.strip_prefix("Command still running in background (CommandId: ") {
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
                    if !bg_id.is_empty() {
                        if !is_explicit_daemon {
                            arts.active_bg_cmds.insert(bg_id.clone(), cmd_str.to_string());
                        }
                        if let Some(pre) = pre_shell {
                            arts.bg_shell_states.insert(bg_id, pre);
                        }
                    }
                    return;
                }
            }
            if let Some(pre) = pre_shell {
                let changed =
                    tokio::task::spawn_blocking(move || collect_post_shell_changes(&pre))
                        .await
                        .unwrap_or_default();
                self.record_changed_paths_into_turn(arts, changed);
                self.refresh_turn_file_changes(arts, &ctx.workspace);
            }
        } else if matches!(
            fn_name.to_ascii_lowercase().as_str(),
            "command_status" | "send_command_input"
        ) {
            if let Some(cmd_id) = args_val["CommandId"]
                .as_str()
                .or_else(|| args_val["command_id"].as_str())
                .map(str::trim)
            {
                let terminated = fn_name.eq_ignore_ascii_case("send_command_input")
                    && args_val["Terminate"].as_bool().unwrap_or(false);
                if terminated
                    || self
                        .shell_pool
                        .bg_status_snapshot(cmd_id)
                        .map(|(done, _, _)| done)
                        .unwrap_or(true)
                {
                    arts.active_bg_cmds.remove(cmd_id);
                    if let Some(pre) = arts.bg_shell_states.remove(cmd_id) {
                        let changed =
                            tokio::task::spawn_blocking(move || collect_post_shell_changes(&pre))
                                .await
                                .unwrap_or_default();
                        self.record_changed_paths_into_turn(arts, changed);
                        self.refresh_turn_file_changes(arts, &ctx.workspace);
                    }
                }
            }
        }
    }

    fn record_pre_write_snapshot_and_backup(
        &self,
        ctx: &TurnRunCtx<'_>,
        fn_name: &str,
        args_val: &Value,
        file_snapshots: &mut HashMap<String, Option<String>>,
        edited_file_order: &mut Vec<String>,
    ) {
        if !is_file_modify_tool(fn_name) {
            return;
        }
        if let Some(target_path) =
            extract_file_path_from_args(args_val, Path::new(&ctx.workspace))
        {
            let key = target_path.display().to_string();
            if !file_snapshots.contains_key(&key) {
                let snap = read_text_snapshot(&target_path, DIFF_SNAPSHOT_MAX_BYTES);
                file_snapshots.insert(key.clone(), snap);
                edited_file_order.push(key);
            }
        }
        let backup_set_dir = extract_file_path_from_args(args_val, Path::new(&ctx.workspace))
            .and_then(|target_path| {
                let op = file_modify_op_with_args(fn_name, args_val, &target_path)?;
                let pre = read_text_snapshot(&target_path, 32 * 1024 * 1024);
                let turn_id = ctx.turn.turn_id.clone();
                let parent_cid = if ctx.subagent_run_id.is_empty() {
                    None
                } else {
                    self.db
                        .subagent_run_get(ctx.subagent_run_id)
                        .and_then(|r| r["parent_conversation_id"].as_str().map(str::to_string))
                };
                let set_dir = backups::record_backup(
                    &self.db,
                    ctx.cid,
                    &turn_id,
                    op,
                    &target_path,
                    pre.as_deref(),
                    parent_cid.as_deref(),
                )?;
                let dir_s = set_dir.display().to_string();
                let mut sets = lock_unpoison(&ctx.turn.backup_sets);
                if !sets.contains(&dir_s) {
                    sets.push(dir_s.clone());
                }
                Some(dir_s)
            });
        if backup_set_dir.is_some() {
            tracing::info!(cid = ctx.cid, tool = %fn_name, "file backup recorded before write");
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_call_item(
        self: &Arc<Self>,
        ctx: &TurnRunCtx<'_>,
        tc_id: &str,
        fn_name: &str,
        args_val: &Value,
        arts: &mut TurnArtifacts<'_>,
        step_called_update_steps: &mut bool,
        tool_err: &mut String,
        tool_entry_idx: usize,
        sub_meta: &mut Option<(String, u64, f64)>,
    ) -> String {
        if fn_name.eq_ignore_ascii_case("ask_user") {
            if !ctx.subagent_run_id.is_empty() {
                let err = "Error: subagents cannot prompt the user directly; report the blocker to the parent agent.".to_string();
                *tool_err = err.clone();
                return err;
            }
            return self
                .request_user_question(ctx.cid, ctx.turn, tc_id, args_val, tool_err)
                .await;
        }

        if fn_name.eq_ignore_ascii_case("share_file") {
            if !ctx.subagent_run_id.is_empty() {
                let err = "Error: subagents cannot share files directly in chat; return the file path or content to the parent agent.".to_string();
                *tool_err = err.clone();
                return err;
            }
            let already_shared = arts.shared_files.len();
            let args_clone = args_val.clone();
            let ws_clone = ctx.workspace.clone();
            let allow_outside = ctx.allow_outside_reads;
            let (s_dir, sk_dir, max_bytes) = {
                let cfg = self.cfg.lock().await;
                (
                    cfg.shared_dir(),
                    cfg.shared_skills_dir(),
                    AppConfig::share_max_bytes(),
                )
            };
            let res = tokio::task::spawn_blocking(move || {
                execute_share_file(
                    &args_clone,
                    &ws_clone,
                    allow_outside,
                    Some(&sk_dir),
                    &s_dir,
                    max_bytes,
                    already_shared,
                )
            })
            .await
            .unwrap_or_else(|e| Err(format!("Error: share_file panicked: {e}")));
            return match res {
                Ok(file_meta) => {
                    let fname = file_meta["name"].as_str().unwrap_or("file").to_string();
                    let size = file_meta["size"].as_u64().unwrap_or(0);
                    let url = file_meta["url"].as_str().unwrap_or("").to_string();
                    arts.shared_files.push(file_meta);
                    let all = arts.shared_files.clone();
                    *lock_unpoison(&ctx.turn.shared_files) = all.clone();
                    if let Some(seg) = arts
                        .acc_segments
                        .iter_mut()
                        .find(|s| s["type"].as_str() == Some("shared_files"))
                    {
                        *seg = json!({"type": "shared_files", "files": all});
                    } else {
                        arts.acc_segments
                            .push(json!({"type": "shared_files", "files": all}));
                    }
                    ctx.turn.emit("shared_files", json!({"files": all})).await;
                    format!(
                        "Shared `{fname}` ({size} bytes) directly in the chat window (download URL: {url}). The user now sees an interactive preview/download card for this file."
                    )
                }
                Err(err) => {
                    *tool_err = err.clone();
                    err
                }
            };
        }

        if fn_name.eq_ignore_ascii_case("update_steps") {
            *step_called_update_steps = true;
            *arts.steps_since_plan_update = 0;
            let ops = parse_step_operations(args_val);
            let (merged, note) = apply_step_operations(arts.steps, &ops);
            let (merged, auto_started) = auto_start_next_pending_step(&merged);
            *arts.steps = merged.clone();
            let json_rows: Vec<Value> = merged.iter().map(step_to_json).collect();
            let _ = self.db.plan_steps_set(ctx.cid, &json_rows);
            if let Some(seg) = arts
                .acc_segments
                .iter_mut()
                .find(|s| s["type"].as_str() == Some("steps"))
            {
                *seg = json!({"type": "steps", "steps": json_rows});
            } else {
                arts.acc_segments
                    .push(json!({"type": "steps", "steps": json_rows}));
            }
            ctx.turn.emit("steps", json!({"steps": merged})).await;
            let auto_note = auto_started
                .map(|(idx, t)| format!(" Auto-started step {idx} as in_progress: {t}."))
                .unwrap_or_default();
            let header = match note {
                Some(n) => format!(
                    "Steps updated and persisted ({} steps in plan). {n}{auto_note}",
                    merged.len()
                ),
                None => format!(
                    "Steps updated and persisted ({} steps in plan).{auto_note}",
                    merged.len()
                ),
            };
            return if merged.is_empty() {
                header
            } else {
                format!("{header}\n\n{}", format_plan_status(&merged))
            };
        }

        if fn_name.eq_ignore_ascii_case("get_steps") {
            let mem = arts.steps.clone();
            let rows: Vec<PlanStep> = if !mem.is_empty() {
                mem
            } else {
                self.db
                    .plan_steps_get(ctx.cid)
                    .iter()
                    .map(|v| PlanStep {
                        title: v["title"].as_str().unwrap_or("").to_string(),
                        status: v["status"].as_str().unwrap_or("pending").to_string(),
                    })
                    .collect()
            };
            return format_plan_status(&rows);
        }

        if fn_name.eq_ignore_ascii_case("invoke_subagent") {
            if !ctx.allow_subagents {
                let err = "Error: subagents are disabled.".to_string();
                *tool_err = err.clone();
                return err;
            }
            let (sub_prompt, sub_role, sub_model, sub_ws, sub_ro) =
                parse_subagent_call_args(args_val, &ctx.workspace);
            let started = now_ts();
            return match self
                .launch_subagent_full(
                    ctx.cid,
                    &sub_prompt,
                    &sub_role,
                    "",
                    &sub_role,
                    &sub_model,
                    &sub_ws,
                    sub_ro,
                )
                .await
            {
                Ok(run) => {
                    let rid = run["id"].as_str().unwrap_or("").to_string();
                    if tool_entry_idx < arts.acc_tools.len() {
                        arts.acc_tools[tool_entry_idx]["subagent_run_id"] = json!(rid);
                    }
                    let res = self.wait_for_subagent_run(ctx.turn, &rid, tool_err).await;
                    let dur = (now_ts() - started).max(0.0);
                    let toks = self
                        .db
                        .subagent_run_get(&rid)
                        .and_then(|r| r["tokens"].as_u64())
                        .unwrap_or(0);
                    *sub_meta = Some((rid, toks, dur));
                    res
                }
                Err(e) => {
                    *tool_err = e.clone();
                    format!("Subagent error: {e}")
                }
            };
        }

        if ctx.orchestrator_only {
            let err = format!(
                "Error: orchestrator-only mode disables direct tool '{fn_name}'. Delegate this work via `invoke_subagent`."
            );
            *tool_err = err.clone();
            return err;
        }

        let def_tid = lock_unpoison(&self.term_lru).get(ctx.cid).cloned();
        let skills_dir = self.cfg.lock().await.shared_skills_dir();
        let ws_clone = ctx.workspace.clone();
        let pool = self.shell_pool.clone();
        let fn_clone = fn_name.to_string();
        let args_clone = args_val.clone();
        let allow_outside = ctx.allow_outside_reads;
        let read_only = ctx.read_only;
        let is_run_cmd = fn_name.eq_ignore_ascii_case("run_command");
        let (exec_res, used_tid, pre_shell): (ToolExecResult, Option<String>, Option<PreShellFileState>) =
            tokio::task::spawn_blocking(move || {
                let pre_shell = if is_run_cmd && !read_only {
                    let cmd_str = args_clone["CommandLine"]
                        .as_str()
                        .or_else(|| args_clone["command"].as_str())
                        .or_else(|| args_clone["cmd"].as_str())
                        .unwrap_or("");
                    let cwd_opt = args_clone["Cwd"]
                        .as_str()
                        .or_else(|| args_clone["cwd"].as_str());
                    Some(capture_pre_shell_state(cmd_str, &ws_clone, cwd_opt))
                } else {
                    None
                };
                let (exec_res, tid) = execute_sync_fs_tool_with_tid(
                    &fn_clone,
                    &args_clone,
                    &ws_clone,
                    allow_outside,
                    read_only,
                    &pool,
                    def_tid.as_deref(),
                    Some(&skills_dir),
                );
                (exec_res, tid, pre_shell)
            })
            .await
            .unwrap_or_else(|e| {
                (
                    ToolExecResult {
                        output: format!("Error: tool panicked: {e}"),
                        file_change: None,
                    },
                    None,
                    None,
                )
            });

        if let Some(tid) = used_tid {
            let mut tlru = lock_unpoison(&self.term_lru);
            if tlru.len() >= MAX_TERM_LRU && !tlru.contains_key(ctx.cid) {
                tlru.clear();
            }
            tlru.insert(ctx.cid.to_string(), tid);
        }
        let out = exec_res.output;
        self.handle_shell_tool_post_exec(ctx, fn_name, args_val, &out, pre_shell, arts)
            .await;
        if is_tool_error_output(&out) {
            *tool_err = out.clone();
        }
        out
    }

    async fn wait_for_subagent_run(
        &self,
        parent_turn: &Arc<LiveTurn>,
        rid: &str,
        tool_err: &mut String,
    ) -> String {
        loop {
            if parent_turn.cancelled.load(Ordering::SeqCst) {
                self.cancel_subagent(rid).await;
                *tool_err = "Cancelled".to_string();
                return "Subagent cancelled.".to_string();
            }
            if let Some(cur) = self.db.subagent_run_get(rid) {
                match cur["status"].as_str().unwrap_or("") {
                    "done" => return cur["result"].as_str().unwrap_or("").to_string(),
                    "error" | "cancelled" => {
                        *tool_err = cur["error"]
                            .as_str()
                            .unwrap_or("Subagent failed")
                            .to_string();
                        return tool_err.clone();
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn process_step_tool_calls(
        self: &Arc<Self>,
        ctx: &TurnRunCtx<'_>,
        step: &StepOutcome,
        messages: &mut Vec<Value>,
        arts: &mut TurnArtifacts<'_>,
    ) {
        messages.push(json!({
            "role": "assistant",
            "content": if step.text.is_empty() { Value::Null } else { json!(step.text) },
            "tool_calls": step.tool_calls,
        }));

        // v5.6.0 (port): on-demand schema activation — when this step called
        // deferred MCP tools by name (discovered via `mcp_search`), load their
        // full schemas now so the NEXT request advertises them. Before this,
        // the call executed but the schema was never advertised — a dead-end
        // for strict-schema clients and for the model on follow-up calls.
        {
            let mut requested: Vec<String> = Vec::new();
            for tc in step.tool_calls.iter() {
                let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
                if ctx.mcp_map.contains_key(&name) && !requested.contains(&name) {
                    requested.push(name);
                }
            }
            if !requested.is_empty() {
                let mut guard = lock_unpoison(&ctx.deferred_state);
                let ds = &mut *guard;
                if !ds.0.is_empty() {
                    let loaded =
                        activate_deferred_tools(&mut ds.0, &mut ds.1, &ctx.mcp_all, &requested);
                    if !loaded.is_empty() {
                        ds.2.extend(loaded);
                        tracing::info!(
                            cid = ctx.cid,
                            tools = ?requested,
                            "activated deferred MCP tool schema(s) on call"
                        );
                    }
                }
            }
        }

        // Pre-launch parallel-safe `invoke_subagent` calls when auto-approved (yolo mode or ReadOnly: true),
        // skipping past non-mutating plan bookkeeping and read-only calls, and stopping before any
        // mutating, interactive, or approval-required call so ordering guarantees stay intact.
        let mut prelaunched_subs: HashMap<usize, (String, usize, f64)> = HashMap::new();
        if ctx.allow_subagents {
            struct PrelaunchSubCall {
                idx: usize,
                tc_id: String,
                args_val: Value,
                prompt: String,
                role: String,
                model: String,
                ws: String,
                read_only: bool,
            }
            let mut sub_calls_to_launch: Vec<PrelaunchSubCall> = Vec::new();
            let sub_needs_approval_global = needs_approval(&ctx.approval_mode, "invoke_subagent");
            for (idx, tc) in step.tool_calls.iter().enumerate() {
                let fn_name = tc["function"]["name"].as_str().unwrap_or("");
                let low = fn_name.to_ascii_lowercase();
                if low == "invoke_subagent" {
                    let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                    let Ok(args_val) = serde_json::from_str::<Value>(args_str) else {
                        continue;
                    };
                    let (sub_prompt, sub_role, sub_model, sub_ws, sub_ro) =
                        parse_subagent_call_args(&args_val, &ctx.workspace);
                    if sub_needs_approval_global && !sub_ro {
                        break;
                    }
                    if sub_prompt.is_empty() {
                        continue;
                    }
                    let tc_id = tc["id"].as_str().unwrap_or("call_1").to_string();
                    sub_calls_to_launch.push(PrelaunchSubCall {
                        idx,
                        tc_id,
                        args_val,
                        prompt: sub_prompt,
                        role: sub_role,
                        model: sub_model,
                        ws: sub_ws,
                        read_only: sub_ro,
                    });
                } else if is_plan_bookkeeping_tool(&low) {
                    continue;
                } else {
                    break;
                }
            }
            if !sub_calls_to_launch.is_empty() {
                let batch_id = if sub_calls_to_launch.len() > 1 {
                    Uuid::new_v4().simple().to_string()[..12].to_string()
                } else {
                    String::new()
                };
                for sc in sub_calls_to_launch {
                    if let Ok(run) = self
                        .launch_subagent_full(
                            ctx.cid,
                            &sc.prompt,
                            &sc.role,
                            &batch_id,
                            &sc.role,
                            &sc.model,
                            &sc.ws,
                            sc.read_only,
                        )
                        .await
                    {
                        let rid = run["id"].as_str().unwrap_or("").to_string();
                        let started = now_ts();
                        ctx.turn.running_tools.fetch_add(1, Ordering::SeqCst);
                        let entry = json!({
                            "id": sc.tc_id,
                            "subagent_run_id": rid,
                            "name": "invoke_subagent",
                            "args": sc.args_val,
                            "arguments": sc.args_val,
                            "status": "running",
                            "result": "",
                            "error": "",
                        });
                        arts.acc_tools.push(entry.clone());
                        let t_idx = arts.acc_tools.len() - 1;
                        arts.acc_segments.push(json!({
                            "type": "tool",
                            "tool_id": sc.tc_id,
                            "name": "invoke_subagent",
                            "args": sc.args_val,
                            "arguments": sc.args_val,
                        }));
                        ctx.turn.emit("tool_call", entry).await;
                        prelaunched_subs.insert(sc.idx, (rid, t_idx, started));
                    }
                }
            }
        }

        // Pre-spawn parallel-safe non-subagent tool calls when 2+ calls are present, skipping
        // past plan bookkeeping (`update_steps`/`get_steps`) and breaking immediately before any
        // mutating or approval-required call so read-after-write ordering and approval prompts
        // are strictly preserved.
        type ParallelToolJoin = JoinHandle<(String, String, Option<String>, Option<PreShellFileState>)>;
        let mut prelaunched_parallel: HashMap<usize, (usize, ParallelToolJoin)> = HashMap::new();
        if step.tool_calls.len() > 1 && !ctx.orchestrator_only {
            let skills_dir = self.cfg.lock().await.shared_skills_dir();
            for (idx, tc) in step.tool_calls.iter().enumerate() {
                if prelaunched_subs.contains_key(&idx) {
                    continue;
                }
                let tc_id = tc["id"].as_str().unwrap_or("call_1").to_string();
                let fn_name = tc["function"]["name"].as_str().unwrap_or("tool").to_string();
                let low = fn_name.to_ascii_lowercase();
                if is_plan_bookkeeping_tool(&low) {
                    continue;
                }
                let is_parallel_fs = is_parallel_read_fs_tool(&low)
                    || (low == "run_command" && !needs_approval(&ctx.approval_mode, &fn_name));
                // v5.5.8 (port): auto-approved MCP calls join the parallel prefix
                // (same policy as agy-local-web: MCP tools in non-yolo modes are
                // pre-launchable when the approval policy does not gate them).
                let is_mcp = ctx.mcp_map.contains_key(&fn_name)
                    && !needs_approval(&ctx.approval_mode, &fn_name);
                if !is_parallel_fs && !is_mcp {
                    break;
                }
                let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                let Ok(args_val) = (if args_str.trim().is_empty() {
                    Ok(json!({}))
                } else {
                    serde_json::from_str::<Value>(args_str)
                }) else {
                    continue;
                };
                ctx.turn.running_tools.fetch_add(1, Ordering::SeqCst);
                let entry = json!({
                    "id": tc_id,
                    "name": fn_name,
                    "args": args_val,
                    "arguments": args_val,
                    "status": "running",
                    "result": "",
                    "error": "",
                });
                arts.acc_tools.push(entry.clone());
                let t_idx = arts.acc_tools.len() - 1;
                arts.acc_segments.push(json!({
                    "type": "tool",
                    "tool_id": tc_id,
                    "name": fn_name,
                    "args": args_val,
                    "arguments": args_val,
                }));
                ctx.turn.emit("tool_call", entry).await;

                let def_tid = lock_unpoison(&self.term_lru).get(ctx.cid).cloned();
                let ws_clone = ctx.workspace.clone();
                let pool = self.shell_pool.clone();
                let fn_clone = fn_name.clone();
                let args_clone = args_val.clone();
                let allow_outside = ctx.allow_outside_reads;
                let read_only = ctx.read_only;
                let sk = skills_dir.clone();
                let is_run_cmd = fn_name.eq_ignore_ascii_case("run_command");
                if is_mcp {
                    // v5.5.8 (port): MCP tool call — dispatch to the MCP client
                    // instead of the builtin FS/shell executor.
                    let mcp_spec = ctx.mcp_map.get(&fn_name).cloned().expect("is_mcp checked");
                    let handle = tokio::spawn(async move {
                        let out = crate::mcp::call_mcp_tool(&mcp_spec, args_val).await;
                        let err = if is_tool_error_output(&out) {
                            out.clone()
                        } else {
                            String::new()
                        };
                        (out, err, None, None)
                    });
                    prelaunched_parallel.insert(idx, (t_idx, handle));
                    continue;
                }
                let handle = tokio::spawn(async move {
                    let (exec_res, used_tid, pre_shell) = tokio::task::spawn_blocking(move || {
                        let pre_shell = if is_run_cmd && !read_only {
                            let cmd_str = args_clone["CommandLine"]
                                .as_str()
                                .or_else(|| args_clone["command"].as_str())
                                .or_else(|| args_clone["cmd"].as_str())
                                .unwrap_or("");
                            let cwd_opt = args_clone["Cwd"]
                                .as_str()
                                .or_else(|| args_clone["cwd"].as_str());
                            Some(capture_pre_shell_state(cmd_str, &ws_clone, cwd_opt))
                        } else {
                            None
                        };
                        let (exec_res, tid) = execute_sync_fs_tool_with_tid(
                            &fn_clone,
                            &args_clone,
                            &ws_clone,
                            allow_outside,
                            read_only,
                            &pool,
                            def_tid.as_deref(),
                            Some(&sk),
                        );
                        (exec_res, tid, pre_shell)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        (
                            ToolExecResult {
                                output: format!("Error: tool panicked: {e}"),
                                file_change: None,
                            },
                            None,
                            None,
                        )
                    });
                    let out = exec_res.output;
                    let err = if is_tool_error_output(&out) {
                        out.clone()
                    } else {
                        String::new()
                    };
                    (out, err, used_tid, pre_shell)
                });
                prelaunched_parallel.insert(idx, (t_idx, handle));
            }
        }

        let mut step_called_update_steps = false;
        let skills_dir = self.cfg.lock().await.shared_skills_dir();
        for (tc_pos, tc) in step.tool_calls.iter().enumerate() {
            if ctx.turn.cancelled.load(Ordering::SeqCst) {
                break;
            }
            let tc_id_raw = tc["id"].as_str().unwrap_or("");
            let tc_id = if tc_id_raw.is_empty() {
                format!("call_{}", tc_pos + 1)
            } else {
                tc_id_raw.to_string()
            };
            let fn_name = tc["function"]["name"].as_str().unwrap_or("tool").to_string();
            let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
            let parsed_args = if args_str.trim().is_empty() {
                Ok(json!({}))
            } else {
                serde_json::from_str::<Value>(args_str)
            };
            let (args_val, parse_err) = match parsed_args {
                Ok(v) => (v, None),
                Err(e) => (
                    json!({"_raw_truncated_arguments": truncate_chars(args_str, 400)}),
                    Some(format!(
                        "Error: truncated or invalid JSON arguments for `{fn_name}` ({e}). Retry `{fn_name}` with valid JSON (for large `edit_file` edits, use smaller chunks)."
                    )),
                ),
            };

            let prelaunched = prelaunched_subs.remove(&tc_pos);
            let prelaunched_par = prelaunched_parallel.remove(&tc_pos);
            let tool_entry_idx = if let Some((_, existing_idx, _)) = &prelaunched {
                *existing_idx
            } else if let Some((existing_idx, _)) = &prelaunched_par {
                *existing_idx
            } else {
                ctx.turn.running_tools.fetch_add(1, Ordering::SeqCst);
                let entry = json!({
                    "id": tc_id,
                    "name": fn_name,
                    "args": args_val,
                    "arguments": args_val,
                    "status": "running",
                    "result": "",
                    "error": "",
                });
                arts.acc_tools.push(entry.clone());
                let idx = arts.acc_tools.len() - 1;
                arts.acc_segments.push(json!({
                    "type": "tool",
                    "tool_id": tc_id,
                    "name": fn_name,
                    "args": args_val,
                    "arguments": args_val,
                }));
                ctx.turn.emit("tool_call", entry).await;
                idx
            };

            if !ctx.subagent_run_id.is_empty() {
                let target_hint = args_val
                    .get("path")
                    .or_else(|| args_val.get("Path"))
                    .or_else(|| args_val.get("file_path"))
                    .or_else(|| args_val.get("Query"))
                    .or_else(|| args_val.get("Pattern"))
                    .or_else(|| args_val.get("toolSummary"))
                    .or_else(|| args_val.get("CommandLine"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().rsplit(['/', '\\']).next().unwrap_or(s.trim()))
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_chars(s, 36));
                let stage_msg = match target_hint {
                    Some(h) => format!("Running {fn_name} ({h})…"),
                    None => format!("Running {fn_name}…"),
                };
                self.update_subagent_stage(ctx.subagent_run_id, &stage_msg)
                    .await;
            }

            let sub_ro_auto = fn_name.eq_ignore_ascii_case("invoke_subagent")
                && args_val["ReadOnly"]
                    .as_bool()
                    .or_else(|| args_val["read_only"].as_bool())
                    .unwrap_or(false);
            let approved = if prelaunched.is_some()
                || prelaunched_par.is_some()
                || (ctx.orchestrator_only && !fn_name.eq_ignore_ascii_case("invoke_subagent"))
                || sub_ro_auto
                || fn_name.eq_ignore_ascii_case(MCP_SEARCH_TOOL_NAME)
            {
                true
            } else if parse_err.is_some() {
                false
            } else if (ctx.review_file_edits && is_file_modify_tool(&fn_name))
                || needs_approval(&ctx.approval_mode, &fn_name)
            {
                let diff = compute_approval_diff_with_policy(
                    &fn_name,
                    &args_val,
                    &ctx.workspace,
                    ctx.allow_outside_reads,
                    Some(&skills_dir),
                );
                self.request_approval(ctx.cid, ctx.turn, &fn_name, &args_val, &diff)
                    .await
            } else {
                true
            };

            let mut tool_err = String::new();
            let mut sub_meta: Option<(String, u64, f64)> = None;
            let tool_result = if let Some((rid, _, started)) = prelaunched {
                let res = self.wait_for_subagent_run(ctx.turn, &rid, &mut tool_err).await;
                let dur = (now_ts() - started).max(0.0);
                let toks = self
                    .db
                    .subagent_run_get(&rid)
                    .and_then(|r| r["tokens"].as_u64())
                    .unwrap_or(0);
                sub_meta = Some((rid, toks, dur));
                res
            } else if let Some((_, handle)) = prelaunched_par {
                let (out, err, used_tid, pre_shell) = handle.await.unwrap_or_else(|e| {
                    (
                        format!("Error: tool panicked: {e}"),
                        format!("Tool panicked: {e}"),
                        None,
                        None,
                    )
                });
                if let Some(tid) = used_tid {
                    let mut tlru = lock_unpoison(&self.term_lru);
                    if tlru.len() >= MAX_TERM_LRU && !tlru.contains_key(ctx.cid) {
                        tlru.clear();
                    }
                    tlru.insert(ctx.cid.to_string(), tid);
                }
                self.handle_shell_tool_post_exec(ctx, &fn_name, &args_val, &out, pre_shell, arts)
                    .await;
                tool_err = err;
                out
            } else if let Some(perr) = parse_err {
                tool_err = perr.clone();
                perr
            } else if !approved {
                tool_err = "Tool execution denied by user.".to_string();
                "Denied by user.".to_string()
            } else if fn_name.eq_ignore_ascii_case(MCP_SEARCH_TOOL_NAME) {
                // v5.5.8/v5.6.0 (port): `mcp_search` returns matching deferred-tool
                // catalog entries AND activates the top matches immediately — a
                // match is only useful if the model can call it on the very next
                // request, so its full schema is loaded now (advertised from the
                // next step onward via the per-step tool-set re-derivation).
                let query = args_val["query"].as_str().unwrap_or("");
                let (matches, activated_now, already_active) = {
                    let mut guard = lock_unpoison(&ctx.deferred_state);
                    let ds = &mut *guard;
                    let matches = search_deferred_tools(&ds.0, query);
                    let names: Vec<String> = matches
                        .iter()
                        .take(MCP_SEARCH_ACTIVATE_LIMIT)
                        .filter_map(|m| m["name"].as_str().map(str::to_string))
                        .collect();
                    let loaded =
                        activate_deferred_tools(&mut ds.0, &mut ds.1, &ctx.mcp_all, &names);
                    ds.2.extend(loaded);
                    let q = query.trim().to_ascii_lowercase();
                    let already: Vec<String> = ds
                        .1
                        .iter()
                        .filter(|n| {
                            !q.is_empty()
                                && q.split_whitespace()
                                    .any(|tok| n.to_ascii_lowercase().contains(tok))
                        })
                        .cloned()
                        .collect();
                    (matches.clone(), ds.2.clone(), already)
                };
                let mut out = if matches.is_empty() {
                    if ctx.mcp_map.is_empty() {
                        "No MCP tools are attached to this conversation."
                    } else {
                        "No deferred matches — all attached MCP tools are already fully advertised."
                    }
                    .to_string()
                } else {
                    format!(
                        "Deferred MCP tool matches for `{query}`:\n{}",
                        serde_json::to_string_pretty(&matches)
                            .unwrap_or_else(|_| format!("{matches:?}"))
                    )
                };
                if !activated_now.is_empty() {
                    let names: Vec<String> = activated_now
                        .iter()
                        .filter_map(|v| v["function"]["name"].as_str().map(str::to_string))
                        .collect();
                    out.push_str(&format!(
                        "\nActivated full schema(s) for: {}. Call {} by exact name in your next step.",
                        names.join(", "),
                        names.join(", ")
                    ));
                }
                if !already_active.is_empty() {
                    out.push_str(&format!(
                        "\nAlready activated this turn: {}",
                        already_active.join(", ")
                    ));
                }
                out
            } else if let Some(mcp_spec) = ctx.mcp_map.get(&fn_name).cloned() {
                // v5.5.8 (port): serial-path MCP dispatch (approval-gated or
                // single-call steps that were not pre-launched).
                let out = crate::mcp::call_mcp_tool(&mcp_spec, args_val.clone()).await;
                if is_tool_error_output(&out) {
                    tool_err = out.clone();
                }
                out
            } else {
                self.record_pre_write_snapshot_and_backup(
                    ctx,
                    &fn_name,
                    &args_val,
                    arts.file_snapshots,
                    arts.edited_file_order,
                );
                self.execute_tool_call_item(
                    ctx,
                    &tc_id,
                    &fn_name,
                    &args_val,
                    arts,
                    &mut step_called_update_steps,
                    &mut tool_err,
                    tool_entry_idx,
                    &mut sub_meta,
                )
                .await
            };

            // v5.6.1 (port): deferred-call repair — an `Unknown tool 'x'` result
            // for a name the lazy-loading catalog knows about means the call
            // reached the runtime with no advertised schema. Replace the opaque
            // error with the catalog state + recovery instructions, and
            // activate the schema now so the NEXT request can carry it.
            let mut tool_result = tool_result;
            if is_unknown_tool_result(&tool_result) {
                let unknown_name = parse_unknown_tool_name(&tool_result).unwrap_or_default();
                let known_deferred = {
                    let ds = lock_unpoison(&ctx.deferred_state);
                    !unknown_name.is_empty()
                        && ds.0.iter().any(|d| d.exposed_name == unknown_name)
                };
                if known_deferred {
                    tracing::warn!(
                        cid = ctx.cid,
                        tool = %unknown_name,
                        "deferred MCP tool called without an advertised schema — repairing"
                    );
                    let repaired = {
                        let ds = lock_unpoison(&ctx.deferred_state);
                        deferred_dead_end_result(&unknown_name, &args_val, &ds.0, &ds.1)
                    };
                    {
                        let mut guard = lock_unpoison(&ctx.deferred_state);
                        let ds = &mut *guard;
                        let want = vec![unknown_name.clone()];
                        let loaded =
                            activate_deferred_tools(&mut ds.0, &mut ds.1, &ctx.mcp_all, &want);
                        ds.2.extend(loaded);
                    }
                    tool_result = repaired;
                    tool_err = format!(
                        "Error: deferred MCP tool `{unknown_name}` was called before its schema was advertised; schema activated for the next request."
                    );
                } else if unknown_name.is_empty() {
                    tool_result = format!(
                        "{tool_result}\n\nIf this is an MCP tool, call `mcp_search` to list the deferred catalog and use its exact exposed name."
                    );
                }
            }

            if is_file_modify_tool(&fn_name) && tool_err.is_empty() {
                self.refresh_turn_file_changes(arts, &ctx.workspace);
            }

            let remaining = ctx
                .turn
                .running_tools
                .fetch_sub(1, Ordering::SeqCst)
                .saturating_sub(1);

            let mut entry = json!({
                "id": tc_id,
                "name": fn_name,
                "args": args_val,
                "arguments": args_val,
                "status": if tool_err.is_empty() { "done" } else { "error" },
                "result": tool_result,
                "error": truncate_chars(&tool_err, 4_000),
            });
            if let Some((rid, toks, dur)) = sub_meta {
                entry["subagent_run_id"] = json!(rid);
                if toks > 0 {
                    entry["tokens"] = json!(toks);
                }
                entry["duration_s"] = json!(dur);
            }
            if tool_entry_idx < arts.acc_tools.len() {
                arts.acc_tools[tool_entry_idx] = entry.clone();
            }
            if let Some(seg) = arts
                .acc_segments
                .iter_mut()
                .find(|s| s["type"].as_str() == Some("tool") && s["tool_id"].as_str() == Some(&tc_id))
            {
                seg["result"] = json!(tool_result);
                seg["error"] = entry["error"].clone();
                seg["status"] = entry["status"].clone();
            }
            ctx.turn.emit("tool_result", entry).await;

            if ctx.turn.interrupt_for_queue.load(Ordering::SeqCst)
                && remaining == 0
                && !ctx.turn.interrupted_for_queue.swap(true, Ordering::SeqCst)
            {
                ctx.turn.cancel_notify.notify_waiters();
            }

            if !ctx.assistant_msg_id.is_empty() {
                let tools_json = json!(arts.acc_tools);
                let segs_json = json!(arts.acc_segments);
                let fc_json = json!(arts.acc_changes);
                let _ = self.db.update_message(
                    &ctx.assistant_msg_id,
                    arts.acc_text,
                    arts.acc_thoughts,
                    &tools_json,
                    &segs_json,
                    arts.last_usage,
                    &fc_json,
                    "streaming",
                );
            }

            messages.push(json!({
                "role": "tool",
                "tool_call_id": tc_id,
                "content": tool_result,
            }));
        }

        {
            let done_bg_ids: Vec<String> = arts
                .bg_shell_states
                .keys()
                .filter(|id| {
                    self.shell_pool
                        .bg_status_snapshot(id)
                        .map(|(done, _, _)| done)
                        .unwrap_or(true)
                })
                .cloned()
                .collect();
            if !done_bg_ids.is_empty() {
                self.reconcile_bg_shell_ids(arts, &ctx.workspace, done_bg_ids)
                    .await;
            }
        }

        if !step_called_update_steps {
            let has_open = arts
                .steps
                .iter()
                .any(|s| matches!(s.status.as_str(), "in_progress" | "pending"));
            if has_open {
                *arts.steps_since_plan_update += 1;
                if let Some(reminder) =
                    format_plan_sync_reminder(arts.steps, *arts.steps_since_plan_update)
                {
                    if let Some(last_msg) = messages.last_mut() {
                        if last_msg["role"].as_str() == Some("tool") {
                            let existing = last_msg["content"].as_str().unwrap_or("");
                            last_msg["content"] = json!(format!("{existing}\n\n{reminder}"));
                            *arts.steps_since_plan_update = 0;
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_single_turn(
        self: &Arc<Self>,
        cid: &str,
        turn: &Arc<LiveTurn>,
        prompt: &str,
        force_compact: bool,
        model_override: Option<&str>,
        read_only: bool,
        subagent_role: &str,
        subagent_run_id: &str,
    ) {
        let _conv_lock = if subagent_run_id.is_empty() {
            Some(self.conv_lock(cid).lock_owned().await)
        } else {
            None
        };

        let Some(conv) = self.db.get_conversation(cid) else {
            turn.emit("error", json!({"error": "Conversation not found", "message": "Conversation not found"}))
                .await;
            return;
        };

        let workspace = if conv.workspace.trim().is_empty() {
            self.cfg.lock().await.default_workspace.clone()
        } else {
            PathBuf::from(&conv.workspace)
        };
        let workspace_str = workspace.to_string_lossy().into_owned();

        let allow_all = conv.allow_all_tools;
        let review_edits = conv.review_file_edits;
        let approval_mode = if read_only || allow_all {
            "yolo".to_string()
        } else {
            "standard".to_string()
        };
        let review_file_edits = !read_only && review_edits;
        turn.emit(
            "approval_mode",
            json!({
                "mode": approval_mode,
                "allow_all_tools": allow_all,
                "review_file_edits": review_edits,
            }),
        )
        .await;

        let selected_model = model_override
            .filter(|s| !s.is_empty())
            .unwrap_or(&conv.model);
        let upstream = self.resolve_upstream(selected_model).await;
        let display_model = clean_model_display_name(&upstream.model);
        let provider_label = if upstream.is_local_managed {
            "Local"
        } else {
            "Custom"
        };

        // Lazy-load managed llama.cpp when enabled (guarded against concurrent helper calls).
        if upstream.is_local_managed {
            let mut waited = 0;
            while self.helper_llm_inflight.load(Ordering::SeqCst) > 0 && waited < 40 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                waited += 1;
            }
            if self.helper_llm_inflight.load(Ordering::SeqCst) == 0 {
                let cfg_snap = self.cfg.lock().await.clone();
                if cfg_snap.engine.lazy_load {
                    turn.emit("thought", json!({"delta": "Waking local llama.cpp engine..."}))
                        .await;
                    if let Err(e) = self.engine.ensure_loaded().await {
                        let err = format!("Engine load failed: {e}");
                        if let Ok(m) = self.db.add_message(cid, "assistant", &err, "error") {
                            *lock_unpoison(&turn.assistant_msg_id) = m.id;
                        }
                        turn.emit("error", json!({"error": err, "message": err}))
                            .await;
                        return;
                    }
                }
            } else {
                tracing::info!(
                    "turn start: helper LLM call still in flight; skipping engine load probe to protect KV slot"
                );
            }
        }
        self.engine.touch_activity();

        if force_compact && subagent_run_id.is_empty() {
            turn.emit(
                "compaction",
                json!({"active": true, "mode": "manual", "detail": "Compacting conversation state…"}),
            )
            .await;
            self.perform_compaction(cid, &upstream).await;
            turn.emit("compaction", json!({"active": false, "mode": "manual"}))
                .await;
        }

        let initial_title = conv.title.trim().to_string();
        let allow_ai_title = initial_title.is_empty()
            || initial_title == "New Chat"
            || initial_title == "New Conversation"
            || initial_title.starts_with("Chat ");

        let mut user_msg_id = String::new();
        if !prompt.trim().is_empty() && subagent_run_id.is_empty() {
            let is_first_user_msg = !self
                .db
                .get_messages(cid)
                .iter()
                .any(|m| m.role == "user");
            if let Ok(um) = self.db.add_message(cid, "user", prompt, "done") {
                user_msg_id = um.id;
            }
            if allow_ai_title && is_first_user_msg {
                let first_part = prompt.split("[Attached").next().unwrap_or(prompt);
                let first_line = first_part
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or(prompt);
                let auto_title = clean_push_text(first_line, 56);
                if !auto_title.is_empty() {
                    let _ = self.db.update_conversation(
                        cid,
                        Some(&auto_title),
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
                    turn.emit("title", json!({"title": auto_title})).await;
                }
                self.schedule_conversation_title(cid);
            }
            let db = self.db.clone();
            tokio::task::spawn_blocking(move || {
                let removed = backups::sweep_backups(&db);
                if removed > 0 {
                    tracing::info!(removed, "pruned confirmed stale file backup sets");
                }
            });
        }

        let assistant_msg = match self.db.add_message(cid, "assistant", "", "streaming") {
            Ok(m) => m,
            Err(e) => {
                let err = e.to_string();
                turn.emit("error", json!({"error": err, "message": err}))
                    .await;
                return;
            }
        };
        let assistant_msg_id = assistant_msg.id.clone();
        *lock_unpoison(&turn.assistant_msg_id) = assistant_msg_id.clone();

        let mut acc_text = String::new();
        let mut acc_thoughts = String::new();
        let mut acc_tools: Vec<Value> = Vec::new();
        let mut acc_segments: Vec<Value> = Vec::new();
        let mut acc_changes: Vec<Value> = Vec::new();
        let mut steps: Vec<PlanStep> = Vec::new();
        let mut file_snapshots: HashMap<String, Option<String>> = HashMap::new();
        let mut edited_file_order: Vec<String> = Vec::new();
        let mut shared_files: Vec<Value> = Vec::new();

        {
            let persisted = self.db.plan_steps_get(cid);
            if !persisted.is_empty()
                && persisted
                    .iter()
                    .any(|s| !is_complete_step_status(s["status"].as_str().unwrap_or("")))
            {
                steps = persisted
                    .iter()
                    .map(|v| PlanStep {
                        title: v["title"].as_str().unwrap_or("").to_string(),
                        status: v["status"].as_str().unwrap_or("pending").to_string(),
                    })
                    .collect();
                let json_rows: Vec<Value> = steps.iter().map(step_to_json).collect();
                acc_segments.push(json!({"type": "steps", "steps": json_rows}));
                turn.emit("steps", json!({"steps": json_rows})).await;
            }
        }

        turn.emit(
            "start",
            json!({
                "message_id": assistant_msg_id,
                "assistant_message_id": assistant_msg_id,
                "user_message_id": user_msg_id,
                "conversation_id": cid,
                "gen": turn.gen,
                "model": display_model,
                "provider": provider_label,
                "prompt": prompt,
            }),
        )
        .await;

        let compaction_limit = self
            .db
            .get_setting("llm_connection")
            .and_then(|c| c["compaction_token_threshold"].as_i64())
            .filter(|t| *t >= 4_000)
            .unwrap_or(96_000) as usize;

        let system_prompt = self
            .build_turn_system_prompt_ex(&conv, &workspace, force_compact, read_only, subagent_role)
            .await;

        let allow_subagents = subagent_run_id.is_empty() && self.native_subagents_enabled();
        let orchestrator_only = allow_subagents && self.orchestrator_only_enabled();

        // v5.5.8 lazy tool loading ("Tools Tax" mitigation, port of
        // agy-local-web 26dfb39/ef70d51/873c0d2/45db153/919760b): discover
        // this conversation's MCP tools once per turn. When more than
        // MCP_DEFER_THRESHOLD tools are attached, advertise only a compact
        // catalog via the `mcp_search` gateway tool and load full schemas on
        // demand (see `activate_deferred_tools`). The catalog is decided once
        // per turn BEFORE any request is built so the split is KV-prefix safe.
        let selected_mcp_ids: Vec<String> = conv.mcp_servers.clone();
        let mcp_tools =
            crate::mcp::discover_enabled_mcp_tools(&self.db, &selected_mcp_ids).await;
        let mcp_map: HashMap<String, McpToolSpec> = mcp_tools
            .iter()
            .map(|t| (t.exposed_name.clone(), t.clone()))
            .collect();
        let deferred_threshold = self
            .db
            .get_setting("mcp_defer_threshold")
            .and_then(|v| v.as_i64())
            .filter(|t| *t >= 4)
            .unwrap_or(10) as usize;
        let mcp_defer_enabled = self
            .db
            .get_setting("mcp_defer_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let mut deferred_catalog: Vec<DeferredToolEntry> = if mcp_tools.len() > deferred_threshold
            && mcp_defer_enabled
            && subagent_run_id.is_empty()
        {
            // Subagent turns keep the full eager set: their tool surface is
            // small and short-lived; deferral would only add discovery latency.
            let all_names: Vec<String> = mcp_tools.iter().map(|t| t.exposed_name.clone()).collect();
            let (_eager, deferred) = partition_mcp_tools(&mcp_tools, &all_names);
            deferred
        } else {
            Vec::new()
        };
        let deferred_state: Arc<std::sync::Mutex<DeferredTurnState>> = Arc::new(
            std::sync::Mutex::new((std::mem::take(&mut deferred_catalog), Vec::new(), Vec::new())),
        );
        let tool_schemas = if !lock_unpoison(&deferred_state).0.is_empty() {
            // Build schemas with the eager MCP tools only, then append the
            // `mcp_search` gateway tool whose result carries the deferred catalog.
            let catalog_snapshot: Vec<String> = {
                let guard = lock_unpoison(&deferred_state);
                guard.0.iter().map(|d| d.exposed_name.clone()).collect()
            };
            let eager_mcp: Vec<McpToolSpec> = mcp_tools
                .iter()
                .filter(|t| !catalog_snapshot.contains(&t.exposed_name))
                .cloned()
                .collect();
            let mut tools = builtin_tool_schemas(
                read_only,
                allow_subagents,
                subagent_run_id.is_empty(),
                orchestrator_only,
                &eager_mcp,
            );
            tools.push(json!({
                "type": "function",
                "function": {
                    "name": MCP_SEARCH_TOOL_NAME,
                    "description": "Search the catalog of lazily-loaded MCP tools by keyword. Returns matching tool names and descriptions and activates their full schemas for the next step. MANDATORY CONTRACT: if you need an MCP capability (web, email, notes, domain integrations), search here FIRST before any other approach. If the tool exists in the results, call it BY ITS EXPOSED NAME — do not emulate it with run_command. If it does not exist after searching, revert to command-line tools.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {"type": "string", "description": "Keyword(s) describing the capability needed"}
                        },
                        "required": ["query"]
                    }
                }
            }));
            tools
        } else {
            builtin_tool_schemas(
                read_only,
                allow_subagents,
                subagent_run_id.is_empty(),
                orchestrator_only,
                &mcp_tools,
            )
        };

        let run_ctx = TurnRunCtx {
            cid,
            turn,
            workspace: workspace_str,
            approval_mode,
            review_file_edits,
            allow_outside_reads: conv.allow_outside_reads,
            read_only,
            allow_subagents,
            orchestrator_only,
            mcp_map,
            mcp_all: mcp_tools.clone(),
            deferred_state: deferred_state.clone(),
            prompt,
            assistant_msg_id: assistant_msg_id.clone(),
            subagent_run_id,
        };

        let mut messages =
            self.build_initial_turn_messages(&run_ctx, &system_prompt, &user_msg_id, compaction_limit);

        let reasoning_lvl = conv.reasoning_level.trim().to_ascii_lowercase();
        let mut last_usage = json!({});
        let mut total_prompt_tokens = 0i64;
        let mut total_completion_tokens = 0i64;
        let mut last_prompt_tokens = 0i64;
        let mut final_status = "done".to_string();
        let mut loop_error = String::new();
        let mut leaked_retries = 0u8;
        let mut length_retries = 0u8;
        let mut ctx_recoveries = 0u8;
        let mut auto_compactions = 0u8;
        let mut bg_wait_retries = 0u8;
        let mut holistic_retries = 0u8;
        let mut dangling_retries = 0u8;
        let completed_naturally;
        let mut last_step_text = String::new();
        let mut steps_since_plan_update = 0u32;
        let mut active_bg_cmds: HashMap<String, String> = HashMap::new();
        let mut bg_shell_states: HashMap<String, PreShellFileState> = HashMap::new();
        let mut meta_ctx = StreamStepMetaCtx {
            enabled: subagent_run_id.is_empty(),
            allow_ai_title,
            meta_from_llm: false,
        };

        let mut step_iter: u32 = 0;
        loop {
            step_iter += 1;
            if turn.cancelled.load(Ordering::SeqCst) {
                final_status = "cancelled".to_string();
                completed_naturally = true;
                break;
            }
            if turn.interrupted_for_queue.load(Ordering::SeqCst) {
                final_status = "done".to_string();
                completed_naturally = true;
                break;
            }
            self.engine.touch_activity();

            if (last_prompt_tokens as usize >= compaction_limit
                || estimate_messages_tokens(&messages) >= compaction_limit)
                && auto_compactions < 6
            {
                auto_compactions += 1;
                let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);
                self.compact_turn_messages(cid, turn, &upstream, &mut messages)
                    .await;
                last_prompt_tokens = 0;
                // v5.5.2: plan-recall backstop — keep the authoritative card pinned
                // in the compacted transcript so the model stays on the active step.
                let plan_steps: Vec<PlanStep> = self
                    .db
                    .plan_steps_get(cid)
                    .iter()
                    .map(|v| PlanStep {
                        title: v["title"].as_str().unwrap_or("").to_string(),
                        status: v["status"].as_str().unwrap_or("pending").to_string(),
                    })
                    .collect();
                if !plan_steps.is_empty() {
                    messages.push(json!({
                        "role": "user",
                        "content": format!(
                            "[PLAN RE-ANCHOR] Context was compacted. This is the authoritative persisted plan — work strictly in this row order and call `get_steps` if you need to confirm state:\n{}",
                            format_plan_status(&plan_steps)
                        ),
                    }));
                }
            }

            if turn.loop_notice_pending.swap(false, Ordering::SeqCst) {
                turn.loop_detector.lock().await.reset();
                tracing::info!(
                    cid = cid,
                    step = step_iter,
                    "injecting LOOP-RECOVERY notice after detected thinking loop"
                );
                messages.push(json!({"role": "user", "content": super::LOOP_RESTART_NOTICE}));
            }

            // v5.6.0 (port): re-derive the advertised tool set each step so
            // schemas activated on demand (after an `mcp_search` + call) are
            // included from the next request onward. No-op when nothing was
            // activated.
            let tool_schemas = {
                let ds = lock_unpoison(&run_ctx.deferred_state);
                if ds.2.is_empty() {
                    tool_schemas.clone()
                } else {
                    let mut tools = tool_schemas.clone();
                    tools.extend(ds.2.iter().cloned());
                    tools
                }
            };

            let step_out = self
                .stream_openai_step(
                    cid,
                    &upstream,
                    &messages,
                    &tool_schemas,
                    &reasoning_lvl,
                    turn,
                    &mut acc_text,
                    &mut meta_ctx,
                )
                .await;

            let mut step = match step_out {
                Ok(s) => s,
                Err(e) => {
                    let low_e = e.to_ascii_lowercase();
                    let is_ctx_err = low_e.contains("context")
                        || low_e.contains("too long")
                        || low_e.contains("exceed")
                        || low_e.contains("n_ctx")
                        || low_e.contains("maximum");
                    if is_ctx_err && ctx_recoveries < 4 {
                        ctx_recoveries += 1;
                        let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);
                        self.compact_turn_messages(cid, turn, &upstream, &mut messages)
                            .await;
                        last_prompt_tokens = 0;
                        continue;
                    }
                    final_status = "error".to_string();
                    loop_error = e;
                    completed_naturally = true;
                    break;
                }
            };

            if !step.thoughts.is_empty() {
                acc_thoughts.push_str(&step.thoughts);
            }
            if let Some(u) = &step.usage {
                last_usage = u.clone();
            }
            total_prompt_tokens += step.prompt_tokens;
            total_completion_tokens += step.completion_tokens;
            if step.prompt_tokens > 0 {
                last_prompt_tokens = step.prompt_tokens;
            }
            if step.prompt_tokens > 0 || step.completion_tokens > 0 {
                turn.total_tokens.store(
                    (total_prompt_tokens + total_completion_tokens).max(0) as u64,
                    Ordering::SeqCst,
                );
            }

            if turn.cancelled.load(Ordering::SeqCst) {
                final_status = "cancelled".to_string();
                completed_naturally = true;
                break;
            }
            if turn.interrupted_for_queue.load(Ordering::SeqCst)
                || step.finish_reason == "cancelled"
            {
                final_status = if turn.cancelled.load(Ordering::SeqCst) {
                    "cancelled".to_string()
                } else {
                    "done".to_string()
                };
                completed_naturally = true;
                last_step_text = step.text.clone();
                break;
            }

            if step.tool_calls.is_empty() && !step.text.is_empty() {
                let (clean_text, recovered_calls) = extract_leaked_tool_calls(&step.text);
                if !recovered_calls.is_empty() {
                    tracing::info!(
                        "Recovered {} leaked XML/JSON tool_call(s) on cid={}",
                        recovered_calls.len(),
                        cid
                    );
                    step.text = clean_text;
                    step.tool_calls = recovered_calls;
                    strip_leaked_tool_call_text(&mut acc_text);
                    *lock_unpoison(&turn.content) = acc_text.clone();
                    turn.emit("content_sync", json!({"content": acc_text})).await;
                }
            } else if !step.text.is_empty() {
                let low = step.text.to_ascii_lowercase();
                if low.contains("<tool_call>") && low.contains("</tool_call>") {
                    strip_complete_leaked_calls_text(&mut acc_text);
                    *lock_unpoison(&turn.content) = acc_text.clone();
                    turn.emit("content_sync", json!({"content": acc_text})).await;
                }
            }

            if step.tool_calls.is_empty() {
                if let Some(leaked) = detect_leaked_tool_call(&step.text) {
                    if leaked_retries < 3 {
                        leaked_retries += 1;
                        strip_leaked_tool_call_text(&mut acc_text);
                        *lock_unpoison(&turn.content) = acc_text.clone();
                        turn.emit("content_sync", json!({"content": acc_text})).await;
                        messages.push(json!({"role": "assistant", "content": step.text}));
                        messages.push(json!({
                            "role": "user",
                            "content": format!("System notice: Your tool call for `{leaked}` was truncated mid-stream or unclosed. Split large changes into smaller separate `{leaked}` calls (1-2 small Target/Replacement chunks per call) and re-issue natively.")
                        }));
                        continue;
                    }
                }
                if matches!(step.finish_reason.as_str(), "length" | "truncated") && length_retries < 2
                {
                    length_retries += 1;
                    messages.push(json!({"role": "assistant", "content": step.text}));
                    messages.push(json!({
                        "role": "user",
                        "content": "System notice: Your previous generation was cut short mid-response (`finish_reason=length`/stream truncation). Continue directly from where you stopped and finish any pending edits cleanly without repeating earlier text."
                    }));
                    continue;
                }

                active_bg_cmds.retain(|id, _| {
                    !self
                        .shell_pool
                        .bg_status_snapshot(id)
                        .map(|(done, _, _)| done)
                        .unwrap_or(true)
                });
                let done_bg_ids: Vec<String> = bg_shell_states
                    .keys()
                    .filter(|id| {
                        self.shell_pool
                            .bg_status_snapshot(id)
                            .map(|(done, _, _)| done)
                            .unwrap_or(true)
                    })
                    .cloned()
                    .collect();
                if !done_bg_ids.is_empty() {
                    let mut arts_recon = TurnArtifacts {
                        acc_text: &mut acc_text,
                        acc_thoughts: &mut acc_thoughts,
                        acc_tools: &mut acc_tools,
                        acc_segments: &mut acc_segments,
                        acc_changes: &mut acc_changes,
                        steps: &mut steps,
                        file_snapshots: &mut file_snapshots,
                        edited_file_order: &mut edited_file_order,
                        shared_files: &mut shared_files,
                        last_usage: &last_usage,
                        active_bg_cmds: &mut active_bg_cmds,
                        bg_shell_states: &mut bg_shell_states,
                        steps_since_plan_update: &mut steps_since_plan_update,
                    };
                    self.reconcile_bg_shell_ids(&mut arts_recon, &run_ctx.workspace, done_bg_ids)
                        .await;
                }
                if !active_bg_cmds.is_empty() && bg_wait_retries < 16 {
                    bg_wait_retries += 1;
                    match self.wait_active_bg_commands(turn, &mut active_bg_cmds).await {
                        None => {
                            final_status = "cancelled".to_string();
                            completed_naturally = true;
                            break;
                        }
                        Some(msg) if !msg.is_empty() => {
                            let finished_bg: Vec<String> = {
                                let keys: Vec<String> = bg_shell_states.keys().cloned().collect();
                                keys.into_iter()
                                    .filter(|id| !active_bg_cmds.contains_key(id))
                                    .collect()
                            };
                            if !finished_bg.is_empty() {
                                let mut arts_recon = TurnArtifacts {
                                    acc_text: &mut acc_text,
                                    acc_thoughts: &mut acc_thoughts,
                                    acc_tools: &mut acc_tools,
                                    acc_segments: &mut acc_segments,
                                    acc_changes: &mut acc_changes,
                                    steps: &mut steps,
                                    file_snapshots: &mut file_snapshots,
                                    edited_file_order: &mut edited_file_order,
                                    shared_files: &mut shared_files,
                                    last_usage: &last_usage,
                                    active_bg_cmds: &mut active_bg_cmds,
                                    bg_shell_states: &mut bg_shell_states,
                                    steps_since_plan_update: &mut steps_since_plan_update,
                                };
                                self.reconcile_bg_shell_ids(
                                    &mut arts_recon,
                                    &run_ctx.workspace,
                                    finished_bg,
                                )
                                .await;
                            }
                            messages.push(json!({"role": "assistant", "content": step.text}));
                            messages.push(json!({"role": "user", "content": msg}));
                            continue;
                        }
                        Some(_) => {}
                    }
                }

                if holistic_retries < 4 {
                    let incomplete_titles: Vec<String> = steps
                        .iter()
                        .filter(|s| matches!(s.status.as_str(), "in_progress" | "pending"))
                        .map(|s| s.title.clone())
                        .collect();
                    if !incomplete_titles.is_empty() {
                        holistic_retries += 1;
                        messages.push(json!({"role": "assistant", "content": step.text}));
                        messages.push(json!({
                            "role": "user",
                            "content": format!(
                                "System notice: You attempted to conclude while plan steps remain incomplete ({}). Stay silent in chat, invoke the next tool calls directly to complete and verify every remaining step, and mark steps `done` via `update_steps` before giving your final response.",
                                incomplete_titles.join(", ")
                            )
                        }));
                        continue;
                    }
                }

                let trimmed_text = step.text.trim_end();
                if dangling_retries < 2
                    && step_iter > 1
                    && trimmed_text.ends_with(':')
                    && !trimmed_text.ends_with("```")
                {
                    dangling_retries += 1;
                    messages.push(json!({"role": "assistant", "content": step.text}));
                    messages.push(json!({
                        "role": "user",
                        "content": "System notice: Your message stopped after introducing a next step (`...:` ) without invoking a tool call. Do not narrate in chat — invoke the next tool call silently now and save your chat reply for the final turn after all work is completed."
                    }));
                    continue;
                }

                if !step.text.is_empty() {
                    acc_segments.push(json!({"type": "text", "text": step.text}));
                }
                completed_naturally = true;
                last_step_text = step.text.clone();
                break;
            }

            if !step.text.is_empty() {
                acc_segments.push(json!({"type": "text", "text": step.text}));
            }
            let mut arts = TurnArtifacts {
                acc_text: &mut acc_text,
                acc_thoughts: &mut acc_thoughts,
                acc_tools: &mut acc_tools,
                acc_segments: &mut acc_segments,
                acc_changes: &mut acc_changes,
                steps: &mut steps,
                file_snapshots: &mut file_snapshots,
                edited_file_order: &mut edited_file_order,
                shared_files: &mut shared_files,
                last_usage: &last_usage,
                active_bg_cmds: &mut active_bg_cmds,
                bg_shell_states: &mut bg_shell_states,
                steps_since_plan_update: &mut steps_since_plan_update,
            };
            self.process_step_tool_calls(&run_ctx, &step, &mut messages, &mut arts)
                .await;
            self.engine.touch_activity();
        }

        if !completed_naturally && final_status == "done" {
            final_status = "error".to_string();
            loop_error = "Agent loop ended unexpectedly without completing the task.".to_string();
        }

        let remaining_done: Vec<String> = bg_shell_states
            .keys()
            .filter(|id| {
                self.shell_pool
                    .bg_status_snapshot(id)
                    .map(|(done, _, _)| done)
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if !remaining_done.is_empty() {
            let mut arts_final = TurnArtifacts {
                acc_text: &mut acc_text,
                acc_thoughts: &mut acc_thoughts,
                acc_tools: &mut acc_tools,
                acc_segments: &mut acc_segments,
                acc_changes: &mut acc_changes,
                steps: &mut steps,
                file_snapshots: &mut file_snapshots,
                edited_file_order: &mut edited_file_order,
                shared_files: &mut shared_files,
                last_usage: &last_usage,
                active_bg_cmds: &mut active_bg_cmds,
                bg_shell_states: &mut bg_shell_states,
                steps_since_plan_update: &mut steps_since_plan_update,
            };
            self.reconcile_bg_shell_ids(&mut arts_final, &run_ctx.workspace, remaining_done)
                .await;
        }
        {
            let mut arts_final = TurnArtifacts {
                acc_text: &mut acc_text,
                acc_thoughts: &mut acc_thoughts,
                acc_tools: &mut acc_tools,
                acc_segments: &mut acc_segments,
                acc_changes: &mut acc_changes,
                steps: &mut steps,
                file_snapshots: &mut file_snapshots,
                edited_file_order: &mut edited_file_order,
                shared_files: &mut shared_files,
                last_usage: &last_usage,
                active_bg_cmds: &mut active_bg_cmds,
                bg_shell_states: &mut bg_shell_states,
                steps_since_plan_update: &mut steps_since_plan_update,
            };
            self.refresh_turn_file_changes(&mut arts_final, &run_ctx.workspace);
        }

        if !loop_error.is_empty() && acc_text.trim().is_empty() {
            acc_text = format!("Error: {loop_error}");
            turn.emit("text", json!({"delta": acc_text})).await;
            acc_segments.push(json!({"type": "text", "text": acc_text}));
        }

        // Defense-in-depth scrub of any leaked [[CHAT_TITLE:...]] / [[PLAN:...]] tags in BOTH
        // `acc_text` and `"text"` entries inside `acc_segments`.
        if !acc_text.is_empty() && contains_leaked_meta_tag(&acc_text) {
            let cleaned = strip_chat_meta_tags(&acc_text);
            if cleaned != acc_text {
                acc_text = cleaned;
                turn.emit("content_sync", json!({"content": acc_text})).await;
            }
        }
        for seg in acc_segments.iter_mut() {
            if seg["type"].as_str() == Some("text") {
                if let Some(txt) = seg["text"].as_str() {
                    if contains_leaked_meta_tag(txt) {
                        seg["text"] = json!(strip_chat_meta_tags(txt));
                    }
                }
            }
        }
        *lock_unpoison(&turn.content) = acc_text.clone();

        if !steps.is_empty() {
            finalize_steps(&mut steps, final_status != "done");
            let json_rows: Vec<Value> = steps.iter().map(step_to_json).collect();
            let _ = self.db.plan_steps_set(cid, &json_rows);
            if let Some(seg) = acc_segments
                .iter_mut()
                .find(|s| s["type"].as_str() == Some("steps"))
            {
                *seg = json!({"type": "steps", "steps": json_rows});
            } else {
                acc_segments.push(json!({"type": "steps", "steps": json_rows}));
            }
            turn.emit("steps", json!({"steps": json_rows})).await;
        }

        let usage_obj = if last_usage.is_object() && last_usage != json!({}) {
            last_usage
        } else {
            json!({
                "prompt_tokens": total_prompt_tokens,
                "completion_tokens": total_completion_tokens,
                "total_tokens": total_prompt_tokens + total_completion_tokens,
            })
        };
        if subagent_run_id.is_empty() && !acc_changes.is_empty() {
            let fc = acc_changes.clone();
            let ta: i64 = fc.iter().filter_map(|f| f["added"].as_i64()).sum();
            let tr: i64 = fc.iter().filter_map(|f| f["removed"].as_i64()).sum();
            let prompt_snip = truncate_chars(prompt, 140);
            let fc_seg = json!({
                "type": "file_changes",
                "files": fc,
                "file_changes": fc,
                "total_added": ta,
                "total_removed": tr,
                "prompt": prompt_snip,
            });
            if let Some(seg) = acc_segments
                .iter_mut()
                .find(|s| s["type"].as_str() == Some("file_changes"))
            {
                *seg = fc_seg;
            } else {
                acc_segments.push(fc_seg);
            }
            turn.emit(
                "file_changes",
                json!({
                    "files": acc_changes,
                    "file_changes": acc_changes,
                    "total_added": ta,
                    "total_removed": tr,
                    "prompt": prompt_snip,
                }),
            )
            .await;
        }
        let changes_json = json!(acc_changes);
        let tools_json = json!(acc_tools);
        let segs_json = json!(acc_segments);
        let _ = self.db.update_message(
            &assistant_msg_id,
            &acc_text,
            &acc_thoughts,
            &tools_json,
            &segs_json,
            &usage_obj,
            &changes_json,
            &final_status,
        );

        let interrupted_for_queue = turn.interrupted_for_queue.load(Ordering::SeqCst);
        if subagent_run_id.is_empty() && final_status == "done" {
            let reply_for_transcript = {
                let raw = if !last_step_text.trim().is_empty() {
                    last_step_text.as_str()
                } else {
                    acc_text.as_str()
                };
                if contains_leaked_meta_tag(raw) {
                    strip_chat_meta_tags(raw)
                } else {
                    raw.to_string()
                }
            };
            let trimmed_reply = reply_for_transcript.trim();
            if !trimmed_reply.is_empty() {
                let last_is_same = messages
                    .last()
                    .filter(|m| {
                        m["role"].as_str() == Some("assistant") && m.get("tool_calls").is_none()
                    })
                    .and_then(|m| m["content"].as_str())
                    .map(|c| c.trim() == trimmed_reply)
                    .unwrap_or(false);
                if !last_is_same {
                    messages.push(json!({"role": "assistant", "content": reply_for_transcript}));
                }
            }
            self.save_live_transcript_hygiene(cid, &messages);

            // v5.5.8 (port): post-turn reflection — best-effort one-shot LLM call
            // curating a durable lesson from the turn's actual tool trajectory.
            // Runs as a SEPARATE short request so it cannot touch the
            // conversation KV prefix; gated by `agent_reflection_enabled`
            // (default OFF).
            if super::context_hygiene::reflection_enabled(self) && !acc_text.trim().is_empty() {
                let trajectory =
                    super::context_hygiene::build_turn_trajectory_digest(&messages, &acc_text);
                let reflection_upstream = upstream.clone();
                let this = self.clone();
                let cid_r = cid.to_string();
                tokio::spawn(async move {
                    let prompt = super::context_hygiene::build_reflection_prompt(&trajectory);
                    if let Some(reply) = this
                        .one_shot_completion(&reflection_upstream, &prompt, 256)
                        .await
                    {
                        if let Some(lesson) =
                            super::context_hygiene::parse_reflection_reply(&reply)
                        {
                            super::context_hygiene::store_reflection_note(&this, &cid_r, &lesson);
                        }
                    }
                });
            }

            if !acc_text.trim().is_empty()
                && !interrupted_for_queue
                && !self.has_queued_prompt(cid).await
            {
                let needs_summary = self
                    .db
                    .get_conversation(cid)
                    .map(|c| c.summary.trim().is_empty())
                    .unwrap_or(false);
                if needs_summary {
                    // The bookkeeping request MUST advertise the exact tool set
                    // of the last streamed step (base + on-demand-activated
                    // deferred schemas). Tools render ahead of the messages in the
                    // prompt, so any difference invalidates the whole KV prefix
                    // (0 tokens reused).
                    let push_tool_schemas = {
                        let ds = lock_unpoison(&run_ctx.deferred_state);
                        let mut tools = tool_schemas.clone();
                        tools.extend(ds.2.iter().cloned());
                        tools
                    };
                    let _ = self
                        .refresh_conversation_summary_locked(
                            cid,
                            Some(&messages),
                            &push_tool_schemas,
                            &reasoning_lvl,
                            true,
                        )
                        .await;
                }
            }
        }

        let stop_reason = if interrupted_for_queue {
            "steered"
        } else {
            "end_turn"
        };
        match final_status.as_str() {
            "cancelled" => {
                turn.emit(
                    "cancelled",
                    json!({
                        "status": "cancelled",
                        "message_id": assistant_msg_id,
                        "assistant_message_id": assistant_msg_id,
                    }),
                )
                .await;
            }
            "error" => {
                let err_msg = if loop_error.is_empty() {
                    "Unknown error"
                } else {
                    &loop_error
                };
                turn.emit(
                    "error",
                    json!({
                        "status": "error",
                        "error": err_msg,
                        "message": err_msg,
                        "message_id": assistant_msg_id,
                        "assistant_message_id": assistant_msg_id,
                    }),
                )
                .await;
            }
            _ => {
                let steps_json: Vec<Value> = steps.iter().map(step_to_json).collect();
                turn.emit(
                    "done",
                    json!({
                        "status": "done",
                        "stop_reason": stop_reason,
                        "message_id": assistant_msg_id,
                        "assistant_message_id": assistant_msg_id,
                        "content": acc_text,
                        "usage": usage_obj,
                        "steps": steps_json,
                        "file_changes": changes_json,
                    }),
                )
                .await;
            }
        }
    }

    pub async fn auto_resume_interrupted(self: &Arc<Self>) {
        let report = self.db.recover_orphaned_state_detailed();
        if !report.settled_plans.is_empty() {
            tracing::info!(
                count = report.settled_plans.len(),
                "settled orphaned in-progress plan cards on startup"
            );
        }
        let enabled = self
            .db
            .get_setting("auto_resume")
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| self.cfg.try_lock().map(|c| c.auto_resume).unwrap_or(true));
        if !enabled {
            return;
        }
        for cid in report.interrupted_cids {
            let _ = self
                .start_or_queue(
                    &cid,
                    "Continue from the previous interrupted response where you left off.",
                    false,
                )
                .await;
        }
    }
}
