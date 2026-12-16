//! Native agent tool definitions, workspace-confined FS tools, diffs, plan-steps CRUD,
//! `ask_user`, `share_file`, leaked-call recovery, and cross-platform shell pool.

pub mod ask_user;
pub mod diff;
pub mod fs;
pub mod leaked_calls;
pub mod path;
pub mod plan_steps;
pub mod policy;
pub mod schemas;
pub mod share_file;
pub mod shell;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChangeEntry {
    pub path: String,
    pub action: String,
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug, Clone)]
pub struct ToolExecResult {
    pub output: String,
    pub file_change: Option<FileChangeEntry>,
}

/// Truncate a string to at most `max_chars` characters (UTF-8 safe).
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

/// Returns true if a streamed text chunk is purely a spurious Go/SDK cancellation sentinel
/// (`context canceled` / `context cancelled`), preventing accidental corruption in replies.
pub fn is_spurious_cancel_chunk(chunk: &str) -> bool {
    let trimmed = chunk.trim().to_lowercase();
    matches!(
        trimmed.as_str(),
        "context canceled" | "context cancelled" | "context canceled." | "context cancelled."
    )
}

pub use ask_user::{format_ask_user_answer_result, parse_ask_user_args};
pub use diff::{
    build_file_diff_entry, capture_pre_shell_state, collect_post_shell_changes,
    compute_approval_diff, compute_approval_diff_with_policy, read_text_snapshot,
    PreShellFileState, DIFF_SNAPSHOT_MAX_BYTES,
};
pub use fs::{
    execute_sync_fs_tool, execute_sync_fs_tool_with_tid, execute_tool, execute_tool_with_policy,
};
pub use leaked_calls::{detect_leaked_tool_call, extract_leaked_tool_calls};
pub use path::{
    canonicalize_partial_strict, extract_file_path_from_args, path_starts_with_root,
    resolve_workspace_path, strip_windows_verbatim,
};
pub use plan_steps::{
    apply_step_operations, auto_start_first_step, auto_start_next_pending_step, finalize_steps,
    finalize_steps_json, format_plan_status, format_plan_sync_reminder, is_complete_step_status,
    normalize_step_status, normalize_steps, parse_step_operations, reconcile_plan, step_to_json,
    PlanStep, StepOp, StepOpKind,
};
pub use policy::{file_modify_op, file_modify_op_with_args, is_file_modify_tool, is_read_only_tool, needs_approval};
pub use schemas::{
    activate_deferred_tools, builtin_tool_schemas, is_unknown_tool_result, openai_tool_definitions,
    parse_unknown_tool_name, partition_mcp_tools, search_deferred_tools, DeferredToolEntry,
    MCP_SEARCH_TOOL_NAME, UNKNOWN_TOOL_ERROR_PREFIX,
};
pub use share_file::{execute_share_file, sanitize_shared_filename, MAX_SHARED_FILES_PER_TURN};
pub use shell::{run_shell_command, ShellPool};
