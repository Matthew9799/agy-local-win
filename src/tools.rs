use crate::config::ensure_within_workspace;
use crate::extract::extract_document_text;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as SyncMutex};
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

/// Audit H1 (v2.1.0, ported from agy-local-web v5.1.1): tools that modify files.
pub fn is_file_modify_tool(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["write", "edit", "replace", "delete", "patch", "create_file", "remove_file"]
        .iter()
        .any(|k| n.contains(k))
}

/// v2.2.2 (ported from agy-local-web v5.1.4): classify a file-modifying tool
/// call for backup recording. Returns Some(op) for operations that can destroy
/// or replace existing content, None for read-only/unknown tools. `op` is one
/// of "delete" | "create" | "overwrite" | "edit".
///
/// Windows parity note: the create_file tool here has no Append/Overwrite
/// arguments — it always writes the whole file — so the op is decided by
/// whether the target already exists (existing file = overwrite, which needs
/// an .orig copy; missing file = create, meta sidecar only).
pub fn file_modify_op(name: &str, target: &Path) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    if n == "delete_file" || n == "remove_file" {
        return Some("delete");
    }
    if n == "create_file" || n == "write_to_file" || n == "write_file" {
        return if target.is_file() { Some("overwrite") } else { Some("create") };
    }
    if n == "edit_file" || n == "replace_file_content" {
        return Some("edit");
    }
    // Generic fallbacks for exotic aliases that still mutate files.
    if is_file_modify_tool(name) {
        return Some("edit");
    }
    None
}

/// v2.2.2 (ported from agy-local-web v5.1.4): resolve the file path a tool
/// call targets against the conversation workspace (tilde expanded).
pub fn extract_file_path_from_args(args: &serde_json::Value, workspace: &Path) -> Option<PathBuf> {
    let raw = ["path", "Path", "TargetFile", "file_path", "AbsolutePath", "FilePath"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()).map(str::trim))
        .filter(|s| !s.is_empty())?;
    let p = expand_tilde(raw);
    let full = if p.is_absolute() {
        p
    } else {
        workspace.join(p)
    };
    Some(std::fs::canonicalize(&full).unwrap_or(full))
}

/// Audit H1 (v2.1.0): in "standard" approval mode, file-modifying tools and
/// run_command / send_command_input require human approval. In "yolo" mode
/// (auto-approve on) only review_file_edits still gates file modifications.
pub fn needs_approval(approval_mode: &str, tool_name: &str) -> bool {
    if approval_mode.eq_ignore_ascii_case("yolo") {
        return false;
    }
    if is_file_modify_tool(tool_name) {
        return true;
    }
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "run_command" | "send_command_input"
    )
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Read a bounded text snapshot of a file for approval-diff rendering.
pub fn read_text_snapshot(path: &Path, max_bytes: usize) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    let trimmed = if data.len() > max_bytes {
        &data[..max_bytes]
    } else {
        &data[..]
    };
    Some(String::from_utf8_lossy(trimmed).to_string())
}

fn extract_edits_list(args: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    let raw = args.get("Edits").or_else(|| args.get("ReplacementChunks"))?;
    match raw {
        serde_json::Value::Array(a) => Some(a.clone()),
        serde_json::Value::String(s) => serde_json::from_str::<Vec<serde_json::Value>>(s.trim()).ok(),
        _ => None,
    }
}

