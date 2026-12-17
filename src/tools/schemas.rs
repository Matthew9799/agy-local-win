//! OpenAI function-calling schemas for native agent tools.

use serde_json::{json, Value};

fn fn_schema(name: &str, desc: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": desc,
            "parameters": parameters
        }
    })
}

pub fn builtin_tool_schemas(
    read_only: bool,
    enable_subagents: bool,
    enable_ask_user: bool,
    orchestrator_only: bool,
    mcp_tools: &[crate::mcp::McpToolSpec],
) -> Vec<Value> {
    let delegate_only = orchestrator_only && enable_subagents;
    let mut tools = Vec::new();
    // Port of agy-local-web v5.5.8+ (26dfb39/ef70d51): advertise the eager MCP
    // tool schemas discovered for this turn alongside the builtins. Empty slice
    // = no MCP tools attached (pre-port behavior). Read-only and
    // orchestrator-only modes never see MCP tools (mirrors the web policy).
    if !read_only && !delegate_only {
        for mt in mcp_tools {
            tools.push(mt.openai_schema.clone());
        }
    }
    if !delegate_only {
        tools.extend([
            fn_schema(
                "read_file",
                "Read a text file by line range. Returns at most 800 lines per call (default: 400 lines from StartLine). Page through large files with StartLine/EndLine instead of re-reading from the top; use search_directory first to locate the relevant lines. Also accepts alias view_file.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File path to read (workspace-relative or absolute)"},
                        "StartLine": {"type": "integer", "description": "1-based start line (default 1)"},
                        "EndLine": {"type": "integer", "description": "1-based inclusive end line (default: StartLine + 399; capped at StartLine + 799)"}
                    },
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "list_directory",
                "List the immediate entries of one directory (non-recursive; subdirectories first; first 400 entries). Use find_file for recursive name lookups.",
                json!({
                    "type": "object",
                    "properties": {
                        "DirectoryPath": {"type": "string", "description": "Directory path to list (defaults to workspace root)"}
                    }
                }),
            ),
            fn_schema(
                "find_file",
                "Find files/directories by NAME (substring or glob) recursively under a root path. Skips .git, node_modules, target and __pycache__. To search file CONTENTS use search_directory.",
                json!({
                    "type": "object",
                    "properties": {
                        "SearchDirectory": {"type": "string", "description": "Root directory to search"},
                        "Pattern": {"type": "string", "description": "Filename substring or glob, e.g. `*.rs` or `schema`"}
                    },
                    "required": ["Pattern"]
                }),
            ),
            fn_schema(
                "search_directory",
                "Search file CONTENTS line by line with a regex (falls back to a literal match if the pattern is not valid regex). Returns up to 150 matches as `path:line:text` (lines truncated to 240 chars); skips .git, node_modules, target, __pycache__, binary files and files over 1 MB. Narrow SearchPath or make Query more specific if results are truncated.",
                json!({
                    "type": "object",
                    "properties": {
                        "SearchPath": {"type": "string", "description": "Directory or single file to search (defaults to the workspace root)"},
                        "Query": {"type": "string", "description": "Regex or literal text to find (matched per line)"},
                        "MatchPerLine": {"type": "boolean", "description": "Accepted for compatibility; results are always one line per match."}
                    },
                    "required": ["Query"]
                }),
            ),
        ]);
    }
    tools.extend([
        fn_schema(
            "update_steps",
            "Create or update the live persisted task-card plan for this conversation. Send an `operations` array keyed by the CURRENT plan's 1-based `index` (`add` / `update` / `delete`); an index-less `update` list replaces the whole plan. Call it live at each stage transition, in parallel with the next stage's first tool call, never batched at the end of the turn. Steps run in order: exactly one is `in_progress`, and marking it `done` auto-starts the next `pending` one. The result echoes the full numbered plan with indexes. Use it for multi-stage work only, not for single quick actions.",
            json!({
                "type": "object",
                "properties": {
                    "operations": {
                        "type": "array",
                        "description": "Ordered row operations. Each item: {op, index, title, status}. op = add|update|delete (default update). index = 1-based position in the CURRENT plan (omit index on an update to replace the whole card with the listed rows). title = 3-6 word Title-Case label (preserve acronyms). status = pending|in_progress|done|skipped|failed.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {"type": "string", "enum": ["add", "update", "delete"], "description": "Row operation. add inserts, update writes title/status, delete removes. Default update."},
                                "index": {"type": "integer", "description": "1-based index into the current plan. Omit on an update to replace the whole card with the listed rows; omit on an add to append at the end."},
                                "title": {"type": "string", "description": "Confident, succinct 3-6 word Title-Case task label (e.g. 'Run Cargo Test Suite'). Preserve acronyms; no filler or trailing periods."},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "done", "skipped", "failed"]}
                            }
                        }
                    },
                    "steps": {
                        "type": "array",
                        "description": "LEGACY full-card form (still accepted): the complete ordered plan array of {title, status}. Equivalent to a single index-less update that replaces the whole card.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {"type": "string"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "done", "skipped", "failed"]}
                            },
                            "required": ["title", "status"]
                        }
                    }
                }
            }),
        ),
        fn_schema(
            "get_steps",
            "Read the persisted task-card plan for this conversation from the database: every step with its 1-based index, current status, and the overall progress. Use it whenever you need the authoritative plan state (after a compaction, resume, or when unsure which stages remain) and to get the indexes you must reference for update_steps operations. It never modifies anything.",
            json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        ),
    ]);

    if enable_ask_user {
        tools.push(fn_schema(
            "ask_user",
            "Prompt the user interactively mid-turn when you are genuinely blocked by missing requirements, an ambiguous decision, or a preference choice that cannot be safely inferred from the workspace. Renders an interactive prompt card in the UI (choice buttons and/or text input) and pauses until the user submits or skips. Use sparingly for real decisions — do not ask trivial yes/no questions unless destructive or ambiguous.",
            json!({
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Optional short 2-6 word card title (e.g. 'Database Selection', 'Deployment Options')."
                    },
                    "questions": {
                        "type": "array",
                        "description": "1 to 6 questions to show together in the interactive prompt card.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string", "description": "Optional stable ID (e.g. 'db', 'q1')."},
                                "question": {"type": "string", "description": "Clear question text for the user."},
                                "options": {
                                    "type": "array",
                                    "description": "Optional selectable choices (strings or {label, description}). Put recommended choices first with '(Recommended)'.",
                                    "items": {}
                                },
                                "multi_select": {"type": "boolean", "description": "Allow selecting multiple options (default false)."},
                                "allow_custom": {"type": "boolean", "description": "Allow a custom free-text input alongside options (default true)."},
                                "placeholder": {"type": "string", "description": "Optional input placeholder hint."}
                            },
                            "required": ["question"]
                        }
                    },
                    "question": {
                        "type": "string",
                        "description": "Single-question shorthand if asking just one question without the `questions` array."
                    },
                    "options": {
                        "type": "array",
                        "description": "Selectable choices for single-question shorthand.",
                        "items": {}
                    },
                    "multi_select": {"type": "boolean"},
                    "placeholder": {"type": "string"}
                }
            }),
        ));
        tools.push(fn_schema(
            "share_file",
            "Share a downloadable, previewable file card directly with the user inside the chat window. Use this whenever delivering reports, CSV/JSON exports, scripts, archives, images, PDFs, or any file the user should view or download — prefer this over emailing files unless the user explicitly asks for email. Provide either `path` (an existing file in the workspace) OR `filename` + `content` (to create and share a file directly without cluttering the workspace).",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to an existing file in the workspace to share as an immutable downloadable snapshot."
                    },
                    "filename": {
                        "type": "string",
                        "description": "Display/download filename (required when supplying `content`; optional override when sharing `path`, e.g. 'audit-report.md')."
                    },
                    "content": {
                        "type": "string",
                        "description": "File content to create and share directly in chat (UTF-8 text by default, or base64 when `encoding` is 'base64')."
                    },
                    "encoding": {
                        "type": "string",
                        "enum": ["utf8", "base64"],
                        "description": "Encoding of `content` (default 'utf8')."
                    },
                    "description": {
                        "type": "string",
                        "description": "Optional short caption shown on the shared file card in chat."
                    }
                }
            }),
        ));
    }

    if !read_only && !delegate_only {
        tools.extend([
            fn_schema(
                "edit_file",
                "Edit an existing file by exact text replacement. Use `Target`+`Replacement` for one change, or `Edits` (array of {Target, Replacement}) for several in one atomic call (all must match or nothing is written). Target must match the file exactly, including whitespace and indentation, so read the file first; include enough surrounding context to be unambiguous. CAUTION: with the single Target form EVERY occurrence is replaced; with `Edits` each target replaces only its FIRST occurrence, applied in order. An error such as \"Target text not found\" means your Target is stale or inexact: re-read the file rather than retrying the same text. Use create_file for new files and delete_file for deletions.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File to edit (workspace-relative or absolute)"},
                        "Target": {"type": "string", "description": "Exact existing text to replace (single-edit form; replaces every occurrence)"},
                        "Replacement": {"type": "string", "description": "Text to put in place of Target"},
                        "Edits": {
                            "type": "array",
                            "description": "Multiple {Target, Replacement} edits applied in order, atomically (first occurrence of each Target)",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "Target": {"type": "string"},
                                    "Replacement": {"type": "string"}
                                },
                                "required": ["Target", "Replacement"]
                            }
                        }
                    },
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "create_file",
                "Create a file with Content, creating parent directories automatically. By default an existing file is OVERWRITTEN (Overwrite defaults to true); set Append: true to add to the end instead. Prefer edit_file for changing part of an existing file.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File to write (workspace-relative or absolute)"},
                        "Content": {"type": "string", "description": "Full text to write (or append)"},
                        "Overwrite": {"type": "boolean", "description": "Replace an existing file (default true)"},
                        "Append": {"type": "boolean", "description": "Append Content to the end of the file instead of replacing it (default false)"}
                    },
                    "required": ["path", "Content"]
                }),
            ),
            fn_schema(
                "delete_file",
                "Delete a file or directory on disk. Single files: just pass path. Directories: pass Recursive: true to remove the directory and all contents (this is tracked; preferred over shell rm). Bulk tree removal of build artifacts via `run_command` rm -rf is still permitted.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File or directory to delete"},
                        "Recursive": {"type": "boolean", "description": "Delete a directory and all its contents."}
                    },
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "run_command",
                "Run a non-interactive shell command in the workspace (bash on Linux/macOS, cmd.exe on Windows) and return its output and exit code. Each call is a fresh shell unless RunPersistent is set, so chain dependent steps with && or pass Cwd rather than relying on a previous `cd`/`export`. If it is still running after WaitMsBeforeAsync (default 45000 ms) you get a background CommandId: keep working on independent tasks, then poll `command_status` until Status is `done` and check the exit code before relying on the result. For slow work (CI, builds, test suites) pass a short WaitMsBeforeAsync (2000-5000) to background it immediately. Do NOT use this to create/read/edit/delete individual files (cat, echo >, sed -i, rm, cp, mv): use the dedicated file tools so the UI tracks changes. Avoid commands that wait for input; use send_command_input only for genuinely interactive prompts.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandLine": {"type": "string", "description": "The shell command to run"},
                        "Cwd": {"type": "string", "description": "Working directory (default: the workspace)"},
                        "toolSummary": {"type": "string", "description": "Optional brief 2-5 word summary of this command"},
                        "WaitMsBeforeAsync": {"type": "integer", "description": "Milliseconds to wait synchronously (200-180000, default 45000)"},
                        "RunPersistent": {"type": "boolean", "description": "Run in a persistent shell session so cwd/env changes carry over to later calls (default false)"},
                        "RequestedTerminalID": {"type": "string", "description": "Reuse a specific persistent terminal by id (implies RunPersistent)"}
                    },
                    "required": ["CommandLine"]
                }),
            ),
            fn_schema(
                "command_status",
                "Check a background run_command by CommandId, waiting up to WaitDurationSeconds for it to finish. Returns Status (running/done), exit code and output. A command is only finished when Status is `done`: for tests and builds, keep polling and read the exit code before reporting success.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string", "description": "CommandId returned by run_command"},
                        "WaitDurationSeconds": {"type": "integer", "description": "Seconds to wait for completion (default 15, max 120)"}
                    },
                    "required": ["CommandId"]
                }),
            ),
            fn_schema(
                "send_command_input",
                "Send text to the stdin of a running background command (e.g. answer a prompt; include a trailing newline), or set Terminate: true to stop it.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string", "description": "CommandId of the running command"},
                        "Input": {"type": "string", "description": "Text to write to stdin"},
                        "Terminate": {"type": "boolean", "description": "Stop the command instead of sending input"}
                    },
                    "required": ["CommandId"]
                }),
            ),
        ]);
    }

    if enable_subagents {
        let subagent_desc = if delegate_only {
            "Delegate workspace or shell subtasks to an autonomous subagent (orchestrator-only mode: direct file/shell tools are disabled; answer pure conversational or no-tool questions directly without calling this). Use 1 focused worker for a single self-contained target, or emit multiple invoke_subagent calls in the SAME turn for independent domain groupings; the runtime runs workers concurrently up to the configured slot limit and queues additional workers automatically."
        } else {
            "Delegate a subtask to an autonomous subagent ONLY when subagent execution is warranted: (1) 2+ independent workstreams, targets, or subsystems that benefit from parallel fan-out, (2) broad/noisy exploration or large log digestion that would bloat the main context, or (3) isolated read-only/disjoint verification. Do NOT call this for single-file lookups, straightforward edits, or linear dependent multi-step work — handle those directly with your own tools. When subagents ARE warranted (even in a simple-sounding multi-target ask), emit all independent invoke_subagent calls in the SAME turn without self-limiting to the slot count; the runtime queues across slots automatically."
        };
        tools.push(fn_schema(
            "invoke_subagent",
            subagent_desc,
            json!({
                "type": "object",
                "properties": {
                    "Prompt": {"type": "string", "description": "Clear, self-contained task prompt (subagents do not see parent chat), including exact paths, scope, and what to return"},
                    "Role": {"type": "string", "description": "Confident, succinct 2-5 word Title-Case job role (e.g. 'Config File Auditor', 'Server Log Troubleshooter')"},
                    "Model": {"type": "string", "description": "Optional model override"},
                    "Workspace": {"type": "string", "description": "Optional workspace override"},
                    "ReadOnly": {"type": "boolean", "description": "Set true for read-only exploration, auditing, or review workers so parallel workers never conflict on edits"}
                },
                "required": ["Prompt", "Role"]
            }),
        ));
    }

    tools
}

