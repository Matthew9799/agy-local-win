//! File snapshots, shared edit text transformation, structured diff entries, and approval previews.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use similar::{ChangeTag, TextDiff};

use super::path::{expand_tilde, extract_raw_path, resolve_workspace_path, strip_windows_verbatim};

pub fn read_text_snapshot(path: &Path, max_bytes: usize) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() as usize > max_bytes {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) fn extract_edits_list(args: &Value) -> Option<Vec<Value>> {
    let raw = args.get("Edits").or_else(|| args.get("ReplacementChunks"))?;
    match raw {
        Value::Array(a) => Some(a.clone()),
        Value::String(s) => serde_json::from_str::<Vec<Value>>(s.trim()).ok(),
        _ => None,
    }
}

/// Apply `Target`/`Replacement` (or lowercase `target`/`replacement`),
/// `TargetContent`/`ReplacementContent`, or `Edits`/`ReplacementChunks` to `old_text`.
pub(crate) fn apply_edits_to_text(
    old_text: &str,
    args: &Value,
    require_all_edits: bool,
) -> Result<String, &'static str> {
    if let (Some(tgt), Some(rep)) = (
        args.get("Target")
            .or_else(|| args.get("target"))
            .and_then(|v| v.as_str()),
        args.get("Replacement")
            .or_else(|| args.get("replacement"))
            .and_then(|v| v.as_str()),
    ) {
        if tgt.is_empty() {
            return Err("Error: Target cannot be empty.");
        }
        if !old_text.contains(tgt) {
            return Err("Error: Target text not found in file.");
        }
        return Ok(old_text.replacen(tgt, rep, 1));
    }
    if let (Some(tgt), Some(rep)) = (
        args.get("TargetContent").and_then(|v| v.as_str()),
        args.get("ReplacementContent").and_then(|v| v.as_str()),
    ) {
        if tgt.is_empty() {
            return Err("Error: TargetContent cannot be empty.");
        }
        if !old_text.contains(tgt) {
            return Err("Error: TargetContent not found in file.");
        }
        return Ok(old_text.replacen(tgt, rep, 1));
    }
    if let Some(chunks) = extract_edits_list(args) {
        let mut candidate = old_text.to_string();
        let mut changed = false;
        for ch in &chunks {
            let tgt = ch
                .get("Target")
                .or_else(|| ch.get("target"))
                .or_else(|| ch.get("TargetContent"))
                .and_then(|v| v.as_str());
            let rep = ch
                .get("Replacement")
                .or_else(|| ch.get("replacement"))
                .or_else(|| ch.get("ReplacementContent"))
                .and_then(|v| v.as_str());
            if let (Some(t), Some(r)) = (tgt, rep) {
                if t.is_empty() || !candidate.contains(t) {
                    if require_all_edits {
                        return Err("Error: one or more Edit targets were not found.");
                    }
                    continue;
                }
                candidate = candidate.replacen(t, r, 1);
                changed = true;
            } else if require_all_edits {
                return Err("Error: one or more Edit targets were not found.");
            }
        }
        if changed {
            return Ok(candidate);
        }
        return Err("Error: one or more Edit targets were not found.");
    }
    Err("Error: Target/Replacement or Edits is required.")
}