/// Build a unified-diff preview of the change a file-modifying tool call would
/// apply, so the approval dock can show the operator exactly what will happen.
/// Ported from agy-local-web v5.1.1 (compute_approval_diff).
pub fn compute_approval_diff(tool_name: &str, args: &serde_json::Value, workspace: &str) -> String {
    let raw_path = ["path", "Path", "TargetFile", "file_path"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or("");
    if raw_path.trim().is_empty() {
        return String::new();
    }
    let p = {
        let b = expand_tilde(raw_path.trim());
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

    let mut new_text: Option<String> = None;
    if let Some(content) = args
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
        new_text = Some(if append {
            format!("{old_text}{content}")
        } else {
            content.to_string()
        });
    } else if let (Some(tgt), Some(rep)) = (
        args.get("Target").and_then(|v| v.as_str()),
        args.get("Replacement").and_then(|v| v.as_str()),
    ) {
        if old_text.contains(tgt) {
            new_text = Some(old_text.replace(tgt, rep));
        }
    } else if let (Some(tgt), Some(rep)) = (
        args.get("TargetContent").and_then(|v| v.as_str()),
        args.get("ReplacementContent").and_then(|v| v.as_str()),
    ) {
        if old_text.contains(tgt) {
            new_text = Some(old_text.replacen(tgt, rep, 1));
        }
    } else if let Some(chunks) = extract_edits_list(args) {
        let mut candidate = old_text.clone();
        let mut changed = false;
        for ch in &chunks {
            let tgt = ch
                .get("Target")
                .and_then(|v| v.as_str())
                .or_else(|| ch.get("TargetContent").and_then(|v| v.as_str()));
            let rep = ch
                .get("Replacement")
                .and_then(|v| v.as_str())
                .or_else(|| ch.get("ReplacementContent").and_then(|v| v.as_str()));
            if let (Some(t), Some(r)) = (tgt, rep) {
                if candidate.contains(t) {
                    candidate = candidate.replacen(t, r, 1);
                    changed = true;
                }
            }
        }
        if changed {
            new_text = Some(candidate);
        }
    } else if tool_name.to_ascii_lowercase().contains("delete")
        || tool_name.to_ascii_lowercase().contains("remove")
    {
        new_text = Some(String::new());
    }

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
    let out = similar::TextDiff::from_lines(&old_text, &new_str)
        .unified_diff()
        .context_radius(3)
        .header(&from_hdr, &to_hdr)
        .to_string();
    out.chars().take(20_000).collect()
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

/// Parse complete leaked `<tool_call>...</tool_call>` blocks (both Qwen/Hermes XML
/// `<function=name><parameter=k>v</parameter>...</function>` and JSON `{"name": ..., "arguments": ...}`)
/// when an upstream server's XML parser choked on large/nested arguments and leaked them into `text`.
/// Returns `(cleaned_text, recovered_openai_tool_calls)`.
pub fn extract_leaked_tool_calls(text: &str) -> (String, Vec<serde_json::Value>) {
    let low_all = text.to_ascii_lowercase();
    let has_tc = low_all.contains("<tool_call>");
    let has_bare_fn = low_all.contains("<function=") && low_all.contains("<parameter=");
    if !has_tc && !has_bare_fn {
        return (text.to_string(), Vec::new());
    }

    let mut recovered: Vec<serde_json::Value> = Vec::new();
    let mut remove_ranges: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    let fn_re = Regex::new(r"(?is)^<function=([^>\s]+)>").unwrap();
    let param_open_re = Regex::new(r"(?is)^\s*<parameter=([^>\s]+)>").unwrap();
    let param_close_re = Regex::new(r"(?is)^\s*</parameter>").unwrap();
    let fn_close_re = Regex::new(r"(?is)^\s*</function>").unwrap();
    let tc_close_re = Regex::new(r"(?is)^\s*</tool_call>").unwrap();
    let boundary_close_re =
        Regex::new(r"(?is)(</parameter>)\s*(?:<parameter=|</function>|</tool_call>|$)").unwrap();

    loop {
        let rem_low = text[cursor..].to_ascii_lowercase();
        let next_match = match (rem_low.find("<tool_call>"), rem_low.find("<function=")) {
            (Some(tc), Some(f)) => {
                if tc <= f {
                    Some((cursor + tc, true))
                } else {
                    Some((cursor + f, false))
                }
            }
            (Some(tc), None) => Some((cursor + tc, true)),
            (None, Some(f)) => Some((cursor + f, false)),
            (None, None) => None,
        };
        let Some((blk_start, is_tc_wrapped)) = next_match else {
            break;
        };
        let after_open = blk_start + if is_tc_wrapped { "<tool_call>".len() } else { 0 };
        let fallback_advance = blk_start + if is_tc_wrapped { "<tool_call>".len() } else { "<function=".len() };
        let tail = &text[after_open..];
        let tail_trim = tail.trim_start();
        let trim_offset = tail.len() - tail_trim.len();

        // Format B: JSON object <tool_call>{...}</tool_call>
        if is_tc_wrapped && tail_trim.starts_with('{') {
            if let Some(Ok(val)) = serde_json::Deserializer::from_str(tail_trim)
                .into_iter::<serde_json::Value>()
                .next()
            {
                let rest_after_ws = after_open + trim_offset;
                if let Some(rel_end) = text[rest_after_ws..].to_ascii_lowercase().find("</tool_call>") {
                    let blk_end = rest_after_ws + rel_end + "</tool_call>".len();
                    if let Some(name) = val.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        let args_val = val.get("arguments").cloned().unwrap_or_else(|| serde_json::json!({}));
                        let args_str = match args_val {
                            serde_json::Value::String(s) => s,
                            other => other.to_string(),
                        };
                        let id = format!("call_rec_{}", recovered.len() + 1);
                        recovered.push(serde_json::json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": args_str},
                        }));
                        remove_ranges.push((blk_start, blk_end));
                        cursor = blk_end;
                        continue;
                    }
                }
            }
            cursor = fallback_advance;
            continue;
        }

        // Format A: XML <function=NAME> ... <parameter=KEY>VAL</parameter> ... </function> [</tool_call>]
        let Some(fn_cap) = fn_re.captures(tail_trim) else {
            cursor = fallback_advance;
            continue;
        };
        let fn_name = fn_cap.get(1).map(|m| m.as_str().trim()).unwrap_or("").to_string();
        if fn_name.is_empty() {
            cursor = fallback_advance;
            continue;
        }

        let mut p_cursor = after_open + trim_offset + fn_cap.get(0).unwrap().end();
        let mut args_map = serde_json::Map::new();
        let mut parsed_fn_end: Option<usize> = None;

        loop {
            let rem = &text[p_cursor..];
            if let Some(fc) = fn_close_re.captures(rem) {
                parsed_fn_end = Some(p_cursor + fc.get(0).unwrap().end());
                break;
            }
            let Some(po) = param_open_re.captures(rem) else {
                break;
            };
            let key = po.get(1).unwrap().as_str().trim().to_string();
            let val_start = p_cursor + po.get(0).unwrap().end();
            let after_key = &text[val_start..];
            let after_trim = after_key.trim_start();
            let ws_before = after_key.len() - after_trim.len();

            let is_structured_key = matches!(
                key.as_str(),
                "Edits"
                    | "ReplacementChunks"
                    | "steps"
                    | "tasks"
                    | "Overwrite"
                    | "Append"
                    | "StartLine"
                    | "EndLine"
                    | "RunPersistent"
                    | "WaitMsBeforeAsync"
                    | "ReadOnly"
                    | "Terminate"
                    | "WaitDurationSeconds"
                    | "MatchPerLine"
                    | "mcp_servers"
            );

            let mut val_parsed_opt: Option<(serde_json::Value, usize)> = None;
            if is_structured_key && (after_trim.starts_with('[') || after_trim.starts_with('{')) {
                let mut de = serde_json::Deserializer::from_str(after_trim).into_iter::<serde_json::Value>();
                if let Some(Ok(v)) = de.next() {
                    let json_end_rel = val_start + ws_before + de.byte_offset();
                    if let Some(close_m) = param_close_re.find(&text[json_end_rel..]) {
                        val_parsed_opt = Some((v, json_end_rel + close_m.end()));
                    }
                }
            }
            if let Some((v, next_pos)) = val_parsed_opt {
                args_map.insert(key, v);
                p_cursor = next_pos;
                continue;
            }

            let Some(cm_cap) = boundary_close_re.captures(after_key) else {
                break;
            };
            let close_tag = cm_cap.get(1).unwrap();
            let raw_slice = &after_key[..close_tag.start()];
            let clean_str = raw_slice
                .strip_prefix("\r\n")
                .or_else(|| raw_slice.strip_prefix('\n'))
                .unwrap_or(raw_slice);
            let clean_str = clean_str
                .strip_suffix("\r\n")
                .or_else(|| clean_str.strip_suffix('\n'))
                .unwrap_or(clean_str);
            let final_val = if is_structured_key {
                serde_json::from_str::<serde_json::Value>(clean_str.trim())
                    .unwrap_or_else(|_| serde_json::Value::String(clean_str.to_string()))
            } else {
                serde_json::Value::String(clean_str.to_string())
            };
            args_map.insert(key, final_val);
            p_cursor = val_start + close_tag.end();
        }

        if let Some(mut blk_end) = parsed_fn_end {
            if is_tc_wrapped {
                if let Some(tc_m) = tc_close_re.find(&text[blk_end..]) {
                    blk_end += tc_m.end();
                }
            }
            let id = format!("call_rec_{}", recovered.len() + 1);
            recovered.push(serde_json::json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": fn_name,
                    "arguments": serde_json::Value::Object(args_map).to_string(),
                }
            }));
            remove_ranges.push((blk_start, blk_end));
            cursor = blk_end;
        } else {
            cursor = fallback_advance;
        }
    }

    if recovered.is_empty() {
        return (text.to_string(), Vec::new());
    }

    let mut cleaned = String::with_capacity(text.len());
    let mut prev = 0usize;
    for (s, e) in remove_ranges {
        if s > prev {
            cleaned.push_str(&text[prev..s]);
        }
        prev = e;
    }
    if prev < text.len() {
        cleaned.push_str(&text[prev..]);
    }
    (cleaned.trim().to_string(), recovered)
}

