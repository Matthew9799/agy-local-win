use crate::config::ensure_within_workspace;
use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanStep {
    pub title: String,
    pub status: String,
}

static LEAKED_RE: OnceLock<Regex> = OnceLock::new();

pub fn leaked_tool_regex() -> &'static Regex {
    LEAKED_RE.get_or_init(|| {
        Regex::new(r"(?is)<tool_call>\s*(?:<function=([^>\s]+)>)?[\s\S]*?(?:</tool_call>|$)")
            .expect("valid regex")
    })
}

pub fn detect_leaked_tool_call(text: &str) -> Option<String> {
    if !text.to_lowercase().contains("<tool_call>") {
        return None;
    }
    let last = leaked_tool_regex().captures_iter(text).last()?;
    let full = last.get(0)?;
    if text.len().saturating_sub(full.end()) > 160 {
        return None;
    }
    let fn_name = last
        .get(1)
        .map(|m| m.as_str().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "tool".to_string());
    Some(fn_name)
}

pub fn normalize_steps(raw: &Value, max_in_progress: usize) -> Vec<PlanStep> {
    let arr = match raw {
        Value::Array(a) => a.clone(),
        Value::String(s) => serde_json::from_str::<Vec<Value>>(s).unwrap_or_default(),
        _ => return Vec::new(),
    };
    let cap = max_in_progress.max(1);
    let mut active_seen = 0usize;
    let mut out = Vec::new();
    for item in arr.into_iter().take(12) {
        let (title, raw_status) = if let Some(s) = item.as_str() {
            (s.trim().to_string(), "pending".to_string())
        } else if let Some(obj) = item.as_object() {
            let t = obj
                .get("title")
                .or_else(|| obj.get("step"))
                .or_else(|| obj.get("label"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let st = obj
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("pending")
                .trim()
                .to_lowercase()
                .replace('-', "_")
                .replace(' ', "_");
            (t, st)
        } else {
            continue;
        };
        if title.is_empty() {
            continue;
        }
        let mut st = match raw_status.as_str() {
            "completed" | "complete" | "finished" | "ok" | "done" => "done",
            "running" | "active" | "working" | "current" | "in_progress" => "in_progress",
            "error" | "errored" | "failed" => "failed",
            "skipped" => "skipped",
            _ => "pending",
        }
        .to_string();
        if st == "in_progress" {
            if active_seen >= cap {
                st = "pending".to_string();
            } else {
                active_seen += 1;
            }
        }
        out.push(PlanStep {
            title: title.chars().take(160).collect(),
            status: st,
        });
    }
    out
}

pub fn finalize_steps(steps: &[PlanStep], final_status: &str) -> Vec<PlanStep> {
    let repl = if final_status == "error" || final_status == "cancelled" {
        "failed"
    } else {
        "done"
    };
    steps
        .iter()
        .map(|s| PlanStep {
            title: s.title.clone(),
            status: if s.status == "in_progress" {
                repl.to_string()
            } else {
                s.status.clone()
            },
        })
        .collect()
}

/// OpenAI function-calling tool definitions registered on every turn.
pub fn openai_tool_definitions() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "update_steps",
                "description": "Show the user a live multi-step checklist of stages you are carrying out. Mark ONLY ONE step 'in_progress' at a time when working solo.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "steps": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "title": { "type": "string" },
                                    "status": { "type": "string", "enum": ["pending", "in_progress", "done", "skipped", "failed"] }
                                },
                                "required": ["title", "status"]
                            }
                        }
                    },
                    "required": ["steps"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "view_file",
                "description": "Read a slice of a text file with line numbers.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "default": 1 },
                        "end_line": { "type": "integer", "default": 400 }
                    },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Alias of view_file. Read a slice of a text file with line numbers.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "default": 1 },
                        "end_line": { "type": "integer", "default": 400 }
                    },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "list_directory",
                "description": "List files and folders inside a directory.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "default": "." }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "search_directory",
                "description": "Search text files in a directory for a substring or regex pattern.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "path": { "type": "string", "default": "." }
                    },
                    "required": ["query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "create_file",
                "description": "Create or overwrite a file with the given content.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "Replace exact Target text with Replacement text in a file.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "target": { "type": "string" },
                        "replacement": { "type": "string" }
                    },
                    "required": ["path", "target", "replacement"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "Execute a shell command (PowerShell on Windows, bash on Linux/macOS) in the active workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" }
                    },
                    "required": ["command"]
                }
            }
        }
    ])
}

