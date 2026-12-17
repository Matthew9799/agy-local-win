//! Tool execution half of the agent turn loop: shell/background-command
//! tracking, file-change diff snapshots and pre-write backups, subagent
//! invocation, `share_file` dispatch, deferred MCP tool activation, and the
//! per-step parallel tool dispatcher.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::backups;
use crate::config::AppConfig;
use crate::tools::{
    activate_deferred_tools, apply_step_operations, auto_start_next_pending_step,
    build_file_diff_entry, capture_pre_shell_state, collect_post_shell_changes,
    compute_approval_diff_with_policy, execute_share_file, execute_sync_fs_tool_with_tid,
    extract_file_path_from_args, file_modify_op_with_args, format_plan_status,
    format_plan_sync_reminder, is_file_modify_tool, is_unknown_tool_result, needs_approval,
    parse_step_operations, parse_unknown_tool_name, read_text_snapshot, search_deferred_tools,
    step_to_json, truncate_chars, PlanStep, PreShellFileState, ToolExecResult, DeferredToolEntry,
    DIFF_SNAPSHOT_MAX_BYTES, MCP_SEARCH_TOOL_NAME,
};
use crate::util::{lock_unpoison, now_ts};

use crate::agent::live_turn::LiveTurn;
use crate::agent::llm::StepOutcome;
use crate::agent::AgentRuntime;

use super::{TurnArtifacts, TurnRunCtx};

/// Max deferred tools whose schemas `mcp_search` activates per call
/// (port of agy-local-web v5.6.0).
const MCP_SEARCH_ACTIVATE_LIMIT: usize = 5;
/// Per-conversation terminal LRU cap (shared with the step loop).
pub(super) const MAX_TERM_LRU: usize = 256;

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

impl AgentRuntime {
    pub(super) async fn wait_active_bg_commands(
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

    pub(super) fn record_changed_paths_into_turn(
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

    pub(super) fn refresh_turn_file_changes(&self, arts: &mut TurnArtifacts<'_>, workspace: &str) {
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

    pub(super) async fn reconcile_bg_shell_ids(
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

    pub(super) async fn handle_shell_tool_post_exec(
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
    pub(super) async fn execute_tool_call_item(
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

    pub(super) async fn process_step_tool_calls(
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
}
