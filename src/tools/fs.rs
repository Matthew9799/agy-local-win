//! Workspace filesystem tool handlers, diff entry generation, and async/sync execution dispatchers.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;
use similar::{ChangeTag, TextDiff};
use walkdir::WalkDir;

use super::diff::{apply_edits_to_text, read_text_snapshot};
use super::path::{expand_tilde, extract_raw_path, resolve_workspace_path};
use super::shell::ShellPool;
use super::{truncate_chars, FileChangeEntry, ToolExecResult};

const MAX_READ_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DIFF_SNAPSHOT_BYTES: usize = 2 * 1024 * 1024;
const MAX_WALK_ENTRIES: usize = 25_000;

fn walk_workspace_filtered(root: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let n = e.file_name().to_string_lossy();
            !matches!(n.as_ref(), ".git" | "node_modules" | "target" | "__pycache__")
        })
        .flatten()
        .take(MAX_WALK_ENTRIES)
}

fn parse_pos_line(args: &Value, keys: &[&str], default: usize) -> usize {
    for k in keys {
        if let Some(v) = args.get(*k) {
            if let Some(n) = v.as_i64() {
                return if n >= 1 { n as usize } else { 1 };
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<i64>() {
                    return if n >= 1 { n as usize } else { 1 };
                }
            }
        }
    }
    default
}

fn glob_match_ci(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().map(|c| c.to_ascii_lowercase()).collect();
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut pi, mut ti, mut star, mut match_ti) = (0usize, 0usize, None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(sp) = star {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn compute_change_entry(path: &Path, workspace: &str, action: &str, old: &str, new: &str) -> FileChangeEntry {
    let ws = Path::new(workspace);
    let display_path = path
        .strip_prefix(ws)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string());
    let mut added = 0usize;
    let mut removed = 0usize;
    if old != new {
        let diff = TextDiff::from_lines(old, new);
        for op in diff.ops() {
            for ch in diff.iter_changes(op) {
                match ch.tag() {
                    ChangeTag::Insert => added += 1,
                    ChangeTag::Delete => removed += 1,
                    ChangeTag::Equal => {}
                }
            }
        }
    }
    FileChangeEntry {
        path: display_path,
        action: action.to_string(),
        added,
        removed,
    }
}

fn read_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    skills_dir: Option<&Path>,
) -> String {
    let raw = extract_raw_path(args).unwrap_or("");
    let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, false, skills_dir) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let Ok(f) = std::fs::File::open(&rp) else {
        return format!("Error: file not found: {}", rp.display());
    };
    let Ok(meta) = f.metadata() else {
        return format!("Error reading {}", rp.display());
    };
    if !meta.is_file() {
        return format!("Error: not a regular file: {}", rp.display());
    }
    if meta.len() > MAX_READ_FILE_BYTES {
        return format!(
            "Error: {} exceeds maximum readable file size ({} bytes).",
            rp.display(),
            MAX_READ_FILE_BYTES
        );
    }
    let s_line = parse_pos_line(args, &["StartLine", "start_line"], 1);
    let mut e_line = parse_pos_line(args, &["EndLine", "end_line"], s_line.saturating_add(399));
    if e_line < s_line {
        e_line = s_line.saturating_add(399);
    }
    e_line = e_line.min(s_line.saturating_add(799));

    let mut bytes = Vec::new();
    if f.take(MAX_READ_FILE_BYTES + 1).read_to_end(&mut bytes).is_err() {
        return format!("Error reading {}", rp.display());
    }
    if bytes.len() as u64 > MAX_READ_FILE_BYTES {
        return format!(
            "Error: {} exceeds maximum readable file size ({} bytes).",
            rp.display(),
            MAX_READ_FILE_BYTES
        );
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut total = 0usize;
    let mut out = String::new();
    let mut truncated = false;
    for (idx, line) in text.lines().enumerate() {
        let lineno = idx + 1;
        total = lineno;
        if !truncated && lineno >= s_line && lineno <= e_line {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("{lineno}: {line}"));
            if out.len() > 45_000 {
                out = truncate_chars(&out, 45_000);
                out.push_str("\n...[truncated]...");
                truncated = true;
            }
        }
    }
    format!(
        "Showing lines {}-{} of {total} ({})\n{out}",
        s_line,
        e_line.min(total),
        rp.display()
    )
}