pub async fn execute_tool(
    name: &str,
    args: &Value,
    workspace: &Path,
    allow_outside_reads: bool,
) -> Result<String> {
    match name.to_lowercase().as_str() {
        "update_steps" => Ok("Steps updated.".to_string()),
        "view_file" | "read_file" => {
            let raw_p = args
                .get("path")
                .or_else(|| args.get("Path"))
                .or_else(|| args.get("file_path"))
                .or_else(|| args.get("AbsolutePath"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if raw_p.is_empty() {
                anyhow::bail!("path is required");
            }
            let rp = ensure_within_workspace(Path::new(raw_p), workspace, allow_outside_reads)?;
            let start = args
                .get("start_line")
                .or_else(|| args.get("StartLine"))
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .max(1) as usize;
            let end = args
                .get("end_line")
                .or_else(|| args.get("EndLine"))
                .and_then(|v| v.as_u64())
                .unwrap_or((start + 399) as u64)
                .min((start + 799) as u64) as usize;
            let text = std::fs::read_to_string(&rp)?;
            let lines: Vec<&str> = text.lines().collect();
            let total = lines.len();
            let slice = &lines[(start - 1).min(total)..end.min(total)];
            let mut out = format!("Showing lines {}-{} of {} ({})\n", start, end.min(total), total, rp.display());
            for (i, ln) in slice.iter().enumerate() {
                out.push_str(&format!("{}: {}\n", start + i, ln));
                if out.len() > 44_000 {
                    out.push_str("...[truncated]...\n");
                    break;
                }
            }
            Ok(out)
        }
        "list_directory" | "list_dir" => {
            let raw_p = args.get("path").or_else(|| args.get("Path")).and_then(|v| v.as_str()).unwrap_or(".");
            let rp = ensure_within_workspace(Path::new(raw_p), workspace, allow_outside_reads)?;
            let mut items = Vec::new();
            for entry in std::fs::read_dir(&rp)?.flatten() {
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                items.push(format!("{}{}", entry.file_name().to_string_lossy(), if is_dir { "/" } else { "" }));
            }
            items.sort();
            Ok(items.join("\n"))
        }
        "search_directory" | "search_dir" | "grep_search" => {
            let query = args.get("query").or_else(|| args.get("Query")).and_then(|v| v.as_str()).unwrap_or("");
            let raw_p = args.get("path").or_else(|| args.get("Path")).and_then(|v| v.as_str()).unwrap_or(".");
            let rp = ensure_within_workspace(Path::new(raw_p), workspace, allow_outside_reads)?;
            let mut hits = Vec::new();
            for entry in walkdir::WalkDir::new(&rp).max_depth(6).into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path();
                if p.to_string_lossy().contains(".git") || p.to_string_lossy().contains("target") {
                    continue;
                }
                if let Ok(content) = std::fs::read_to_string(p) {
                    for (idx, line) in content.lines().enumerate() {
                        if line.contains(query) {
                            hits.push(format!("{}:{}: {}", p.display(), idx + 1, line.chars().take(180).collect::<String>()));
                            if hits.len() >= 60 {
                                return Ok(hits.join("\n"));
                            }
                        }
                    }
                }
            }
            Ok(if hits.is_empty() { "No matches found.".to_string() } else { hits.join("\n") })
        }
        "create_file" | "write_file" => {
            let raw_p = args.get("path").or_else(|| args.get("Path")).and_then(|v| v.as_str()).unwrap_or("");
            let content = args.get("content").or_else(|| args.get("Content")).and_then(|v| v.as_str()).unwrap_or("");
            let rp = ensure_within_workspace(Path::new(raw_p), workspace, false)?;
            if let Some(parent) = rp.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&rp, content)?;
            Ok(format!("Wrote {} bytes to {}", content.len(), rp.display()))
        }
        "edit_file" => {
            let raw_p = args.get("path").or_else(|| args.get("Path")).and_then(|v| v.as_str()).unwrap_or("");
            let target = args.get("target").or_else(|| args.get("Target")).and_then(|v| v.as_str()).unwrap_or("");
            let repl = args.get("replacement").or_else(|| args.get("Replacement")).and_then(|v| v.as_str()).unwrap_or("");
            let rp = ensure_within_workspace(Path::new(raw_p), workspace, false)?;
            let cur = std::fs::read_to_string(&rp)?;
            if !cur.contains(target) {
                anyhow::bail!("Target text not found in {}", rp.display());
            }
            let updated = cur.replace(target, repl);
            std::fs::write(&rp, updated)?;
            Ok(format!("Updated {}", rp.display()))
        }
        "run_command" => {
            let cmd_str = args
                .get("command")
                .or_else(|| args.get("CommandLine"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if cmd_str.trim().is_empty() {
                anyhow::bail!("command is required");
            }
            let out = if cfg!(windows) {
                Command::new("powershell")
                    .args(["-NoProfile", "-Command", cmd_str])
                    .current_dir(workspace)
                    .output()
                    .await?
            } else {
                Command::new("/bin/bash")
                    .args(["-lc", cmd_str])
                    .current_dir(workspace)
                    .output()
                    .await?
            };
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = format!(
                "exit_code: {}\n{}{}",
                out.status.code().unwrap_or(-1),
                stdout,
                if stderr.is_empty() { String::new() } else { format!("\nSTDERR:\n{}", stderr) }
            );
            Ok(combined.chars().take(24_000).collect())
        }
        other => anyhow::bail!("Unknown tool: {}", other),
    }
}
