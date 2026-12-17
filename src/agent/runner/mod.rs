//! Conversation turn lifecycle: queueing, start/cancel/subscribe, approvals and
//! interactive questions gating, startup auto-resume, plus the shared per-turn
//! context types (`TurnRunCtx`, `TurnArtifacts`) used by the `tools_exec` and
//! `turn_loop` submodules.

mod tools_exec;
mod turn_loop;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::mcp::McpToolSpec;
use crate::tools::{
    format_ask_user_answer_result, parse_ask_user_args, PlanStep, PreShellFileState,
};
use crate::util::{lock_unpoison, now_ts};

use super::live_turn::{LiveTurn, PendingApproval, PendingQuestion, QueuedPrompt, SseFrame};
use super::prompt::COMPACT_MARKER;
use super::AgentRuntime;

const MAX_CONV_LOCKS: usize = 512;
const MAX_LIVE_TRANSCRIPTS: usize = 128;
pub(super) const MAX_TERM_LRU: usize = 256;

/// Per-turn immutable-ish execution context shared by the step loop and every
/// tool dispatch inside it.
pub(super) struct TurnRunCtx<'a> {
    pub(super) cid: &'a str,
    pub(super) turn: &'a Arc<LiveTurn>,
    pub(super) workspace: String,
    pub(super) approval_mode: String,
    pub(super) review_file_edits: bool,
    pub(super) allow_outside_reads: bool,
    pub(super) read_only: bool,
    pub(super) allow_subagents: bool,
    pub(super) orchestrator_only: bool,
    /// Discovered MCP tool specs for this turn, keyed by exposed name.
    pub(super) mcp_map: HashMap<String, McpToolSpec>,
    pub(super) prompt: &'a str,
    pub(super) assistant_msg_id: String,
    pub(super) subagent_run_id: &'a str,
}

/// Mutable accumulators threaded through the step loop: streamed text/thoughts,
/// tool entries, SSE segments, file-change diffs, plan steps, and background
/// shell tracking.
pub(super) struct TurnArtifacts<'a> {
    pub(super) acc_text: &'a mut String,
    pub(super) acc_thoughts: &'a mut String,
    pub(super) acc_tools: &'a mut Vec<Value>,
    pub(super) acc_segments: &'a mut Vec<Value>,
    pub(super) acc_changes: &'a mut Vec<Value>,
    pub(super) steps: &'a mut Vec<PlanStep>,
    pub(super) file_snapshots: &'a mut HashMap<String, Option<String>>,
    pub(super) edited_file_order: &'a mut Vec<String>,
    pub(super) shared_files: &'a mut Vec<Value>,
    pub(super) last_usage: &'a Value,
    pub(super) active_bg_cmds: &'a mut HashMap<String, String>,
    pub(super) bg_shell_states: &'a mut HashMap<String, PreShellFileState>,
    pub(super) steps_since_plan_update: &'a mut u32,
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

    pub(super) async fn has_queued_prompt(&self, cid: &str) -> bool {
        let q = self.queues.lock().await;
        q.get(cid).map(|dq| !dq.is_empty()).unwrap_or(false)
    }

    pub async fn cancel_turn(&self, cid: &str) -> bool {
        self.queues.lock().await.remove(cid);
        let cancelled = {
            let map = self.active_turns.lock().await;
            match map.get(cid) {
                Some(turn) if !turn.finished.load(Ordering::SeqCst) => {
                    let turn_id = turn.turn_id.clone();
                    turn.cancel();
                    // v5.8.1 (port): kill any background command this turn is
                    // stuck waiting on (long WaitMsBeforeAsync) so the turn
                    // actually stops instead of running to the shell deadline.
                    let killed = self.shell_pool.terminate_turn_bg(&turn_id);
                    if killed > 0 {
                        tracing::info!(cid = cid, turn_id = %turn_id, killed, "cancel terminated turn background command(s)");
                    }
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

    pub(super) async fn request_approval(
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

    pub(super) async fn request_user_question(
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
                } else {
                    // v5.8.1 (port): the turn is blocked inside a run_command
                    // synchronous wait (e.g. a long `WaitMsBeforeAsync` poll).
                    // Terminate its background child processes immediately so
                    // the blocked tool call returns and the queued prompt is
                    // acted on, rather than waiting out the shell deadline.
                    let turn_id = existing.turn_id.clone();
                    let killed = self.shell_pool.terminate_turn_bg(&turn_id);
                    if killed > 0 {
                        tracing::info!(
                            cid = cid,
                            turn_id = %turn_id,
                            killed,
                            "queue-steer terminated turn background command(s)"
                        );
                    }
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

impl AgentRuntime {
    /// Single queued turn execution entry point (kept private to this module).
    async fn run_turn_loop(
        self: Arc<Self>,
        cid: String,
        prompt: String,
        force_compact: bool,
        turn: Arc<LiveTurn>,
    ) {
        self.execute_single_turn(&cid, &turn, &prompt, force_compact, None, false, "", "")
            .await;
    }
}