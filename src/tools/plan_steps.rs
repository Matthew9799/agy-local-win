//! Live persisted plan-steps checklist parsing, index-based CRUD application, and formatting.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanStep {
    pub title: String,
    pub status: String,
}

pub fn step_to_json(s: &PlanStep) -> Value {
    json!({"title": s.title, "status": s.status})
}

/// Normalize a raw status string (case/synonym tolerant) into one of
/// the five canonical statuses (`pending`, `in_progress`, `done`, `skipped`, `failed`).
pub fn normalize_step_status(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    match s.as_str() {
        "completed" | "complete" | "finished" | "ok" | "done" => "done".to_string(),
        "running" | "active" | "working" | "current" | "in_progress" => "in_progress".to_string(),
        "skipped" | "skip" | "cancelled" | "canceled" => "skipped".to_string(),
        "error" | "errored" | "failed" => "failed".to_string(),
        "pending" | "" => "pending".to_string(),
        _ => "pending".to_string(),
    }
}

/// A plan row counts as complete once the turn settles, even if the settle
/// status was `"cancelled"` (the UI renders cancelled rows distinctly).
pub fn is_complete_step_status(status: &str) -> bool {
    matches!(status, "done" | "skipped" | "failed" | "cancelled")
}

/// Normalize a JSON steps array (or JSON-encoded string) into at most 12 `PlanStep`s,
/// keeping at most one `in_progress` row.
pub fn normalize_steps(raw: &Value) -> Vec<PlanStep> {
    let parsed: Option<Value>;
    let arr = match raw {
        Value::String(s) => {
            parsed = serde_json::from_str::<Value>(s).ok();
            parsed.as_ref().and_then(|v| v.as_array())
        }
        Value::Array(a) => Some(a),
        _ => None,
    };
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut active_seen = 0usize;
    let mut out = Vec::new();
    for item in items.iter().take(12) {
        if let Some(s) = item.as_str() {
            let title: String = s.trim().chars().take(160).collect();
            if !title.is_empty() {
                out.push(PlanStep {
                    title,
                    status: "pending".to_string(),
                });
            }
            continue;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let title_raw = obj
            .get("title")
            .or_else(|| obj.get("step"))
            .or_else(|| obj.get("label"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let title: String = title_raw.chars().take(160).collect();
        if title.is_empty() {
            continue;
        }
        let mut st = normalize_step_status(
            obj.get("status").and_then(|v| v.as_str()).unwrap_or("pending"),
        );
        if st == "in_progress" {
            if active_seen >= 1 {
                st = "pending".to_string();
            } else {
                active_seen += 1;
            }
        }
        out.push(PlanStep { title, status: st });
    }
    out
}

/// One row operation on the persisted task card keyed by 1-based `index`.
#[derive(Debug, Clone)]
pub struct StepOp {
    pub kind: StepOpKind,
    pub index: Option<usize>,
    pub title: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOpKind {
    Add,
    Update,
    Delete,
}

/// Parse `update_steps` arguments into ordered row operations.
/// Accepts both explicit `operations` and legacy `steps` arrays.
pub fn parse_step_operations(args: &Value) -> Vec<StepOp> {
    let ops_val = args
        .get("operations")
        .or_else(|| args.get("Operations"))
        .or_else(|| args.get("ops"))
        .or_else(|| args.get("steps"))
        .or_else(|| args.get("Steps"))
        .cloned();
    let ops_val = match ops_val {
        Some(Value::String(s)) => serde_json::from_str::<Value>(&s).ok(),
        other => other,
    };
    let Some(Value::Array(items)) = ops_val else {
        return Vec::new();
    };
    let mut ops = Vec::new();
    for item in items.iter().take(64) {
        if let Some(s) = item.as_str() {
            let title: String = s.trim().chars().take(160).collect();
            if !title.is_empty() {
                ops.push(StepOp {
                    kind: StepOpKind::Update,
                    index: None,
                    title: Some(title),
                    status: Some("pending".to_string()),
                });
            }
            continue;
        }
        let Some(obj) = item.as_object() else { continue };
        let kind_raw = obj
            .get("op")
            .or_else(|| obj.get("operation"))
            .or_else(|| obj.get("action"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let index = obj
            .get("index")
            .or_else(|| obj.get("Index"))
            .and_then(|v| v.as_i64())
            .map(|n| {
                if n >= 1 {
                    (n - 1) as usize
                } else {
                    usize::MAX
                }
            });
        let title = obj
            .get("title")
            .or_else(|| obj.get("Title"))
            .or_else(|| obj.get("step"))
            .and_then(|v| v.as_str())
            .map(|t| t.trim().chars().take(160).collect::<String>())
            .filter(|t| !t.is_empty());
        let status = obj
            .get("status")
            .or_else(|| obj.get("Status"))
            .and_then(|v| v.as_str())
            .map(normalize_step_status);
        let kind = match kind_raw.as_str() {
            "add" | "create" | "insert" | "new" => StepOpKind::Add,
            "delete" | "remove" | "rm" => StepOpKind::Delete,
            _ => StepOpKind::Update,
        };
        ops.push(StepOp { kind, index, title, status });
    }
    ops
}

/// Apply parsed row operations to the current plan, deterministically.
/// Supports full-card replacement when all ops are index-less updates (except a single title-matching row),
/// plus 1-based `add` / `update` / `delete` mutations preserving at most one `in_progress` row.
pub fn apply_step_operations(existing: &[PlanStep], ops: &[StepOp]) -> (Vec<PlanStep>, Option<String>) {
    let find_by_title = |rows: &[PlanStep], title: &str| -> Option<usize> {
        let needle = title.trim();
        if needle.is_empty() {
            return None;
        }
        rows.iter()
            .position(|r| r.title.trim().eq_ignore_ascii_case(needle))
    };

    let single_title_match = ops.len() == 1
        && !existing.is_empty()
        && ops[0].index.is_none()
        && ops[0].kind == StepOpKind::Update
        && ops[0]
            .title
            .as_deref()
            .and_then(|t| find_by_title(existing, t))
            .is_some();

    let full_card = !ops.is_empty()
        && !single_title_match
        && ops.iter().all(|o| o.index.is_none() && o.kind == StepOpKind::Update);
    if full_card {
        let mut rows = Vec::new();
        for o in ops.iter().take(12) {
            let title = o.title.clone().unwrap_or_default();
            if title.is_empty() {
                continue;
            }
            let status = o.status.clone().unwrap_or_else(|| "pending".to_string());
            rows.push(PlanStep { title, status });
        }
        if !rows.is_empty() {
            return (
                cap_one_active(rows),
                Some("Plan replaced via full-card update.".to_string()),
            );
        }
    }

    let mut rows = existing.to_vec();
    let mut notes: Vec<String> = Vec::new();
    let mut last_activated: Option<usize> = None;

    for o in ops {
        match o.kind {
            StepOpKind::Add => {
                if rows.len() >= 12 {
                    notes.push("Add skipped: plan already at 12-row maximum.".to_string());
                    continue;
                }
                let title = o.title.clone().unwrap_or_default();
                if title.is_empty() {
                    notes.push("Add skipped: missing title.".to_string());
                    continue;
                }
                if o.index == Some(usize::MAX) {
                    notes.push("Add skipped: index must be >= 1 (1-based).".to_string());
                    continue;
                }
                let status = o.status.clone().unwrap_or_else(|| "pending".to_string());
                let is_active = status == "in_progress";
                let row = PlanStep { title, status };
                let inserted_at = match o.index {
                    Some(i) if i <= rows.len() => {
                        rows.insert(i, row);
                        if let Some(la) = last_activated {
                            if i <= la {
                                last_activated = Some(la + 1);
                            }
                        }
                        i
                    }
                    _ => {
                        rows.push(row);
                        rows.len() - 1
                    }
                };
                if is_active {
                    last_activated = Some(inserted_at);
                }
            }
            StepOpKind::Update => {
                let idx = match o.index {
                    Some(i) => Some(i),
                    None => o.title.as_deref().and_then(|t| find_by_title(&rows, t)),
                };
                let Some(i) = idx else {
                    notes.push("Update skipped: missing index (1-based).".to_string());
                    continue;
                };
                if i == usize::MAX {
                    notes.push("Update skipped: index must be >= 1 (1-based).".to_string());
                    continue;
                }
                if i >= rows.len() {
                    notes.push(format!(
                        "Update skipped: index {} out of range (plan has {} rows).",
                        i + 1,
                        rows.len()
                    ));
                    continue;
                }
                if let Some(t) = &o.title {
                    if !t.is_empty() {
                        rows[i].title = t.clone();
                    }
                }
                if let Some(st) = &o.status {
                    rows[i].status = st.clone();
                    if st == "in_progress" {
                        last_activated = Some(i);
                    } else if last_activated == Some(i) {
                        last_activated = None;
                    }
                }
                if o.title.is_none() && o.status.is_none() {
                    notes.push(format!(
                        "Update skipped: index {} carried no title or status.",
                        i + 1
                    ));
                }
            }
            StepOpKind::Delete => {
                let idx = match o.index {
                    Some(i) => Some(i),
                    None => o.title.as_deref().and_then(|t| find_by_title(&rows, t)),
                };
                let Some(i) = idx else {
                    notes.push("Delete skipped: missing index (1-based).".to_string());
                    continue;
                };
                if i == usize::MAX {
                    notes.push("Delete skipped: index must be >= 1 (1-based).".to_string());
                    continue;
                }
                if i < rows.len() {
                    rows.remove(i);
                    last_activated = match last_activated {
                        Some(la) if la == i => None,
                        Some(la) if la > i => Some(la - 1),
                        other => other,
                    };
                } else {
                    notes.push(format!("Delete skipped: index {} out of range.", i + 1));
                }
            }
        }
    }
    let rows = cap_one_active_prefer(rows, last_activated);
    let note = if notes.is_empty() { None } else { Some(notes.join(" ")) };
    (rows, note)
}

/// Auto-start the next `pending` step when no row is `in_progress`,
/// returning its real 1-based index and title.
pub fn auto_start_next_pending_step(rows: &[PlanStep]) -> (Vec<PlanStep>, Option<(usize, String)>) {
    let any_active = rows.iter().any(|s| s.status == "in_progress");
    if any_active {
        return (rows.to_vec(), None);
    }
    let Some(first) = rows.iter().position(|s| s.status == "pending") else {
        return (rows.to_vec(), None);
    };
    let mut out = rows.to_vec();
    out[first].status = "in_progress".to_string();
    let title = out[first].title.clone();
    (
        out,
        if title.is_empty() {
            None
        } else {
            Some((first + 1, title))
        },
    )
}

/// Auto-start the first `pending` step (retained for callers needing title-only result).
pub fn auto_start_first_step(rows: &[PlanStep]) -> (Vec<PlanStep>, Option<String>) {
    let (out, started) = auto_start_next_pending_step(rows);
    (out, started.map(|(_, t)| t))
}

fn cap_one_active_prefer(mut rows: Vec<PlanStep>, preferred: Option<usize>) -> Vec<PlanStep> {
    let active: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, s)| s.status == "in_progress")
        .map(|(i, _)| i)
        .collect();
    if active.len() <= 1 {
        return rows;
    }
    let keep = preferred
        .filter(|p| active.contains(p))
        .unwrap_or_else(|| *active.last().unwrap());
    for idx in active {
        if idx != keep {
            rows[idx].status = if idx < keep {
                "done".to_string()
            } else {
                "pending".to_string()
            };
        }
    }
    rows
}

fn cap_one_active(rows: Vec<PlanStep>) -> Vec<PlanStep> {
    cap_one_active_prefer(rows, None)
}

/// v5.5.2: concise mid-turn drift nudge appended at the tail of a tool result
/// (KV-cache safe) when `stale_turns >= 2` tool-calling steps have elapsed with
/// open plan steps and no `update_steps` call. Threshold tightened 3->2 (web
/// v5.5.2): the reminder names the active step as a hard constraint ("STAY ON
/// STEP N") and appends the full numbered card so ordering drift is visible at
/// the call site.
pub fn format_plan_sync_reminder(steps: &[PlanStep], stale_turns: u32) -> Option<String> {
    if steps.is_empty() || stale_turns < 2 {
        return None;
    }
    let total = steps.len();
    if let Some((idx, s)) = steps
        .iter()
        .enumerate()
        .find(|(_, s)| s.status == "in_progress")
    {
        return Some(format!(
            "[Plan sync: STAY ON STEP {}/{} (\"{}\") — it has been in_progress for {} tool steps without an update. The card row order IS the mandated execution order: do not begin work for any `pending` step while this step is not `done`. If you finished it or moved to another stage, call `update_steps` NOW in parallel with your next tool call so the live task card stays accurate.\nCurrent card:\n{}]",
            idx + 1,
            total,
            s.title,
            stale_turns,
            format_plan_status(steps)
        ));
    }
    if let Some((idx, s)) = steps
        .iter()
        .enumerate()
        .find(|(_, s)| s.status == "pending")
    {
        return Some(format!(
            "[Plan sync: Step {}/{} (\"{}\") is still pending. Call `update_steps` in parallel with your next tool call to keep the live task card up to date.]",
            idx + 1,
            total,
            s.title
        ));
    }
    None
}

/// Full-card reconciler forwarding through `apply_step_operations`.
pub fn reconcile_plan(existing: &[PlanStep], incoming: &[PlanStep]) -> (Vec<PlanStep>, Option<String>) {
    if incoming.is_empty() {
        return (existing.to_vec(), None);
    }
    let ops: Vec<StepOp> = incoming
        .iter()
        .map(|inc| StepOp {
            kind: StepOpKind::Update,
            index: None,
            title: Some(inc.title.clone()),
            status: Some(normalize_step_status(&inc.status)),
        })
        .collect();
    apply_step_operations(existing, &ops)
}

/// Settle any `in_progress` steps in-place at the end of a turn.
pub fn finalize_steps(steps: &mut [PlanStep], turn_errored: bool) {
    let replacement = if turn_errored { "failed" } else { "done" };
    for s in steps.iter_mut() {
        if s.status == "in_progress" {
            s.status = replacement.to_string();
        }
    }
}

/// Settle `in_progress` steps in a JSON slice based on explicit final status (`cancelled` / `error` / `done`).
pub fn finalize_steps_json(steps: &[Value], final_status: &str) -> Vec<Value> {
    if steps.is_empty() {
        return Vec::new();
    }
    let replacement = match final_status {
        "cancelled" => "cancelled",
        "error" => "failed",
        _ => "done",
    };
    steps
        .iter()
        .map(|s| {
            let title = s.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let mut st = s.get("status").and_then(|v| v.as_str()).unwrap_or("pending");
            if st == "in_progress" {
                st = replacement;
            }
            json!({"title": title, "status": st})
        })
        .collect()
}

/// Human-readable rendering of the persisted plan for the `get_steps` tool result.
pub fn format_plan_status(steps: &[PlanStep]) -> String {
    if steps.is_empty() {
        return "No plan has been declared for this conversation yet. Call `update_steps` first when starting multi-stage work.".to_string();
    }
    let total = steps.len();
    let done = steps.iter().filter(|s| s.status == "done").count();
    let open = steps
        .iter()
        .filter(|s| !is_complete_step_status(&s.status))
        .count();
    let mut lines = vec![format!(
        "Persisted plan for this conversation — {done}/{total} steps done, {open} still open (authoritative state from the database):"
    )];
    for (i, s) in steps.iter().enumerate() {
        let icon = match s.status.as_str() {
            "done" => "[x]",
            "in_progress" => "[>]",
            "failed" => "[!]",
            "skipped" | "cancelled" => "[-]",
            _ => "[ ]",
        };
        lines.push(format!("{}. {} {icon} {}", i + 1, s.title, s.status));
    }
    lines.push("Reference these 1-based indexes in `update_steps` operations (add/update/delete). The card is persisted and fully editable — you may add, rename, reorder, or delete rows at any time.".to_string());
    lines.join("\n")
}