pub fn openai_tool_definitions() -> Vec<Value> {
    builtin_tool_schemas(false, false, true, false, &[])
}

/// v5.5.8 (port of agy-local-web): catalog entries for MCP tools deferred out
/// of the request payload. Only the name + one-line description are advertised
/// (via the `mcp_search` tool result), never the full JSON schema — that is the
/// whole point of the "Tools Tax" mitigation.
#[derive(Clone)]
pub struct DeferredToolEntry {
    pub exposed_name: String,
    pub description: String,
}

/// Split MCP tool schemas into (eager, deferred). Tools whose exposed name
/// appears in `deferred_ok` are advertised only through the compact catalog and
/// loaded on demand by `mcp_search`. Empty `deferred_ok` defers nothing
/// (default-off).
///
/// v5.6.8 (port) CORRECTION: the split is decided once per turn before any
/// request is built, but it is NOT persisted with the transcript's message
/// array — the transcript stores only OpenAI *messages*. The advertised tools
/// array is re-derived per turn from live MCP discovery plus a per-turn
/// `deferred_state`, so KV-prefix stability across turns depends on the caller
/// re-seeding the activated set (see `AgentRuntime::set_deferred_tools_state` /
/// the `deferred_tools:{cid}` settings key in `src/agent/transcript.rs`), not
/// on this function. An earlier comment here claimed the split was persisted
/// with the transcript's tool set; that was never true and is the root cause
/// of the post-turn full re-prefill documented in FINDINGS.md 5.1.
pub fn partition_mcp_tools(
    mcp_tools: &[crate::mcp::McpToolSpec],
    deferred_ok: &[String],
) -> (Vec<Value>, Vec<DeferredToolEntry>) {
    let mut eager = Vec::new();
    let mut deferred = Vec::new();
    for mt in mcp_tools {
        if deferred_ok.iter().any(|d| d == &mt.exposed_name) {
            deferred.push(DeferredToolEntry {
                exposed_name: mt.exposed_name.clone(),
                description: mt.openai_schema["function"]["description"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect(),
            });
        } else {
            eager.push(mt.openai_schema.clone());
        }
    }
    (eager, deferred)
}

/// v5.6.0 (port): canonical name of the lazy-loading gateway tool advertised
/// when MCP schemas are deferred. Callers (runner, prompt builder) should use
/// this constant instead of a bare "mcp_search" literal so the two never drift.
pub const MCP_SEARCH_TOOL_NAME: &str = "mcp_search";

/// v5.6.0 (port): activate deferred MCP tools on demand. When the model calls a
/// tool by a name that is currently only in the deferred catalog (discovered via
/// `mcp_search`), its FULL JSON schema is resolved from `all_tools` and the
/// entry is removed from `catalog` so the next request advertises the real
/// schema — closing the dead-end where discovery returned name+description but
/// the schema was never loaded into the tool set. `loaded` makes activation
/// idempotent across repeated calls within a turn.
pub fn activate_deferred_tools(
    catalog: &mut Vec<DeferredToolEntry>,
    loaded: &mut Vec<String>,
    all_tools: &[crate::mcp::McpToolSpec],
    names: &[String],
) -> Vec<Value> {
    let mut schemas = Vec::new();
    for name in names {
        if loaded.iter().any(|l| l == name) {
            continue;
        }
        loaded.push(name.clone());
        if let Some(pos) = catalog
            .iter()
            .position(|d| d.exposed_name.eq_ignore_ascii_case(name))
        {
            catalog.remove(pos);
        }
        if let Some(spec) = all_tools
            .iter()
            .find(|t| t.exposed_name.eq_ignore_ascii_case(name))
        {
            schemas.push(spec.openai_schema.clone());
        }
    }
    schemas
}

/// v5.6.1 (port): the exact runtime error text a call to an UNKNOWN tool name
/// produces. Single source of truth so the deferred-call repair path in the
/// agent runner and its tests can never drift from `execute_sync_fs_tool`.
pub const UNKNOWN_TOOL_ERROR_PREFIX: &str = "Unknown tool '";

/// v5.6.1 (port): classify a tool result as "the runtime did not know this tool
/// name" — the observable symptom of the lazy-loading dead-end. Only this exact
/// shape counts; near-misses must not be mistaken for a dispatch failure.
pub fn is_unknown_tool_result(out: &str) -> bool {
    let Some(rest) = out.strip_prefix(UNKNOWN_TOOL_ERROR_PREFIX) else {
        return false;
    };
    rest.trim_end().ends_with('\'')
}

/// v5.6.1 (port): extract the tool name from an unknown-tool result
/// (`"Unknown tool 'web_search'"` -> `Some("web_search")`).
pub fn parse_unknown_tool_name(out: &str) -> Option<String> {
    if !is_unknown_tool_result(out) {
        return None;
    }
    let inner = out[UNKNOWN_TOOL_ERROR_PREFIX.len()..].trim_end();
    let inner = inner.strip_suffix('\'').unwrap_or(inner);
    let name = inner.trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// v5.5.9 (port): rank deferred-tool catalog entries for an `mcp_search`
/// query. Case-insensitive over name + description, two tiers: full-query
/// substring (phrase) matches first, then entries where ANY whitespace token
/// matches. Empty query = full catalog.
fn deferred_match_rank(entry: &DeferredToolEntry, q: &str) -> Option<usize> {
    let name = entry.exposed_name.to_ascii_lowercase();
    let desc = entry.description.to_ascii_lowercase();
    if name.contains(q) || desc.contains(q) {
        return Some(0);
    }
    let mut best: Option<usize> = None;
    for token in q.split_whitespace() {
        if token.len() < 2 {
            continue; // skip 1-char tokens: too noisy to rank on
        }
        if name.contains(token) || desc.contains(token) {
            let rank = if name.contains(token) { 1 } else { 2 };
            best = Some(best.map_or(rank, |b: usize| b.min(rank)));
        }
    }
    best
}

/// v5.5.9 (port): render the deferred-tool catalog for the `mcp_search`
/// result (phrase matches first, then token matches; stable within each tier).
pub fn search_deferred_tools(catalog: &[DeferredToolEntry], query: &str) -> Vec<Value> {
    let q = query.trim().to_ascii_lowercase();
    let mut ranked: Vec<(usize, &DeferredToolEntry)> = Vec::new();
    for t in catalog {
        if q.is_empty() {
            ranked.push((0, t));
        } else if let Some(rank) = deferred_match_rank(t, &q) {
            ranked.push((rank, t));
        }
    }
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked
        .into_iter()
        .map(|(_, t)| json!({"name": t.exposed_name, "description": t.description}))
        .collect()
}