pub fn detect_leaked_tool_call(text: &str) -> Option<String> {
    let low = text.to_ascii_lowercase();
    let has_tc = low.contains("<tool_call>");
    let has_fn_param = low.contains("<function=") && low.contains("<parameter=");
    if !has_tc && !has_fn_param {
        return None;
    }
    if let Ok(re) = Regex::new(r"(?is)<function=([^>\s]+)>") {
        if let Some(m) = re.captures_iter(text).last() {
            return Some(m.get(1).map(|g| g.as_str().trim()).unwrap_or("tool").to_string());
        }
    }
    if let Ok(re_json) = Regex::new(r#"(?is)<tool_call>\s*\{[^}]*"name"\s*:\s*"([^"]+)""#) {
        if let Some(m) = re_json.captures_iter(text).last() {
            return Some(m.get(1).map(|g| g.as_str().trim()).unwrap_or("tool").to_string());
        }
    }
    Some("tool".to_string())
}

/// Truncate a string to at most `max_chars` characters (UTF-8 safe).
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

#[derive(Default)]
struct BgCmdState {
    done: bool,
    exit_code: Option<i32>,
    output: String,
    pid: Option<u32>,
}

struct BgTask {
    state: Arc<SyncMutex<BgCmdState>>,
    stdin: Arc<SyncMutex<Option<std::process::ChildStdin>>>,
}

