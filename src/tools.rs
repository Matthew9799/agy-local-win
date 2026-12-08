use crate::config::ensure_within_workspace;
use crate::extract::extract_document_text;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanStep {
    pub title: String,
    pub status: String,
}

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

/// Returns true if a streamed text chunk is purely a spurious Go/SDK cancellation sentinel
/// (`context canceled` / `context cancelled`), preventing accidental corruption in replies.
pub fn is_spurious_cancel_chunk(chunk: &str) -> bool {
    let trimmed = chunk.trim().to_lowercase();
    matches!(
        trimmed.as_str(),
        "context canceled" | "context cancelled" | "context canceled." | "context cancelled."
    )
}

/// Normalize agent plan steps cleanly: coerce arbitrary statuses, ensure 1 in_progress max.
pub fn normalize_steps(raw: &serde_json::Value) -> Vec<PlanStep> {
    let Some(arr) = raw.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr.iter().take(12) {
        let title = item["title"]
            .as_str()
            .or_else(|| item["step"].as_str())
            .or_else(|| item["name"].as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let st_raw = item["status"].as_str().unwrap_or("pending").trim().to_lowercase();
        let status = match st_raw.as_str() {
            "completed" | "complete" | "done" | "finished" | "success" => "done",
            "in_progress" | "in-progress" | "running" | "active" | "working" | "started" => "in_progress",
            "skipped" | "skip" | "cancelled" | "canceled" => "skipped",
            "failed" | "error" => "failed",
            _ => "pending",
        };
        out.push(PlanStep {
            title,
            status: status.to_string(),
        });
    }
    let mut seen_active = false;
    for s in &mut out {
        if s.status == "in_progress" {
            if seen_active {
                s.status = "pending".to_string();
            } else {
                seen_active = true;
            }
        }
    }
    out
}

pub fn step_to_json(s: &PlanStep) -> serde_json::Value {
    serde_json::json!({ "title": s.title, "status": s.status })
}

/// Preserve full task plan rows across partial `update_steps` calls.
///
/// Ported from agy-local-web v5.0.3: when the model sends only a subset of the
/// plan (e.g. a single status flip), merge it into the existing plan instead of
/// erasing upcoming/pending and already-done rows. Titles are matched exactly
/// (whitespace-normalized) or fuzzily (prefix/substring or >=50% word overlap).
pub fn merge_steps(existing: &[PlanStep], incoming: &[PlanStep]) -> Vec<PlanStep> {
    if existing.is_empty() {
        return incoming.to_vec();
    }
    if incoming.is_empty() {
        return existing.to_vec();
    }

    let norm_key = |s: &str| -> String {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    };
    let find_match = |title: &str, pool: &[PlanStep]| -> Option<usize> {
        let k = norm_key(title);
        if let Some(i) = pool.iter().position(|p| norm_key(&p.title) == k) {
            return Some(i);
        }
        // Fuzzy match for minor rewording (prefix/substring or >=60% word overlap)
        let words: std::collections::HashSet<&str> = k.split_whitespace().collect();
        pool.iter().position(|p| {
            let pk = norm_key(&p.title);
            if pk.len() >= 6 && k.len() >= 6 && (pk.contains(&k) || k.contains(&pk)) {
                return true;
            }
            let pw: std::collections::HashSet<&str> = pk.split_whitespace().collect();
            if words.is_empty() || pw.is_empty() {
                return false;
            }
            let shared = words.intersection(&pw).count();
            shared * 2 >= words.len().max(pw.len())
        })
    };

    let matched = incoming
        .iter()
        .filter(|inc| find_match(&inc.title, existing).is_some())
        .count();

    // If caller sent the complete/expanded list (>= existing length), use it directly.
    if incoming.len() >= existing.len() && (matched > 0 || incoming.len() >= 2) {
        return incoming.iter().take(12).cloned().collect();
    }
    // Partial update with no recognizable rows: prefer the fresh list when substantial.
    if matched == 0 && incoming.len() >= 2 {
        return incoming.iter().take(12).cloned().collect();
    }

    let mut merged = existing.to_vec();
    let mut active_idx: Option<usize> = None;
    for inc in incoming {
        let title = inc.title.as_str();
        let st = inc.status.as_str();
        if let Some(idx) = find_match(title, &merged) {
            merged[idx].status = st.to_string();
            if !title.is_empty() {
                merged[idx].title = title.to_string();
            }
            if st == "in_progress" {
                active_idx = Some(idx);
            }
        } else if matched == 0 && incoming.len() == 1 {
            // Single-step unlabeled rename/update applies to current active or first non-done step
            let target_idx = merged
                .iter()
                .position(|s| s.status == "in_progress")
                .or_else(|| merged.iter().position(|s| s.status == "pending"));
            if let Some(idx) = target_idx {
                merged[idx].status = st.to_string();
                if st == "in_progress" {
                    active_idx = Some(idx);
                }
            }
        } else if merged.len() < 12 {
            merged.push(inc.clone());
            if st == "in_progress" {
                active_idx = Some(merged.len() - 1);
            }
        }
    }

    if let Some(a_idx) = active_idx {
        for (i, item) in merged.iter_mut().enumerate() {
            if item.status == "in_progress" && i != a_idx {
                item.status = if i < a_idx { "done" } else { "pending" }.to_string();
            }
        }
    }
    merged.truncate(12);
    merged
}

/// Convert any leftover `in_progress` / `pending` steps to `done` (or `failed` on error) when turn finishes.
pub fn finalize_steps(steps: &mut [PlanStep], turn_errored: bool) {
    let terminal = if turn_errored { "failed" } else { "done" };
    for s in steps.iter_mut() {
        if s.status == "in_progress" || (!turn_errored && s.status == "pending") {
            s.status = terminal.to_string();
        }
    }
}

/// Detect leaked XML `<function=...>` tool-call syntax that small local models sometimes emit as text.
pub fn detect_leaked_tool_call(text: &str) -> Option<(String, serde_json::Value)> {
    let re = Regex::new(r"(?s)<function=([a-zA-Z0-9_]+)>(.*?)</function>").ok()?;
    let cap = re.captures(text)?;
    let name = cap.get(1)?.as_str().trim().to_string();
    let body = cap.get(2)?.as_str();
    let p_re = Regex::new(r"(?s)<parameter=([a-zA-Z0-9_]+)>(.*?)</parameter>").ok()?;
    let mut args = serde_json::Map::new();
    for p in p_re.captures_iter(body) {
        let k = p[1].trim().to_string();
        let v = p[2].trim();
        let val = if v == "true" {
            serde_json::Value::Bool(true)
        } else if v == "false" {
            serde_json::Value::Bool(false)
        } else if let Ok(n) = v.parse::<i64>() {
            serde_json::Value::Number(n.into())
        } else {
            serde_json::Value::String(v.to_string())
        };
        args.insert(k, val);
    }
    Some((name, serde_json::Value::Object(args)))
}

pub fn openai_tool_definitions() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "update_steps",
                "description": "Show or update the full live task card for all stages of your plan. ALWAYS pass the complete ordered list of ALL steps (including already `done`, current `in_progress`, and remaining `pending` steps) on every call — never omit remaining `pending` or completed steps.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "steps": {
                            "type": "array",
                            "description": "The COMPLETE ordered plan array (always include every done, in_progress, and upcoming pending step).",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "title": {"type": "string"},
                                    "status": {"type": "string", "enum": ["pending","in_progress","done","skipped","failed"]}
                                },
                                "required": ["title", "status"]
                            }
                        }
                    },
                    "required": ["steps"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "view_file",
                "description": "Read a file from the workspace with line numbers (1-indexed). Supports text, PDF, DOCX, XLSX, PPTX.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "end_line": {"type": "integer"}
                    },
                    "required": ["path"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file (alias for view_file).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "end_line": {"type": "integer"}
                    },
                    "required": ["path"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "list_directory",
                "description": "List files and folders inside a workspace directory.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"}
                    }
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "search_directory",
                "description": "Search text or regex pattern across files in a workspace directory.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "query": {"type": "string"}
                    },
                    "required": ["query"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "create_file",
                "description": "Create or overwrite a file in the active workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "content": {"type": "string"}
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "Replace an exact target snippet inside a workspace file.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "target": {"type": "string"},
                        "replacement": {"type": "string"}
                    },
                    "required": ["path", "target", "replacement"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "Execute a shell command in the active workspace directory.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {"type": "string"}
                    },
                    "required": ["command"]
                }
            }
        }),
    ]
}