fn list_directory_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    skills_dir: Option<&Path>,
) -> String {
    let raw = ["DirectoryPath", "path", "dir_path"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or(workspace);
    let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, false, skills_dir) {
        Ok(p) => p,
        Err(e) => return e,
    };
    if !rp.is_dir() {
        return format!("Error: not a directory: {}", rp.display());
    }
    let Ok(rd) = std::fs::read_dir(&rp) else {
        return format!("Error reading directory {}", rp.display());
    };
    let mut entries: Vec<(bool, String, u64)> = Vec::new();
    for entry in rd.flatten() {
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let name = entry.file_name().to_string_lossy().into_owned();
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        entries.push((!is_dir, name, size));
    }
    entries.sort();
    let total_entries = entries.len();
    let mut lines = Vec::new();
    for (is_file, name, size) in entries.iter().take(400) {
        if !is_file {
            lines.push(format!("{name}/ [dir]"));
        } else {
            lines.push(format!("{name} ({size} bytes)"));
        }
    }
    let mut out = format!("{}\n{}", rp.display(), lines.join("\n"));
    if total_entries > 400 {
        out.push_str(&format!("\n...[truncated: showing first 400 of {total_entries} entries]"));
    }
    out
}

fn find_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    skills_dir: Option<&Path>,
) -> String {
    let raw_dir = ["SearchDirectory", "DirectoryPath", "path"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or(workspace);
    let pat = args
        .get("Pattern")
        .or_else(|| args.get("pattern"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let has_glob = pat.contains('*') || pat.contains('?');
    let pat_low = pat.to_ascii_lowercase();
    let rp = match resolve_workspace_path(raw_dir, workspace, allow_outside_reads, false, skills_dir) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let mut found = Vec::new();
    for entry in walk_workspace_filtered(&rp) {
        let name = entry.file_name().to_string_lossy();
        let matched = if pat_low.is_empty() {
            true
        } else if has_glob {
            glob_match_ci(&pat_low, &name)
        } else {
            name.to_ascii_lowercase().contains(&pat_low)
        };
        if matched {
            found.push(entry.path().display().to_string());
            if found.len() >= 200 {
                break;
            }
        }
    }
    if found.is_empty() {
        "No matching files found.".to_string()
    } else {
        found.join("\n")
    }
}

fn search_directory_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    skills_dir: Option<&Path>,
) -> String {
    let raw_dir = ["SearchPath", "path", "DirectoryPath"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or(workspace);
    let query = args
        .get("Query")
        .or_else(|| args.get("query"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if query.is_empty() {
        return "Error: Query is required.".to_string();
    }
    let rp = match resolve_workspace_path(raw_dir, workspace, allow_outside_reads, false, skills_dir) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let regex = Regex::new(query).ok();
    let mut matches = Vec::new();
    for entry in walk_workspace_filtered(&rp) {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(f) = std::fs::File::open(entry.path()) else {
            continue;
        };
        if f.metadata().map(|m| m.len()).unwrap_or(0) > 1_000_000 {
            continue;
        }
        let mut bytes = Vec::new();
        if f.take(1_000_001).read_to_end(&mut bytes).is_err() || bytes.len() > 1_000_000 {
            continue;
        }
        if bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (idx, line) in text.lines().enumerate() {
            let hit = regex
                .as_ref()
                .map(|r| r.is_match(line))
                .unwrap_or_else(|| line.contains(query));
            if hit {
                matches.push(format!(
                    "{}:{}:{}",
                    entry.path().display(),
                    idx + 1,
                    truncate_chars(line, 240)
                ));
                if matches.len() >= 150 {
                    break;
                }
            }
        }
        if matches.len() >= 150 {
            break;
        }
    }
    if matches.is_empty() {
        "No matches found.".to_string()
    } else {
        matches.join("\n")
    }
}

fn edit_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    skills_dir: Option<&Path>,
) -> ToolExecResult {
    let raw = extract_raw_path(args).unwrap_or("");
    let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, true, skills_dir) {
        Ok(p) => p,
        Err(e) => {
            return ToolExecResult {
                output: e,
                file_change: None,
            }
        }
    };
    let Ok(old_bytes) = std::fs::read(&rp) else {
        return ToolExecResult {
            output: format!("Error reading {}", rp.display()),
            file_change: None,
        };
    };
    let old = String::from_utf8_lossy(&old_bytes).into_owned();
    let text = match apply_edits_to_text(&old, args, true) {
        Ok(t) => t,
        Err(msg) => {
            return ToolExecResult {
                output: msg.to_string(),
                file_change: None,
            }
        }
    };
    if text == old {
        return ToolExecResult {
            output: format!("No changes: file already matches the requested edit state: {}", rp.display()),
            file_change: None,
        };
    }
    if let Err(e) = std::fs::write(&rp, &text) {
        return ToolExecResult {
            output: format!("Error writing {}: {e}", rp.display()),
            file_change: None,
        };
    }
    let fc = compute_change_entry(&rp, workspace, "modified", &old, &text);
    ToolExecResult {
        output: format!("Updated {}", rp.display()),
        file_change: Some(fc),
    }
}

fn create_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    skills_dir: Option<&Path>,
) -> ToolExecResult {
    let raw = extract_raw_path(args).unwrap_or("");
    let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, true, skills_dir) {
        Ok(p) => p,
        Err(e) => {
            return ToolExecResult {
                output: e,
                file_change: None,
            }
        }
    };
    let content = args
        .get("Content")
        .or_else(|| args.get("content"))
        .or_else(|| args.get("CodeContent"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let append = args
        .get("Append")
        .or_else(|| args.get("append"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let overwrite = args
        .get("Overwrite")
        .or_else(|| args.get("overwrite"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if rp.is_dir() {
        return ToolExecResult {
            output: format!("Error: {} is a directory — `create_file` writes files only.", rp.display()),
            file_change: None,
        };
    }
    let prev = read_text_snapshot(&rp, MAX_DIFF_SNAPSHOT_BYTES);
    let action = if prev.is_some() { "modified" } else { "created" };

    if let Some(parent) = rp.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let res = if append {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&rp)
            .and_then(|mut f| f.write_all(content.as_bytes()))
    } else if !overwrite {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&rp)
        {
            Ok(mut f) => f.write_all(content.as_bytes()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return ToolExecResult {
                    output: format!("Error: {} already exists and Overwrite is false.", rp.display()),
                    file_change: None,
                };
            }
            Err(e) => Err(e),
        }
    } else {
        std::fs::write(&rp, content)
    };
    match res {
        Ok(()) => {
            let old_text = prev.as_deref().unwrap_or("");
            let new_text = if append && !old_text.is_empty() {
                format!("{old_text}{content}")
            } else {
                content.to_string()
            };
            let fc = compute_change_entry(&rp, workspace, action, old_text, &new_text);
            ToolExecResult {
                output: format!("Wrote {} ({} bytes)", rp.display(), content.len()),
                file_change: Some(fc),
            }
        }
        Err(e) => ToolExecResult {
            output: format!("Error writing {}: {e}", rp.display()),
            file_change: None,
        },
    }
}

fn delete_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    skills_dir: Option<&Path>,
) -> ToolExecResult {
    let raw = extract_raw_path(args).unwrap_or("");
    let expanded = expand_tilde(raw.trim());
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        PathBuf::from(workspace).join(expanded)
    };
    // If deleting a symlink in the workspace, unlink ONLY the symlink after checking parent confinement.
    if let Ok(md) = std::fs::symlink_metadata(&candidate) {
        if md.file_type().is_symlink() {
            let Some(parent) = candidate.parent() else {
                return ToolExecResult {
                    output: "Error: invalid delete path.".to_string(),
                    file_change: None,
                };
            };
            let Some(fname) = candidate.file_name() else {
                return ToolExecResult {
                    output: "Error: invalid delete path.".to_string(),
                    file_change: None,
                };
            };
            let parent_str = parent.to_string_lossy();
            let resolved_parent = match resolve_workspace_path(
                &parent_str,
                workspace,
                allow_outside_reads,
                true,
                skills_dir,
            ) {
                Ok(p) => p,
                Err(e) => {
                    return ToolExecResult {
                        output: e,
                        file_change: None,
                    }
                }
            };
            let link_path = resolved_parent.join(fname);
            return match std::fs::remove_file(&link_path) {
                Ok(()) => ToolExecResult {
                    output: format!("Deleted {}", link_path.display()),
                    file_change: Some(compute_change_entry(&link_path, workspace, "deleted", "", "")),
                },
                Err(e) => ToolExecResult {
                    output: format!("Error deleting {}: {e}", link_path.display()),
                    file_change: None,
                },
            };
        }
    }
    let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, true, skills_dir) {
        Ok(p) => p,
        Err(e) => {
            return ToolExecResult {
                output: e,
                file_change: None,
            }
        }
    };
    let prev = read_text_snapshot(&rp, MAX_DIFF_SNAPSHOT_BYTES).unwrap_or_default();
    if rp.is_dir() {
        let recursive = args
            .get("Recursive")
            .or_else(|| args.get("recursive"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !recursive {
            return ToolExecResult {
                output: format!(
                    "Error: {} is a directory. Pass Recursive: true to delete it and all contents, or use `run_command` with `rm -rf` for bulk tree removal.",
                    rp.display()
                ),
                file_change: None,
            };
        }
        return match std::fs::remove_dir_all(&rp) {
            Ok(()) => ToolExecResult {
                output: format!("Deleted directory {} and all contents", rp.display()),
                file_change: None,
            },
            Err(e) => ToolExecResult {
                output: format!("Error deleting directory {}: {e}", rp.display()),
                file_change: None,
            },
        };
    }
    match std::fs::remove_file(&rp) {
        Ok(()) => ToolExecResult {
            output: format!("Deleted {}", rp.display()),
            file_change: Some(compute_change_entry(&rp, workspace, "deleted", &prev, "")),
        },
        Err(e) => ToolExecResult {
            output: format!("Error deleting {}: {e}", rp.display()),
            file_change: None,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_sync_fs_tool_inner(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    skills_dir: Option<&Path>,
    turn_scope: Option<&mut crate::tools::TurnShellScope>,
) -> (ToolExecResult, Option<String>) {
    let norm = name.to_ascii_lowercase();
    let plain = |output: String| ToolExecResult {
        output,
        file_change: None,
    };
    match norm.as_str() {
        "view_file" | "read_file" => (
            plain(read_file_tool(args, workspace, allow_outside_reads, skills_dir)),
            None,
        ),
        "list_dir" | "list_directory" => (
            plain(list_directory_tool(args, workspace, allow_outside_reads, skills_dir)),
            None,
        ),
        "find_by_name" | "find_file" => (
            plain(find_file_tool(args, workspace, allow_outside_reads, skills_dir)),
            None,
        ),
        "grep_search" | "search_directory" => (
            plain(search_directory_tool(args, workspace, allow_outside_reads, skills_dir)),
            None,
        ),
        "update_steps" => (plain("Steps updated.".to_string()), None),
        "edit_file" | "replace_file_content" | "patch_file" => {
            if read_only {
                (plain("Error: read-only mode prevents editing files.".to_string()), None)
            } else {
                (edit_file_tool(args, workspace, allow_outside_reads, skills_dir), None)
            }
        }
        "write" | "write_file" | "write_to_file" | "create_file" => {
            if read_only {
                (plain("Error: read-only mode prevents writing files.".to_string()), None)
            } else {
                (create_file_tool(args, workspace, allow_outside_reads, skills_dir), None)
            }
        }
        "delete_file" | "remove_file" => {
            if read_only {
                (plain("Error: read-only mode prevents deleting files.".to_string()), None)
            } else {
                (delete_file_tool(args, workspace, allow_outside_reads, skills_dir), None)
            }
        }
        "run_command" => {
            if read_only {
                (plain("Error: read-only mode disables run_command.".to_string()), None)
            } else {
                let (out, tid) = shell_pool.run_command_with_turn_scope(
                    args,
                    workspace,
                    default_persistent_tid,
                    turn_scope,
                );
                (plain(out), tid)
            }
        }
        "command_status" => (plain(shell_pool.command_status(args)), None),
        "send_command_input" => {
            if read_only {
                (plain("Error: read-only mode disables send_command_input.".to_string()), None)
            } else {
                (plain(shell_pool.send_command_input(args)), None)
            }
        }
        _ => (plain(format!("Unknown tool '{name}'")), None),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn execute_sync_fs_tool(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    skills_dir: Option<&Path>,
) -> (String, Option<String>) {
    let (res, tid) = execute_sync_fs_tool_with_tid(
        name,
        args,
        workspace,
        allow_outside_reads,
        read_only,
        shell_pool,
        None,
        skills_dir,
    );
    (res.output, tid)
}

#[allow(clippy::too_many_arguments)]
pub fn execute_sync_fs_tool_with_tid(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    skills_dir: Option<&Path>,
) -> (ToolExecResult, Option<String>) {
    execute_sync_fs_tool_inner(
        name,
        args,
        workspace,
        allow_outside_reads,
        read_only,
        shell_pool,
        default_persistent_tid,
        skills_dir,
        None,
    )
}

/// v5.8.1 (port): variant that accepts a `TurnShellScope` so `run_command`
/// background commands can be terminated immediately when the turn is
/// cancelled or steered by a queued message.
#[allow(clippy::too_many_arguments)]
pub fn execute_sync_fs_tool_with_tid_and_turn_scope(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    skills_dir: Option<&Path>,
    turn_scope: Option<&mut crate::tools::TurnShellScope>,
) -> (ToolExecResult, Option<String>) {
    execute_sync_fs_tool_inner(
        name,
        args,
        workspace,
        allow_outside_reads,
        read_only,
        shell_pool,
        default_persistent_tid,
        skills_dir,
        turn_scope,
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_tool_with_policy(
    name: &str,
    args: &Value,
    workspace: &Path,
    allow_outside_reads: bool,
    read_only: bool,
    skills_dir: Option<&Path>,
    shell_pool: &ShellPool,
) -> ToolExecResult {
    let name_owned = name.to_string();
    let args_owned = args.clone();
    let ws_str = workspace.to_string_lossy().into_owned();
    let pool = shell_pool.clone();
    let sk_dir = skills_dir.map(|p| p.to_path_buf());
    tokio::task::spawn_blocking(move || {
        execute_sync_fs_tool_inner(
            &name_owned,
            &args_owned,
            &ws_str,
            allow_outside_reads,
            read_only,
            &pool,
            None,
            sk_dir.as_deref(),
            None,
        )
        .0
    })
    .await
    .unwrap_or_else(|e| ToolExecResult {
        output: format!("Error: tool worker panicked: {e}"),
        file_change: None,
    })
}

pub async fn execute_tool(
    name: &str,
    args: &Value,
    workspace: &Path,
    allow_outside_reads: bool,
    shell_pool: &ShellPool,
) -> ToolExecResult {
    execute_tool_with_policy(name, args, workspace, allow_outside_reads, false, None, shell_pool).await
}
