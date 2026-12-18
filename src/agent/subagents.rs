//! Autonomous subagent lifecycle, batch orchestration, queued-slot arbitration, steering, and cancellation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::live_turn::LiveTurn;
use super::AgentRuntime;

/// RAII concurrency slot guard for `AgentRuntime::subagent_running_count`.
struct SubagentSlotGuard {
    mgr: Arc<AgentRuntime>,
}

impl Drop for SubagentSlotGuard {
    fn drop(&mut self) {
        self.mgr.subagent_running_count.fetch_sub(1, Ordering::SeqCst);
        self.mgr.subagent_slot_notify.notify_waiters();
    }
}

impl AgentRuntime {
    pub fn subagents_enabled(&self) -> bool {
        self.db
            .get_setting("subagents_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    pub fn native_subagents_enabled(&self) -> bool {
        if self.subagents_max_parallel() == 0 {
            return false;
        }
        self.db
            .get_setting("native_subagents_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn orchestrator_only_enabled(&self) -> bool {
        self.db
            .get_setting("subagents_orchestrator_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// v2.6.0: toggle for injecting the `<mandatory_notes>` block into every
    /// system prompt (default ON). Low-spec llama.cpp devices disable it to
    /// shrink the shared static prefix so the golden prefill bakes/restores
    /// faster (see build_system_prompt + llama_slots.rs).
    pub fn mandatory_notes_enabled(&self) -> bool {
        self.db
            .get_setting(super::prompt::MANDATORY_NOTES_SETTING_KEY)
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    pub fn subagents_max_parallel(&self) -> usize {
        self.db
            .get_setting("subagents_max_parallel")
            .and_then(|v| v.as_i64())
            .unwrap_or(2)
            .clamp(0, 8) as usize
    }

    pub async fn launch_subagent(
        self: &Arc<Self>,
        parent_cid: &str,
        title: &str,
        role: &str,
        prompt: &str,
        batch_id: &str,
    ) -> Result<Value> {
        self.launch_subagent_full(parent_cid, prompt, title, batch_id, role, "", "", false)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn launch_subagent_full(
        self: &Arc<Self>,
        parent_cid: &str,
        prompt: &str,
        title: &str,
        batch_id: &str,
        role: &str,
        model: &str,
        workspace: &str,
        read_only: bool,
    ) -> std::result::Result<Value, String> {
        if self.subagents_max_parallel() == 0
            || (!self.subagents_enabled() && !self.native_subagents_enabled())
        {
            return Err("Subagents are disabled in settings".to_string());
        }
        let parent = self
            .db
            .get_conversation(parent_cid)
            .ok_or_else(|| "Parent conversation not found".to_string())?;
        let default_ws = self
            .cfg
            .lock()
            .await
            .default_workspace
            .to_string_lossy()
            .into_owned();
        let parent_ws = if parent.workspace.trim().is_empty() {
            default_ws
        } else {
            parent.workspace.clone()
        };
        let ws = if !workspace.trim().is_empty() {
            if !parent.allow_outside_reads {
                crate::tools::resolve_workspace_path(
                    workspace.trim(),
                    &parent_ws,
                    false,
                    false,
                    None,
                )
                .map(|p| p.display().to_string())?
            } else {
                workspace.trim().to_string()
            }
        } else {
            parent_ws
        };
        let eff_title = if !title.trim().is_empty() {
            title.trim().to_string()
        } else if !role.trim().is_empty() {
            role.trim().to_string()
        } else {
            truncate_chars(prompt, 48)
        };
        let child_model = if !model.is_empty() {
            model
        } else {
            parent.model.as_str()
        };
        let child_conv = self
            .db
            .create_conversation_full(
                &format!("[Subagent] {eff_title}"),
                &ws,
                &parent.backend,
                &parent.proxy_mode,
                child_model,
                &parent.persona_id,
                &parent.reasoning_level,
                true,
                true,
                parent.allow_outside_reads,
                false,
                &parent.mcp_servers,
            )
            .map_err(|e| e.to_string())?;
        let child_cid = child_conv.id.clone();
        let run = self
            .db
            .subagent_run_create_full(
                parent_cid,
                &eff_title,
                prompt,
                &child_cid,
                batch_id,
                role,
                model,
                &ws,
                "subagent",
            )
            .map_err(|e| e.to_string())?;
        let rid = run["id"].as_str().unwrap_or("").to_string();
        self.db.subagent_run_set_read_only(&rid, read_only);
        let run = self.db.subagent_run_get(&rid).unwrap_or(run);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        lock_unpoison(&self.subagent_cancels)
            .insert(rid.clone(), (cancel_flag.clone(), notify.clone()));

        self.emit_live_event_if_open(parent_cid, "subagent_update", json!({"run": run}))
            .await;

        self.spawn_subagent_worker(
            rid.clone(),
            parent_cid.to_string(),
            child_cid,
            prompt.to_string(),
            role.to_string(),
            model.to_string(),
            read_only,
            cancel_flag,
            notify,
        );

        Ok(self.db.subagent_run_get(&rid).unwrap_or_else(|| json!({"id": rid})))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_subagent_worker(
        self: &Arc<Self>,
        rid: String,
        parent_cid: String,
        child_cid: String,
        prompt: String,
        role: String,
        model: String,
        read_only: bool,
        cancel_flag: Arc<AtomicBool>,
        notify: Arc<Notify>,
    ) {
        let this = self.clone();
        let rid_c = rid.clone();
        let handle = tokio::spawn(async move {
            this.run_subagent_task(
                rid_c,
                parent_cid,
                child_cid,
                prompt,
                role,
                model,
                read_only,
                cancel_flag,
                notify,
            )
            .await;
        });
        lock_unpoison(&self.subagent_tasks).insert(rid, handle);
    }

    async fn emit_subagent_update_to_parent(&self, parent_cid: &str, rid: &str) {
        if let Some(run) = self.db.subagent_run_get(rid) {
            self.emit_live_event_if_open(parent_cid, "subagent_update", json!({"run": run}))
                .await;
        }
    }

    pub(super) async fn update_subagent_stage(&self, rid: &str, stage: &str) {
        if rid.is_empty() || stage.is_empty() {
            return;
        }
        if let Some(run) = self
            .db
            .subagent_run_update(rid, None, None, None, Some(stage), None)
        {
            if let Some(parent_cid) = run["parent_conversation_id"].as_str() {
                if !parent_cid.is_empty() {
                    self.emit_live_event_if_open(
                        parent_cid,
                        "subagent_update",
                        json!({"run": run}),
                    )
                    .await;
                }
            }
        }
    }

    async fn acquire_subagent_slot(
        self: &Arc<Self>,
        rid: &str,
        parent_cid: &str,
        effective_limit: usize,
        cancel_flag: &AtomicBool,
        cancel_notify: &Notify,
    ) -> Option<SubagentSlotGuard> {
        let limit = effective_limit.max(1);
        let mut marked_queued = false;
        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                return None;
            }
            let notified = self.subagent_slot_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let cur = self.subagent_running_count.load(Ordering::SeqCst);
            if cur < limit {
                if self
                    .subagent_running_count
                    .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return Some(SubagentSlotGuard { mgr: self.clone() });
                }
                continue;
            }
            if !marked_queued {
                marked_queued = true;
                self.db.subagent_run_update(
                    rid,
                    Some("queued"),
                    None,
                    None,
                    Some("Waiting for parallel worker slot…"),
                    None,
                );
                self.emit_subagent_update_to_parent(parent_cid, rid).await;
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = cancel_notify.notified() => {
                    if cancel_flag.load(Ordering::SeqCst) {
                        return None;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_subagent_task(
        self: Arc<Self>,
        rid: String,
        parent_cid: String,
        child_cid: String,
        prompt: String,
        role: String,
        model: String,
        read_only: bool,
        cancel_flag: Arc<AtomicBool>,
        notify: Arc<Notify>,
    ) {
        struct SubagentCleanupGuard {
            mgr: Arc<AgentRuntime>,
            rid: String,
            child_cid: String,
            inserted_turns: Vec<Arc<LiveTurn>>,
            relay: Option<tokio::task::JoinHandle<()>>,
        }
        impl Drop for SubagentCleanupGuard {
            fn drop(&mut self) {
                if let Some(r) = self.relay.take() {
                    r.abort();
                }
                lock_unpoison(&self.mgr.held_subagent_locks).remove(&self.rid);
                lock_unpoison(&self.mgr.subagent_tasks).remove(&self.rid);
                lock_unpoison(&self.mgr.subagent_cancels).remove(&self.rid);
                if !self.inserted_turns.is_empty() {
                    let mgr = self.mgr.clone();
                    let cid = self.child_cid.clone();
                    let tracked = std::mem::take(&mut self.inserted_turns);
                    tokio::spawn(async move {
                        let mut turns = mgr.active_turns.lock().await;
                        if let Some(cur) = turns.get(&cid) {
                            if tracked.iter().any(|t| Arc::ptr_eq(cur, t)) {
                                turns.remove(&cid);
                            }
                        }
                        mgr.queues.lock().await.remove(&cid);
                    });
                }
            }
        }

        let mut cleanup = SubagentCleanupGuard {
            mgr: self.clone(),
            rid: rid.clone(),
            child_cid: child_cid.clone(),
            inserted_turns: Vec::new(),
            relay: None,
        };

        if cancel_flag.load(Ordering::SeqCst) {
            self.finish_cancelled_subagent(&rid, &parent_cid).await;
            return;
        }

        let upstream = self.resolve_upstream(&model).await;
        let single_slot = if upstream.is_local_managed {
            let cfg_parallel = self.cfg.lock().await.engine.parallel.max(1) as usize;
            let live_slots = self
                .engine
                .probe_live_slot_count()
                .await
                .unwrap_or(cfg_parallel);
            live_slots <= 1
        } else {
            false
        };

        let effective_limit = if single_slot {
            1
        } else {
            self.subagents_max_parallel().max(1)
        };

        let Some(_concurrency_guard) = self
            .acquire_subagent_slot(&rid, &parent_cid, effective_limit, &cancel_flag, &notify)
            .await
        else {
            self.finish_cancelled_subagent(&rid, &parent_cid).await;
            return;
        };

        let _slot_guard = if single_slot {
            lock_unpoison(&self.held_subagent_locks).insert(rid.clone());
            let lock_fut = self.single_slot_subagent_lock.lock();
            tokio::select! {
                guard = lock_fut => Some(guard),
                _ = notify.notified() => {
                    if cancel_flag.load(Ordering::SeqCst) {
                        self.finish_cancelled_subagent(&rid, &parent_cid).await;
                        return;
                    }
                    Some(self.single_slot_subagent_lock.lock().await)
                }
            }
        } else {
            None
        };

        if cancel_flag.load(Ordering::SeqCst) {
            self.finish_cancelled_subagent(&rid, &parent_cid).await;
            return;
        }

        self.db
            .subagent_run_update(&rid, Some("running"), None, None, Some("running"), None);
        self.emit_subagent_update_to_parent(&parent_cid, &rid).await;

        let mut cur_prompt = prompt;
        let mut final_err = String::new();
        let mut total_tokens = 0u64;

        let (final_cancelled, out_text) = loop {
            let gen = self.gen_counter.fetch_add(1, Ordering::SeqCst);
            let turn = Arc::new(LiveTurn::new(gen));
            self.active_turns
                .lock()
                .await
                .insert(child_cid.clone(), turn.clone());
            cleanup.inserted_turns.push(turn.clone());

            let turn_for_relay = turn.clone();
            let flag_for_relay = cancel_flag.clone();
            let notify_c = notify.clone();
            if let Some(old_relay) = cleanup.relay.take() {
                old_relay.abort();
            }
            cleanup.relay = Some(tokio::spawn(async move {
                loop {
                    if flag_for_relay.load(Ordering::SeqCst) {
                        turn_for_relay.cancel();
                        break;
                    }
                    notify_c.notified().await;
                }
            }));

            Box::pin(self.execute_single_turn(
                &child_cid,
                &turn,
                &cur_prompt,
                false,
                if model.is_empty() { None } else { Some(model.as_str()) },
                read_only,
                &role,
                &rid,
            ))
            .await;

            turn.finished.store(true, Ordering::SeqCst);
            if let Some(r) = cleanup.relay.take() {
                r.abort();
            }

            let turn_cancelled = turn.cancelled.load(Ordering::SeqCst);
            let turn_out = lock_unpoison(&turn.content).clone();
            let turn_toks = turn.total_tokens.load(Ordering::SeqCst);
            let assist_id = lock_unpoison(&turn.assistant_msg_id).clone();
            total_tokens = total_tokens.saturating_add(turn_toks);
            let cancelled_now = turn_cancelled || cancel_flag.load(Ordering::SeqCst);

            let msg_status = if !assist_id.is_empty() {
                self.db
                    .get_message(&assist_id)
                    .map(|m| m.status)
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if msg_status == "error" {
                final_err = turn_out.clone();
                break (cancelled_now, turn_out);
            }
            if cancelled_now {
                break (true, turn_out);
            }
            let next_steer = {
                let mut qs = self.queues.lock().await;
                let item = qs.get_mut(&child_cid).and_then(|q| q.pop_front());
                if qs.get(&child_cid).map(|q| q.is_empty()).unwrap_or(false) {
                    qs.remove(&child_cid);
                }
                item
            };
            if let Some(next_q) = next_steer {
                cur_prompt = next_q.prompt;
            } else {
                break (false, turn_out);
            }
        };

        let status = if final_cancelled {
            "cancelled"
        } else if !final_err.is_empty() {
            "error"
        } else {
            "done"
        };

        // v5.5.0 (port of agy-local-web 6e3efd5): surface subagent file edits on the
        // parent conversation's live file-change tracking so worker edits appear in
        // the parent UI diff view.
        let (child_snaps, child_order) = {
            let mut snaps = std::collections::HashMap::new();
            let mut order = Vec::new();
            for t in &cleanup.inserted_turns {
                let order_snap = lock_unpoison(&t.edited_file_order).clone();
                let snaps_snap = lock_unpoison(&t.file_snapshots).clone();
                for p in &order_snap {
                    if !snaps.contains_key(p) {
                        if let Some(s) = snaps_snap.get(p) {
                            snaps.insert(p.clone(), s.clone());
                            order.push(p.clone());
                        }
                    }
                }
                for (p, s) in &snaps_snap {
                    if !snaps.contains_key(p) {
                        snaps.insert(p.clone(), s.clone());
                        order.push(p.clone());
                    }
                }
            }
            (snaps, order)
        };
        if !child_snaps.is_empty() {
            self.merge_subagent_file_changes(&parent_cid, child_snaps, child_order)
                .await;
        }

        self.db.subagent_run_update(
            &rid,
            Some(status),
            if status == "done" { Some(&out_text) } else { None },
            if status == "error" {
                Some(&final_err)
            } else if status == "cancelled" {
                Some("Cancelled by user")
            } else {
                None
            },
            Some(status),
            if total_tokens > 0 { Some(total_tokens) } else { None },
        );

        self.emit_subagent_update_to_parent(&parent_cid, &rid).await;
    }

    async fn finish_cancelled_subagent(&self, rid: &str, parent_cid: &str) {
        self.db.subagent_run_update(
            rid,
            Some("cancelled"),
            None,
            Some("Cancelled by user"),
            Some("cancelled"),
            None,
        );
        lock_unpoison(&self.held_subagent_locks).remove(rid);
        lock_unpoison(&self.subagent_tasks).remove(rid);
        lock_unpoison(&self.subagent_cancels).remove(rid);
        self.emit_subagent_update_to_parent(parent_cid, rid).await;
    }

    pub async fn launch_subagent_batch(
        self: &Arc<Self>,
        parent_cid: &str,
        items: &[Value],
        _max_parallel: usize,
    ) -> std::result::Result<Value, String> {
        if self.subagents_max_parallel() == 0
            || (!self.subagents_enabled() && !self.native_subagents_enabled())
        {
            return Err("Subagents are disabled in settings".to_string());
        }
        let batch_id = Uuid::new_v4().simple().to_string()[..12].to_string();
        let mut runs = Vec::new();
        for item in items {
            let prompt = item["prompt"].as_str().unwrap_or("").trim();
            if prompt.is_empty() {
                continue;
            }
            let r = self
                .launch_subagent_full(
                    parent_cid,
                    prompt,
                    item["title"].as_str().unwrap_or(""),
                    &batch_id,
                    item["role"].as_str().unwrap_or(""),
                    item["model"].as_str().unwrap_or(""),
                    item["workspace"].as_str().unwrap_or(""),
                    item["read_only"].as_bool().unwrap_or(false),
                )
                .await?;
            runs.push(r);
        }
        Ok(json!({
            "batch_id": batch_id,
            "runs": runs,
            "stats": self.db.subagent_batch_stats(&batch_id),
        }))
    }

    pub async fn cancel_subagent(&self, rid: &str) -> bool {
        if let Some((flag, n)) = lock_unpoison(&self.subagent_cancels).get(rid).cloned() {
            flag.store(true, Ordering::SeqCst);
            n.notify_waiters();
        }
        if let Some(run) = self.db.subagent_run_get(rid) {
            let parent_cid = run["parent_conversation_id"]
                .as_str()
                .unwrap_or("")
                .to_string();
            if let Some(cid) = run["child_conversation_id"].as_str() {
                self.cancel_turn(cid).await;
            }
            self.db.subagent_run_update(
                rid,
                Some("cancelled"),
                None,
                Some("Cancelled by user"),
                Some("cancelled"),
                None,
            );
            if !parent_cid.is_empty() {
                self.emit_subagent_update_to_parent(&parent_cid, rid).await;
            }
            return true;
        }
        false
    }

    pub async fn steer_subagent(
        self: &Arc<Self>,
        rid: &str,
        text: &str,
    ) -> std::result::Result<Value, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("Steering text is required".to_string());
        }
        let run = self
            .db
            .subagent_run_get(rid)
            .ok_or_else(|| "Subagent run not found".to_string())?;
        let cid = run["child_conversation_id"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if cid.is_empty() {
            return Err("Subagent has no conversation".to_string());
        }
        let updated_run = self
            .db
            .subagent_run_add_message(rid, "user", trimmed)
            .unwrap_or(run);
        let messages = self.db.subagent_run_messages(rid);
        let (_, queued) = self
            .start_or_queue(&cid, trimmed, false)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "ok": true,
            "queued": queued,
            "run": updated_run,
            "messages": messages,
        }))
    }

    pub async fn retry_subagent(self: &Arc<Self>, rid: &str) -> std::result::Result<Value, String> {
        let run = self
            .db
            .subagent_run_get(rid)
            .ok_or_else(|| "Subagent run not found".to_string())?;
        if run["status"].as_str() == Some("running") {
            return Err("Subagent is still running".to_string());
        }
        self.launch_subagent_full(
            run["parent_conversation_id"].as_str().unwrap_or(""),
            run["prompt"].as_str().unwrap_or(""),
            run["title"].as_str().unwrap_or(""),
            run["batch_id"].as_str().unwrap_or(""),
            run["role"].as_str().unwrap_or(""),
            run["model"].as_str().unwrap_or(""),
            run["workspace"].as_str().unwrap_or(""),
            run["read_only"].as_bool().unwrap_or(false),
        )
        .await
    }

    pub async fn cancel_batch(&self, batch_id: &str) -> usize {
        let runs = self.db.subagent_runs_list(None, 200, batch_id);
        let mut count = 0;
        for r in runs {
            if matches!(r["status"].as_str(), Some("queued" | "running")) {
                if let Some(id) = r["id"].as_str() {
                    if self.cancel_subagent(id).await {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    pub async fn retry_failed_batch(self: &Arc<Self>, batch_id: &str) -> Vec<Value> {
        let runs = self.db.subagent_runs_list(None, 200, batch_id);
        let mut launched = Vec::new();
        for r in runs {
            if matches!(r["status"].as_str(), Some("error" | "cancelled")) {
                if let Some(id) = r["id"].as_str() {
                    if let Ok(new_run) = self.retry_subagent(id).await {
                        launched.push(new_run);
                    }
                }
            }
        }
        launched
    }
}