pub async fn run_shell_command(command: &str, cwd: &Path) -> Result<String, String> {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd.exe");
        c.args(["/C", command]);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };
    cmd.current_dir(cwd);
    let fut = cmd.output();
    match tokio::time::timeout(Duration::from_secs(60), fut).await {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut combined = String::new();
            if !stdout.is_empty() {
                combined.push_str(&stdout);
            }
            if !stderr.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str("[stderr]\n");
                combined.push_str(&stderr);
            }
            if combined.len() > 24_000 {
                combined.truncate(24_000);
                combined.push_str("\n... [output truncated]");
            }
            Ok(format!(
                "exit_code={}\n{}",
                out.status.code().unwrap_or(-1),
                combined.trim()
            ))
        }
        Ok(Err(e)) => Err(format!("Failed to execute command: {}", e)),
        Err(_) => Err("Command timed out after 60s".to_string()),
    }
}

pub async fn execute_tool(
    name: &str,
    args: &serde_json::Value,
    workspace: &Path,
    allow_outside_reads: bool,
) -> ToolExecResult {
    match name {
        "view_file" | "read_file" => {
            let raw_path = args["path"]
                .as_str()
                .or_else(|| args["AbsolutePath"].as_str())
                .unwrap_or("");
            let path = match ensure_within_workspace(Path::new(raw_path), workspace, allow_outside_reads) {
                Ok(p) => p,
                Err(e) => return ToolExecResult { output: format!("Error: {}", e), file_change: None },
            };
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            let raw = if matches!(ext.as_str(), "pdf" | "docx" | "xlsx" | "pptx" | "odt") {
                extract_document_text(&path, &ext, 80_000)
            } else {
                match std::fs::read_to_string(&path) {
                    Ok(s) => s,
                    Err(e) => return ToolExecResult { output: format!("Error reading {:?}: {}", path, e), file_change: None },
                }
            };
            let lines: Vec<&str> = raw.lines().collect();
            let start = args["start_line"]
                .as_u64()
                .or_else(|| args["StartLine"].as_u64())
                .unwrap_or(1)
                .max(1) as usize;
            let end = args["end_line"]
                .as_u64()
                .or_else(|| args["EndLine"].as_u64())
                .unwrap_or(lines.len().min(start + 249) as u64) as usize;
            let s_idx = (start - 1).min(lines.len());
            let e_idx = end.min(lines.len());
            let numbered: Vec<String> = lines[s_idx..e_idx]
                .iter()
                .enumerate()
                .map(|(i, ln)| format!("{}: {}", s_idx + i + 1, ln))
                .collect();
            ToolExecResult {
                output: numbered.join("\n"),
                file_change: None,
            }
        }
        "list_directory" => {
            let raw_path = args["path"].as_str().filter(|s| !s.is_empty()).unwrap_or(".");
            let path = match ensure_within_workspace(Path::new(raw_path), workspace, allow_outside_reads) {
                Ok(p) => p,
                Err(e) => return ToolExecResult { output: format!("Error: {}", e), file_change: None },
            };
            let mut entries = Vec::new();
            match std::fs::read_dir(&path) {
                Ok(rd) => {
                    for ent in rd.flatten().take(200) {
                        let name = ent.file_name().to_string_lossy().to_string();
                        let kind = if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) { "dir" } else { "file" };
                        entries.push(format!("[{}] {}", kind, name));
                    }
                    entries.sort();
                    ToolExecResult { output: entries.join("\n"), file_change: None }
                }
                Err(e) => ToolExecResult { output: format!("Error listing {:?}: {}", path, e), file_change: None },
            }
        }
        "search_directory" => {
            let query = args["query"].as_str().unwrap_or("").to_lowercase();
            let raw_path = args["path"].as_str().filter(|s| !s.is_empty()).unwrap_or(".");
            let path = match ensure_within_workspace(Path::new(raw_path), workspace, allow_outside_reads) {
                Ok(p) => p,
                Err(e) => return ToolExecResult { output: format!("Error: {}", e), file_change: None },
            };
            let mut hits = Vec::new();
            for entry in walkdir::WalkDir::new(&path).max_depth(6).into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                if entry.metadata().map(|m| m.len()).unwrap_or(0) > 512_000 {
                    continue;
                }
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    for (idx, ln) in content.lines().enumerate() {
                        if ln.to_lowercase().contains(&query) {
                            hits.push(format!("{}:{}: {}", entry.path().display(), idx + 1, ln.trim()));
                            if hits.len() >= 100 {
                                break;
                            }
                        }
                    }
                }
                if hits.len() >= 100 {
                    break;
                }
            }
            ToolExecResult {
                output: if hits.is_empty() { "No matches.".to_string() } else { hits.join("\n") },
                file_change: None,
            }
        }
        "create_file" => {
            let raw_path = args["path"].as_str().unwrap_or("");
            let content = args["content"].as_str().unwrap_or("");
            let path = match ensure_within_workspace(Path::new(raw_path), workspace, false) {
                Ok(p) => p,
                Err(e) => return ToolExecResult { output: format!("Error: {}", e), file_change: None },
            };
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let prev_lines = std::fs::read_to_string(&path).map(|s| s.lines().count()).unwrap_or(0);
            match std::fs::write(&path, content) {
                Ok(_) => {
                    let new_lines = content.lines().count();
                    ToolExecResult {
                        output: format!("Wrote {} bytes to {}", content.len(), path.display()),
                        file_change: Some(FileChangeEntry {
                            path: path.to_string_lossy().to_string(),
                            action: if prev_lines == 0 { "created".to_string() } else { "updated".to_string() },
                            added: new_lines,
                            removed: prev_lines,
                        }),
                    }
                }
                Err(e) => ToolExecResult { output: format!("Error writing file: {}", e), file_change: None },
            }
        }
        "edit_file" => {
            let raw_path = args["path"].as_str().unwrap_or("");
            let target = args["target"].as_str().unwrap_or("");
            let replacement = args["replacement"].as_str().unwrap_or("");
            let path = match ensure_within_workspace(Path::new(raw_path), workspace, false) {
                Ok(p) => p,
                Err(e) => return ToolExecResult { output: format!("Error: {}", e), file_change: None },
            };
            let raw = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => return ToolExecResult { output: format!("Error reading {:?}: {}", path, e), file_change: None },
            };
            if !raw.contains(target) {
                return ToolExecResult { output: "Error: target snippet not found in file".to_string(), file_change: None };
            }
            let updated = raw.replacen(target, replacement, 1);
            match std::fs::write(&path, updated) {
                Ok(_) => ToolExecResult {
                    output: format!("Updated {}", path.display()),
                    file_change: Some(FileChangeEntry {
                        path: path.to_string_lossy().to_string(),
                        action: "edited".to_string(),
                        added: replacement.lines().count().max(1),
                        removed: target.lines().count().max(1),
                    }),
                },
                Err(e) => ToolExecResult { output: format!("Error writing file: {}", e), file_change: None },
            }
        }
        "run_command" => {
            let cmd_str = args["command"].as_str().unwrap_or("");
            let out = match run_shell_command(cmd_str, workspace).await {
                Ok(s) => s,
                Err(e) => e,
            };
            ToolExecResult { output: out, file_change: None }
        }
        other => ToolExecResult {
            output: format!("Unknown tool '{}'", other),
            file_change: None,
        },
    }
}