/// Tracks background shell commands spawned by `run_command` so the agent loop can
/// auto-wait on them and query them later (ported from agy-local-web v5.0.6).
#[derive(Default, Clone)]
pub struct ShellPool {
    bg_tasks: Arc<SyncMutex<HashMap<String, Arc<BgTask>>>>,
    bg_counter: Arc<AtomicU64>,
}

impl ShellPool {
    pub fn new() -> Self {
        Self::default()
    }

    fn spawn_reader<R: std::io::Read + Send + 'static>(reader: R, state: Arc<SyncMutex<BgCmdState>>) {
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut lines = std::io::BufReader::new(reader).lines();
            loop {
                match lines.next() {
                    Some(Ok(line)) => {
                        let mut g = state.lock().unwrap();
                        if !g.output.is_empty() {
                            g.output.push('\n');
                        }
                        g.output.push_str(&line);
                    }
                    _ => break,
                }
            }
        });
    }

    /// Execute a shell command with wait-then-background semantics. Returns `(output_text,
    /// bg_id_when_still_running)`. Commands that finish within the wait window are returned
    /// synchronously; longer ones keep streaming in the background under a CommandId.
    pub fn run(&self, args: &serde_json::Value, workspace: &str) -> (String, Option<String>) {
        let cmd = args
            .get("CommandLine")
            .or_else(|| args.get("command"))
            .or_else(|| args.get("command_line"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if cmd.is_empty() {
            return ("Error: empty command".to_string(), None);
        }
        let cwd = args
            .get("Cwd")
            .or_else(|| args.get("cwd"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(workspace);
        let wait_ms = args
            .get("WaitMsBeforeAsync")
            .or_else(|| args.get("wait_ms"))
            .and_then(|v| v.as_u64())
            .unwrap_or(45_000)
            .clamp(200, 180_000);

        let bg_id = format!("bg_{}", self.bg_counter.fetch_add(1, Ordering::SeqCst));
        let state = Arc::new(SyncMutex::new(BgCmdState::default()));
        let stdin_slot: Arc<SyncMutex<Option<std::process::ChildStdin>>> =
            Arc::new(SyncMutex::new(None));

        let mut child_cmd = if cfg!(windows) {
            let mut c = StdCommand::new("cmd.exe");
            c.args(["/C", &cmd]);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                c.creation_flags(CREATE_NO_WINDOW);
            }
            c
        } else {
            let mut c = StdCommand::new("sh");
            c.args(["-c", &cmd]);
            c
        };
        child_cmd
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match child_cmd.spawn() {
            Ok(ch) => ch,
            Err(e) => return (format!("Error spawning command: {e}"), None),
        };
        let pid = child.id();
        state.lock().unwrap().pid = Some(pid);
        if let Some(stdin) = child.stdin.take() {
            *stdin_slot.lock().unwrap() = Some(stdin);
        }
        if let Some(out) = child.stdout.take() {
            Self::spawn_reader(out, state.clone());
        }
        if let Some(err) = child.stderr.take() {
            Self::spawn_reader(err, state.clone());
        }

        self.bg_tasks
            .lock()
            .unwrap()
            .insert(bg_id.clone(), Arc::new(BgTask { state: state.clone(), stdin: stdin_slot }));

        // Reaper thread: wait for exit, record status, release the stdin handle.
        {
            let tasks = self.bg_tasks.clone();
            let state2 = state.clone();
            let id2 = bg_id.clone();
            std::thread::spawn(move || {
                let status = child.wait();
                let mut g = state2.lock().unwrap();
                g.done = true;
                g.exit_code = status.ok().and_then(|s| s.code());
                drop(g);
                if let Some(task) = tasks.lock().unwrap().get(&id2).cloned() {
                    *task.stdin.lock().unwrap() = None;
                }
            });
        }

        // Wait up to wait_ms for completion.
        let deadline = std::time::Instant::now() + Duration::from_millis(wait_ms);
        loop {
            {
                let g = state.lock().unwrap();
                if g.done {
                    let code = g.exit_code.unwrap_or(-1);
                    let mut text = format!("Command exited with status {code}.\n");
                    if g.output.is_empty() {
                        text.push_str("(no output)");
                    } else {
                        text.push_str(&truncate_chars(&g.output, 32_000));
                    }
                    return (text, None);
                }
            }
            if std::time::Instant::now() >= deadline {
                let g = state.lock().unwrap();
                let preview = truncate_chars(&g.output, 16_000);
                return (
                    format!(
                        "Command still running in background (CommandId: {bg_id}). Use `command_status` to check progress.\nOutput so far:\n{preview}"
                    ),
                    None,
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Poll a background command's state, optionally waiting up to `wait_secs` for completion.
    pub fn command_status(&self, args: &serde_json::Value) -> String {
        let id = args
            .get("CommandId")
            .or_else(|| args.get("command_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() {
            return "Error: CommandId is required".to_string();
        }
        let Some(task) = self.bg_tasks.lock().unwrap().get(&id).cloned() else {
            return format!("unknown CommandId '{id}'");
        };
        let state = task.state.clone();
        let wait_secs = args
            .get("WaitDurationSeconds")
            .or_else(|| args.get("wait_duration_seconds"))
            .and_then(|v| v.as_u64())
            .unwrap_or(15)
            .min(120);
        if wait_secs > 0 {
            let deadline = std::time::Instant::now() + Duration::from_secs(wait_secs);
            while std::time::Instant::now() < deadline {
                {
                    let g = state.lock().unwrap();
                    if g.done {
                        let code = g.exit_code.unwrap_or(-1);
                        let mut out = format!("Status: done (exit code {code})\n");
                        if g.output.is_empty() {
                            out.push_str("(no output)");
                        } else {
                            out.push_str(&truncate_chars(&g.output, 24_000));
                        }
                        return out;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let g = state.lock().unwrap();
        let mut out = if g.done {
            format!("Status: done (exit code {})\n", g.exit_code.unwrap_or(-1))
        } else {
            "Status: still running\n".to_string()
        };
        if g.output.is_empty() {
            out.push_str("(no output)");
        } else {
            out.push_str(&truncate_chars(&g.output, 24_000));
        }
        out
    }

    /// Send stdin input to (or terminate) a background command.
    pub fn send_command_input(&self, args: &serde_json::Value) -> String {
        let id = args
            .get("CommandId")
            .or_else(|| args.get("command_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() {
            return "Error: CommandId is required".to_string();
        }
        let input = args.get("Input").and_then(|v| v.as_str()).unwrap_or("");
        let terminate = args
            .get("Terminate")
            .or_else(|| args.get("terminate"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let Some(task) = self.bg_tasks.lock().unwrap().get(&id).cloned() else {
            return format!("unknown CommandId '{id}'");
        };
        if terminate {
            self.terminate_bg(&id);
            return format!("Terminated command {id}.");
        }
        let mut wrote = false;
        if let Some(stdin) = task.stdin.lock().unwrap().as_mut() {
            use std::io::Write;
            let _ = stdin.write_all(input.as_bytes());
            let _ = stdin.flush();
            wrote = true;
        }
        if wrote {
            return format!("Sent {} bytes to command {id}.", input.len());
        }
        format!("Command {id} stdin is closed.")
    }

    pub fn bg_status_snapshot(&self, id: &str) -> Option<(bool, Option<i32>, String)> {
        let task = self.bg_tasks.lock().unwrap().get(id).cloned()?;
        let g = task.state.lock().unwrap();
        Some((g.done, g.exit_code, truncate_chars(&g.output, 24_000)))
    }

    pub fn terminate_bg(&self, id: &str) {
        let Some(task) = self.bg_tasks.lock().unwrap().get(id).cloned() else {
            return;
        };
        let mut g = task.state.lock().unwrap();
        if !g.done {
            if let Some(pid) = g.pid {
                #[cfg(windows)]
                {
                    let _ = StdCommand::new("taskkill")
                        .args(["/PID", &pid.to_string(), "/T", "/F"])
                        .status();
                }
                #[cfg(not(windows))]
                {
                    let _ = StdCommand::new("kill").arg("-TERM").arg(pid.to_string()).status();
                }
            }
            g.done = true;
            g.exit_code = Some(-1);
        }
    }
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
                "description": "Execute a shell command in the active workspace directory. Waits up to WaitMsBeforeAsync ms for completion, then keeps long-running commands in the background and returns a CommandId to poll with `command_status`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "Shell command to execute"},
                        "Cwd": {"type": "string", "description": "Optional working directory override"},
                        "WaitMsBeforeAsync": {"type": "integer", "description": "Milliseconds to wait synchronously (200-180000, default 45000). For long builds/tests, poll `command_status` until Status is `done` before finishing."}
                    },
                    "required": ["command"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "command_status",
                "description": "Check status and wait for output of a background run_command by CommandId. Always wait until Status is `done` for test/build commands.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string"},
                        "WaitDurationSeconds": {"type": "integer", "description": "Seconds to wait for completion (default 15, max 120)"}
                    },
                    "required": ["CommandId"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "send_command_input",
                "description": "Send stdin input or terminate a running background command.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string"},
                        "Input": {"type": "string"},
                        "Terminate": {"type": "boolean"}
                    },
                    "required": ["CommandId"]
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
            use std::os::windows::process::CommandExt;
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
    shell_pool: &ShellPool,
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
        "run_command" | "command_status" | "send_command_input" => {
            let pool = shell_pool.clone();
            let args_owned = args.clone();
            let ws_str = workspace.to_string_lossy().to_string();
            let nm = name.to_string();
            let out = tokio::task::spawn_blocking(move || match nm.as_str() {
                "run_command" => {
                    let (text, _bg) = pool.run(&args_owned, &ws_str);
                    text
                }
                "command_status" => pool.command_status(&args_owned),
                _ => pool.send_command_input(&args_owned),
            })
            .await
            .unwrap_or_else(|e| format!("Shell pool task failed: {e}"));
            ToolExecResult { output: out, file_change: None }
        }
        other => ToolExecResult {
            output: format!("Unknown tool '{}'", other),
            file_change: None,
        },
    }
}
