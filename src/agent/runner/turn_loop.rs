//! The agent step loop and single-turn orchestration: streaming tool-loop
//! execution, compaction recovery, leaked-tool-call repair, background-command
//! waits, plan enforcement nudges, SSE lifecycle events, and post-turn
//! bookkeeping (transcript hygiene, reflection, summaries).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::backups;
use crate::engine::clean_model_display_name;
use crate::agent::context_hygiene;
use crate::agent::{AgentRuntime, HelperLlmGuard, LOOP_RESTART_NOTICE};
use crate::tools::{
    builtin_tool_schemas, detect_leaked_tool_call, extract_leaked_tool_calls, finalize_steps,
    format_plan_status, is_complete_step_status, partition_mcp_tools, step_to_json,
    truncate_chars, PlanStep, PreShellFileState,
};
use crate::util::lock_unpoison;

use super::{TurnArtifacts, TurnRunCtx};
use crate::agent::live_turn::LiveTurn;
use crate::agent::llm::StreamStepMetaCtx;
use crate::agent::prompt::INITIAL_REQUEST_MARKER;
use crate::agent::sanitize::{
    clean_push_text, contains_leaked_meta_tag, strip_chat_meta_tags,
    strip_complete_leaked_calls_text, strip_leaked_tool_call_text,
};
use crate::agent::transcript::{
    build_resume_history_from_db, estimate_messages_tokens, prepare_continuation_messages,
};
use crate::mcp::McpToolSpec;
use crate::tools::{DeferredToolEntry, MCP_SEARCH_TOOL_NAME};

impl AgentRuntime {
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

    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn execute_single_turn(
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
        // v5.6.8 (port): re-seed persisted activations (top-level turns only —
        // subagent turns start fresh and have no warm KV prefix to protect).
        // Seeding only happens while lazy deferral is active; names that are no
        // longer discoverable are dropped silently, and the next persist writes
        // back only what this turn can still resolve (converges on the live set).
        let mut deferred_seeded: Vec<String> = Vec::new();
        let mut deferred_schemas: Vec<Value> = Vec::new();
        if subagent_run_id.is_empty() && !deferred_catalog.is_empty() {
            for name in self.get_deferred_tools_state(cid) {
                if name.is_empty() || name == MCP_SEARCH_TOOL_NAME {
                    continue;
                }
                if let Some(pos) = deferred_catalog
                    .iter()
                    .position(|d| d.exposed_name.eq_ignore_ascii_case(&name))
                {
                    deferred_catalog.remove(pos);
                }
                if let Some(spec) = mcp_tools.iter().find(|t| t.exposed_name == name) {
                    deferred_schemas.push(spec.openai_schema.clone());
                    deferred_seeded.push(name);
                }
            }
            if !deferred_seeded.is_empty() {
                tracing::info!(
                    cid = cid,
                    n = deferred_seeded.len(),
                    "re-seeded persisted deferred MCP activations (KV-prefix stability)"
                );
            }
        }
        let deferred_state: Arc<std::sync::Mutex<super::DeferredTurnState>> = Arc::new(
            std::sync::Mutex::new((
                std::mem::take(&mut deferred_catalog),
                deferred_seeded,
                deferred_schemas,
            )),
        );
        // v5.6.8 (port): deferral stays "active" for the turn whenever anything
        // is still deferred OR anything was re-seeded — gating on the catalog
        // alone would drop `mcp_search` and re-advertise the seeded tools twice
        // (eager + appended `ds.2`) when seeding empties the catalog.
        let deferral_active = {
            let ds = lock_unpoison(&deferred_state);
            !ds.0.is_empty() || !ds.1.is_empty()
        };
        let tool_schemas = if deferral_active {
            // Build schemas with the eager MCP tools only, then append the
            // `mcp_search` gateway tool whose result carries the deferred catalog.
            // v5.6.8 (port): the eager set ALSO excludes the re-seeded names —
            // they are appended (in activation order) from the deferred state on
            // every step, so including them here would duplicate them in the
            // tools array and break the byte-identity the KV prefix needs.
            let catalog_snapshot: Vec<String> = {
                let guard = lock_unpoison(&deferred_state);
                let mut names: Vec<String> =
                    guard.0.iter().map(|d| d.exposed_name.clone()).collect();
                names.extend(guard.1.iter().cloned());
                names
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
                messages.push(json!({"role": "user", "content": LOOP_RESTART_NOTICE}));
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

            // v5.6.8 (port): persist the FINAL advertised deferred-tool activation
            // set (seeded + newly activated this turn, in activation order) so the
            // next turn re-seeds the SAME tools array the engine just cached.
            // Without this the tools array would shrink back to the base set at
            // the boundary, invalidating the whole KV prefix (0 tokens reused).
            let final_deferred_names: Vec<String> = {
                let ds = lock_unpoison(&run_ctx.deferred_state);
                ds.1.clone()
            };
            if !final_deferred_names.is_empty() {
                self.set_deferred_tools_state(cid, &final_deferred_names);
            }

            // v5.5.8 (port): post-turn reflection — best-effort one-shot LLM call
            // curating a durable lesson from the turn's actual tool trajectory.
            // Runs as a SEPARATE short request so it cannot touch the
            // conversation KV prefix; gated by `agent_reflection_enabled`
            // (default OFF).
            if context_hygiene::reflection_enabled(self) && !acc_text.trim().is_empty() {
                let trajectory =
                    context_hygiene::build_turn_trajectory_digest(&messages, &acc_text);
                let reflection_upstream = upstream.clone();
                let this = self.clone();
                let cid_r = cid.to_string();
                tokio::spawn(async move {
                    let prompt = context_hygiene::build_reflection_prompt(&trajectory);
                    if let Some(reply) = this
                        .one_shot_completion(&reflection_upstream, &prompt, 256)
                        .await
                    {
                        if let Some(lesson) =
                            context_hygiene::parse_reflection_reply(&reply)
                        {
                            context_hygiene::store_reflection_note(&this, &cid_r, &lesson);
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
}