//! Tool classification, backup mutation classification, and approval policy checks.

use std::path::Path;

use serde_json::Value;

/// Canonical read-only tool names + aliases.
pub fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "view_file"
            | "read_file"
            | "list_dir"
            | "list_directory"
            | "find_by_name"
            | "find_file"
            | "grep_search"
            | "search_directory"
            | "command_status"
            | "update_steps"
            | "get_steps"
            | "share_file"
            | "invoke_subagent"
    )
}

/// Exact allowlist of file-modifying tools (no broad substring matching).
pub fn is_file_modify_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "write"
            | "write_file"
            | "write_to_file"
            | "create_file"
            | "edit_file"
            | "replace_file_content"
            | "delete_file"
            | "remove_file"
            | "patch_file"
    )
}

/// Classify a file-modifying tool call for backup recording (path-only variant).
pub fn file_modify_op(name: &str, target: &Path) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    if n == "delete_file" || n == "remove_file" {
        return Some("delete");
    }
    if n == "create_file" || n == "write_to_file" || n == "write_file" || n == "write" {
        return if target.is_file() {
            Some("overwrite")
        } else {
            Some("create")
        };
    }
    if n == "edit_file" || n == "replace_file_content" {
        return Some("edit");
    }
    if is_file_modify_tool(name) {
        return Some("edit");
    }
    None
}

/// Args-aware backup op classification (handles Append/Overwrite flags explicitly).
pub fn file_modify_op_with_args(name: &str, args: &Value, target: &Path) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    if n == "delete_file" || n == "remove_file" {
        return Some("delete");
    }
    if n == "create_file" || n == "write_to_file" || n == "write_file" || n == "write" {
        let append = args
            .get("Append")
            .or_else(|| args.get("append"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if append {
            return Some("append");
        }
        let overwrite = args
            .get("Overwrite")
            .or_else(|| args.get("overwrite"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if overwrite && target.is_file() {
            return Some("overwrite");
        }
        return if target.is_file() {
            Some("overwrite")
        } else {
            Some("create")
        };
    }
    if n == "edit_file" || n == "replace_file_content" {
        return Some("edit");
    }
    if is_file_modify_tool(name) {
        return Some("edit");
    }
    None
}

/// Default-deny approval policy: in non-yolo modes, require approval for everything
/// except explicit safe read-only / UI tools.
pub fn needs_approval(approval_mode: &str, tool_name: &str) -> bool {
    if approval_mode.eq_ignore_ascii_case("yolo") {
        return false;
    }
    let low = tool_name.to_ascii_lowercase();
    if is_file_modify_tool(&low) {
        return true;
    }
    !matches!(
        low.as_str(),
        "view_file"
            | "read_file"
            | "list_dir"
            | "list_directory"
            | "find_by_name"
            | "find_file"
            | "grep_search"
            | "search_directory"
            | "command_status"
            | "update_steps"
            | "get_steps"
            | "share_file"
            | "ask_user"
    )
}