pub fn build_file_diff_entry(
    path: &Path,
    workspace: &str,
    before_text: Option<&str>,
    after_text: Option<&str>,
) -> Option<Value> {
    if before_text == after_text || (before_text.is_none() && after_text.is_none()) {
        return None;
    }
    let status = match (before_text, after_text) {
        (None, Some(_)) => "added",
        (Some(_), None) => "deleted",
        _ => "modified",
    };
    let old_lines: Vec<&str> = before_text.unwrap_or("").lines().collect();
    let new_lines: Vec<&str> = after_text.unwrap_or("").lines().collect();
    let diff = TextDiff::from_slices(&old_lines, &new_lines);
    let groups = diff.grouped_ops(3);

    let max_stored_lines = 350usize;
    let mut hunks = Vec::new();
    let mut total_added = 0usize;
    let mut total_removed = 0usize;
    let mut stored_lines = 0usize;
    let mut truncated = false;
    let mut prev_new_end = 0usize;

    for group in groups {
        let first_old = group.first().map(|op| op.old_range().start).unwrap_or(0);
        let first_new = group.first().map(|op| op.new_range().start).unwrap_or(0);
        let last_old = group.last().map(|op| op.old_range().end).unwrap_or(0);
        let last_new = group.last().map(|op| op.new_range().end).unwrap_or(0);
        let gap_before = first_new.saturating_sub(prev_new_end);
        prev_new_end = last_new;

        let mut hunk_lines = Vec::new();
        for op in &group {
            for ch in diff.iter_changes(op) {
                match ch.tag() {
                    ChangeTag::Equal => {
                        if stored_lines < max_stored_lines {
                            hunk_lines.push(json!({
                                "type": "ctx",
                                "old": ch.old_index().map(|i| i + 1),
                                "new": ch.new_index().map(|i| i + 1),
                                "text": ch.value(),
                            }));
                            stored_lines += 1;
                        } else {
                            truncated = true;
                        }
                    }
                    ChangeTag::Delete => {
                        total_removed += 1;
                        if stored_lines < max_stored_lines {
                            hunk_lines.push(json!({
                                "type": "del",
                                "old": ch.old_index().map(|i| i + 1),
                                "new": Value::Null,
                                "text": ch.value(),
                            }));
                            stored_lines += 1;
                        } else {
                            truncated = true;
                        }
                    }
                    ChangeTag::Insert => {
                        total_added += 1;
                        if stored_lines < max_stored_lines {
                            hunk_lines.push(json!({
                                "type": "add",
                                "old": Value::Null,
                                "new": ch.new_index().map(|i| i + 1),
                                "text": ch.value(),
                            }));
                            stored_lines += 1;
                        } else {
                            truncated = true;
                        }
                    }
                }
            }
        }
        if !hunk_lines.is_empty() {
            hunks.push(json!({
                "old_start": first_old + 1,
                "old_count": last_old.saturating_sub(first_old),
                "new_start": first_new + 1,
                "new_count": last_new.saturating_sub(first_new),
                "gap_before": gap_before,
                "lines": hunk_lines,
            }));
        }
    }

    if total_added == 0 && total_removed == 0 {
        return None;
    }

    let ws_canon = strip_windows_verbatim(
        &std::fs::canonicalize(workspace).unwrap_or_else(|_| PathBuf::from(workspace)),
    );
    let clean_path = strip_windows_verbatim(path);
    let rel_path = clean_path
        .strip_prefix(&ws_canon)
        .map(|r| r.display().to_string())
        .unwrap_or_else(|_| clean_path.display().to_string());
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let dir = path
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    Some(json!({
        "path": clean_path.display().to_string(),
        "rel_path": rel_path,
        "name": name,
        "dir": dir,
        "ext": ext,
        "status": status,
        "added": total_added,
        "removed": total_removed,
        "truncated": truncated,
        "hunks": hunks,
    }))
}

pub fn compute_approval_diff(tool_name: &str, args: &Value, workspace: &str) -> String {
    compute_approval_diff_inner(tool_name, args, workspace, None)
}

pub fn compute_approval_diff_with_policy(
    tool_name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    skills_dir: Option<&Path>,
) -> String {
    compute_approval_diff_inner(
        tool_name,
        args,
        workspace,
        Some((allow_outside_reads, skills_dir)),
    )
}

fn compute_approval_diff_inner(
    tool_name: &str,
    args: &Value,
    workspace: &str,
    policy: Option<(bool, Option<&Path>)>,
) -> String {
    let Some(raw_path) = extract_raw_path(args) else {
        return String::new();
    };
    let p = if let Some((allow_outside_reads, skills_dir)) = policy {
        match resolve_workspace_path(raw_path, workspace, allow_outside_reads, true, skills_dir) {
            Ok(rp) => rp,
            Err(_) => return String::new(),
        }
    } else {
        let b = expand_tilde(raw_path);
        if b.is_absolute() {
            b
        } else {
            PathBuf::from(workspace).join(b)
        }
    };
    let (old_text, existed) = if p.is_file() {
        (read_text_snapshot(&p, 512_000).unwrap_or_default(), true)
    } else {
        (String::new(), false)
    };

    let new_text: Option<String> = if let Some(content) = args
        .get("Content")
        .and_then(|v| v.as_str())
        .or_else(|| args.get("content").and_then(|v| v.as_str()))
        .or_else(|| args.get("CodeContent").and_then(|v| v.as_str()))
    {
        let append = args
            .get("Append")
            .and_then(|v| v.as_bool())
            .or_else(|| args.get("append").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        Some(if append {
            format!("{old_text}{content}")
        } else {
            content.to_string()
        })
    } else if let Ok(edited) = apply_edits_to_text(&old_text, args, false) {
        Some(edited)
    } else if tool_name.to_ascii_lowercase().contains("delete")
        || tool_name.to_ascii_lowercase().contains("remove")
    {
        Some(String::new())
    } else {
        None
    };

    let Some(new_str) = new_text else {
        return String::new();
    };
    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let from_hdr = if existed {
        format!("a/{name}")
    } else {
        "/dev/null".to_string()
    };
    let to_hdr = format!("b/{name}");
    let out = TextDiff::from_lines(&old_text, &new_str)
        .unified_diff()
        .context_radius(3)
        .header(&from_hdr, &to_hdr)
        .to_string();
    out.chars().take(20_000).collect()
}
