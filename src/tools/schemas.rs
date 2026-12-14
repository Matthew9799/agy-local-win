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
) -> Vec<Value> {
    let delegate_only = orchestrator_only && enable_subagents;
    let mut tools = Vec::new();
    if !delegate_only {
        tools.extend([
            fn_schema(
                "read_file",
                "Read a slice of lines from a file (up to 800 lines per read). Also accepts alias view_file.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File path to read (workspace-relative or absolute)"},
                        "StartLine": {"type": "integer", "description": "1-based start line (default 1)"},
                        "EndLine": {"type": "integer", "description": "1-based inclusive end line (default 400)"}
                    },
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "list_directory",
                "List immediate entries in a directory sorted with subdirectories first.",
                json!({
                    "type": "object",
                    "properties": {
                        "DirectoryPath": {"type": "string", "description": "Directory path to list (defaults to workspace root)"}
                    }
                }),
            ),
            fn_schema(
                "find_file",
                "Search for files/directories by substring or filename glob under a root path.",
                json!({
                    "type": "object",
                    "properties": {
                        "SearchDirectory": {"type": "string", "description": "Root directory to search"},
                        "Pattern": {"type": "string", "description": "Filename pattern / substring"}
                    },
                    "required": ["Pattern"]
                }),
            ),
            fn_schema(
                "search_directory",
                "Grep text or regex across files under a directory.",
                json!({
                    "type": "object",
                    "properties": {
                        "SearchPath": {"type": "string", "description": "Directory or file path to search"},
                        "Query": {"type": "string", "description": "Search pattern or regex"},
                        "MatchPerLine": {"type": "boolean"}
                    },
                    "required": ["Query"]
                }),
            ),
        ]);
    }
    tools.extend([
        fn_schema(
            "update_steps",
            "Create or update the live persisted task-card plan for this conversation. Send an `operations` array keyed off the CURRENT plan by 1-based `index` (`add` / `update` / `delete`). An index-less `update` list replaces the whole plan (full-card form). CALL THIS LIVE AT EVERY STAGE TRANSITION — ideally IN PARALLEL with the next stage's first tool call (adds zero extra turns) — never defer step updates to the end of the turn. Work sequentially through the single `in_progress` step; do not jump ahead to later steps without updating the card first. Marking the current step `done` automatically starts the next `pending` step as `in_progress`, and the tool result echoes back the full numbered plan with 1-based indexes. Step order is the mandated execution order: never perform work for a `pending` step while an earlier step is not `done`.",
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
                "Edit an existing file using exact Target -> Replacement text replacement. Prefer small focused edits (1-3 chunks per call) or single Target/Replacement for reliability. Handles multiple chunks atomically: ALL Edits targets must be found or nothing is written. Target text must match the file exactly (including indentation); re-read the file if unsure. For directory deletion use delete_file with Recursive: true.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "Target": {"type": "string"},
                        "Replacement": {"type": "string"},
                        "Edits": {
                            "type": "array",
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
                "Create or overwrite a file with Content (creates parent directories automatically).",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "Content": {"type": "string"},
                        "Overwrite": {"type": "boolean"},
                        "Append": {"type": "boolean"}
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
                        "path": {"type": "string"},
                        "Recursive": {"type": "boolean", "description": "Delete a directory and all its contents."}
                    },
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "run_command",
                "Execute a shell command in the workspace (bash on Linux/macOS, cmd.exe on Windows). Defaults to waiting up to 45s before returning a background CommandId. For long-running CI checks, builds, or test suites, pass a short WaitMsBeforeAsync (e.g. 2000-5000) so it backgrounds immediately and you can do other work in parallel, then poll `command_status` until Status is `done` before finishing. NEVER use this for file create/read/edit/delete (cat, echo >, sed -i, rm, cp, mv) — those MUST go through the dedicated file tools so the UI tracks the change.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandLine": {"type": "string"},
                        "Cwd": {"type": "string"},
                        "toolSummary": {"type": "string", "description": "Optional brief 2-5 word summary of this command"},
                        "WaitMsBeforeAsync": {"type": "integer", "description": "Milliseconds to wait synchronously (200-180000, default 45000)"},
                        "RunPersistent": {"type": "boolean"},
                        "RequestedTerminalID": {"type": "string"}
                    },
                    "required": ["CommandLine"]
                }),
            ),
            fn_schema(
                "command_status",
                "Check status and wait for output of a background run_command by CommandId. Always wait until Status is `done` for test/build commands.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string"},
                        "WaitDurationSeconds": {"type": "integer", "description": "Seconds to wait for completion (default 15, max 120)"}
                    },
                    "required": ["CommandId"]
                }),
            ),
            fn_schema(
                "send_command_input",
                "Send stdin input or terminate a running background command.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string"},
                        "Input": {"type": "string"},
                        "Terminate": {"type": "boolean"}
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
    builtin_tool_schemas(false, false, true, false)
}
