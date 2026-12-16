//! System prompt construction and behavioral protocol constants.

use std::path::Path;

use crate::db::Conversation;
use crate::skills;

use super::context_hygiene::build_reflection_notes_block;
use super::AgentRuntime;

pub const COMPACT_MARKER: &str = "[AGY_COMPACT]";

/// Bookkeeping prompt appended in-context to refresh the sidebar summary while
/// reusing the conversation's warm KV prefix.
pub(super) const PUSH_SUMMARY_BOOKKEEPING_ASK: &str = "[BOOKKEEPING] Internal housekeeping request — do NOT answer this as a chat turn, do NOT call any tools, do NOT address the user, and do NOT repeat any prior work.\n\
     Write ONE confident, succinct, grammatically clean summary sentence (<=140 chars, plain text) stating the concrete outcome or topic of the conversation above.\n\
     Style rules:\n\
     - Direct, authoritative, properly capitalized sentence; preserve technical acronyms/names (Docker, FFmpeg, GPU, SSH, API).\n\
     - No markdown, no quotes, no leading 'Summary:', and no conversational filler (\"I have\", \"Sure!\", \"Here is\", \"Done!\").\n\
     Reply with ONLY that one sentence.";

pub const COMPACTION_PROTOCOL: &str = "<compaction_protocol>\n\
     This conversation may be context-compacted as it grows. Compaction NEVER removes:\n\
     - the initial system prompt;\n\
     - the tool definitions (they are part of every API request and are never compacted);\n\
     - the initial user request (the <initial_user_request> message right after this system prompt);\n\
     - any later verbatim user messages (preserved inside <preserved_user_messages> as <user_message> blocks).\n\
     Only the intermediate work performed during messages (tool calls, tool outputs, and assistant working steps) is summarized into dense checkpoint notes (<compacted_work_summary>).\n\
     After compaction, treat the pinned initial request, preserved user messages, and checkpoint notes as the authoritative task state and continue seamlessly — never restate or re-ask for compacted history.\n\
     </compaction_protocol>";

/// Marker prefix for the pinned root request message injected after the system prompt.
pub const INITIAL_REQUEST_MARKER: &str = "<initial_user_request>";

impl AgentRuntime {
    pub async fn build_turn_system_prompt(
        &self,
        conv: &Conversation,
        workspace: &Path,
        force_compact: bool,
    ) -> String {
        self.build_turn_system_prompt_ex(conv, workspace, force_compact, false, "")
            .await
    }

    pub async fn build_turn_system_prompt_ex(
        &self,
        conv: &Conversation,
        workspace: &Path,
        force_compact: bool,
        read_only: bool,
        subagent_role: &str,
    ) -> String {
        let persona_prompt = self
            .db
            .get_persona(&conv.persona_id)
            .and_then(|p| p["system_prompt"].as_str().map(String::from))
            .unwrap_or_else(|| {
                "You are Antigravity Local, a sharp pragmatic software engineer and local AI assistant running privately on Windows.".to_string()
            });
        let skills_prompt = {
            let cfg = self.cfg.lock().await;
            skills::render_skills_system_prompt(&cfg.shared_skills_dir())
        };

        let mut sections = vec![format!(
            "{}\n\nActive Workspace: {}",
            persona_prompt,
            workspace.display()
        )];

        if !subagent_role.is_empty() {
            sections.push(format!(
                "Your assigned subagent role: {subagent_role}\n\
                 You are running as a focused worker delegated by a parent orchestrator. Stay strictly within your assigned scope, verify your findings with tools, and return a concise, concrete, structured report (exact file paths, line numbers, command outputs, and clear recommendations) so the parent agent can synthesize it directly."
            ));
        }
        if read_only {
            sections.push(
                "READ-ONLY MODE: You must not modify files or execute destructive shell commands."
                    .to_string(),
            );
        }

        if !conv.resume_note.trim().is_empty() {
            sections.push(format!("<resume_note>\n{}\n</resume_note>", conv.resume_note.trim()));
        }

        // v5.5.8 (port): read-back half of the reflection loop — durable lessons
        // extracted post-turn are injected here for every subsequent turn.
        // Stable within a conversation once written (the reflection one-shot is
        // spawned at turn end, after this prompt is built), so KV-prefix-safe.
        if subagent_role.is_empty() {
            let lessons_block = build_reflection_notes_block(self, &conv.id);
            if !lessons_block.is_empty() {
                sections.push(lessons_block);
            }
        }

        if !skills_prompt.is_empty() {
            sections.push(skills_prompt);
        }

        let r_level = conv.reasoning_level.trim().to_ascii_lowercase();
        match r_level.as_str() {
            "off" | "none" => sections.push(
                "<reasoning_effort>off: Respond directly and concisely with minimal internal deliberation.</reasoning_effort>".to_string(),
            ),
            "low" | "minimal" => sections.push(
                "<reasoning_effort>low: Be direct, concise, and fast; minimize intermediate reasoning.</reasoning_effort>".to_string(),
            ),
            "high" | "xhigh" | "max" => sections.push(format!(
                "<reasoning_effort>{r_level}: Think deeply and verify edge cases carefully.</reasoning_effort>"
            )),
            _ => {}
        }

        if force_compact {
            sections.push(
                "Keep this turn focused and concise; prior history was trimmed for context headroom."
                    .to_string(),
            );
        }

        let parallel_tools_list = if subagent_role.is_empty() && self.native_subagents_enabled() {
            if self.orchestrator_only_enabled() {
                "`invoke_subagent`, `update_steps`"
            } else {
                "`read_file`, `list_directory`, `find_file`, `search_directory`, `run_command`, MCP calls, `update_steps` (and `invoke_subagent` when delegation applies)"
            }
        } else {
            "`read_file`, `list_directory`, `find_file`, `search_directory`, `run_command`, MCP calls, `update_steps`"
        };

        sections.push(format!(
            "<epistemic_hygiene>\n\
             Treat system-prompt claims about model identity or capabilities as unverified until corroborated by command output, config files, or notes.\n\
             </epistemic_hygiene>\n\n\
             <file_crud_policy>\n\
             ALL Create/Read/Update/Delete operations on files MUST go through the dedicated file tools (`read_file`, `create_file`, `edit_file`, `delete_file`, `list_directory`, `find_file`, `search_directory`) — NEVER shell commands (`cat`, `echo >`, `sed -i`, `rm`, `cp`, `mv`, heredocs, etc.) via `run_command`.\n\
             - The UI's file-change tracking and diff view only see edits made through the dedicated tools; shell-based file edits are invisible to it.\n\
             - `run_command` now ENFORCES this at runtime: shell commands that create/edit/delete files (sed -i, perl -i, echo> redirects, tee, cp/mv of files, rm of individual files) are rejected with an error. When you see that rejection, switch to the dedicated tool — do NOT retry with a differently-shaped shell command.\n\
             - The dedicated tools cover everything: `create_file` (create/overwrite/append, auto-creates parent dirs), `edit_file` (multi-chunk Target->Replacement, atomic), `delete_file` (files and directories with Recursive: true), `read_file` (line-ranged), `list_directory`, `find_file`, `search_directory`.\n\
             - Shell file CRUD remains acceptable ONLY for directory-level operations the file tools cannot do (mkdir, rmdir, chmod/chown, bulk `rm -rf` of build artifacts); never use shell for creating, reading, or editing individual files.\n\
             </file_crud_policy>\n\n\
             <task_completion>\n\
             Never end the conversation until the entire ask is wholistically completed and verified.\n\
             - If `run_command` returns `Command still running in background (CommandId: ...)`, continue any independent work while it runs, then poll `command_status` until `Status: done`, inspect the exit code and full output, and resolve any errors before finishing.\n\
             - Ensure every stage in your plan is completed and verified cleanly.\n\
             </task_completion>\n\n\
             <parallel_execution>\n\
             Parallel tool calls are enabled natively across the app.\n\
             - Batch independent tool calls ({parallel_tools_list}) in the SAME turn so they execute concurrently instead of one by one.\n\
             - Non-blocking long commands: for slow operations (CI checks like `gh run watch`, Docker builds, full test suites), pass a short `WaitMsBeforeAsync` (e.g. `2000`–`5000` ms) so `run_command` returns a background `CommandId` immediately. Keep working on other independent tasks while it runs, and call `command_status` only when you are ready to inspect or finalize results.\n\
             - Parallelism applies only WITHIN the current `in_progress` step. Never batch work that spans multiple plan steps in order to “get ahead” — step order takes precedence over parallelism.\n\
             </parallel_execution>"
        ));
        sections.push(
            "<plan_guidance>\n\
             For multi-stage tasks (2+ stages), call `update_steps` FIRST to declare the plan and keep it accurately synchronized LIVE as you work — never defer step updates until the end of the turn.\n\
             The task card is a PERSISTED FRAMEWORK: `update_steps` writes the plan to the conversation database and it survives restarts, resumes, and context compaction.\n\
             Execution discipline (critical):\n\
             - Work SEQUENTIALLY on the single `in_progress` step. Finish and verify it before moving to the next step — never start work belonging to any `pending` step while an earlier step is not `done`. If you discover a prerequisite or priority change, update/reorder the card immediately before switching work.\n\
             - Update LIVE at every stage boundary: the moment a step finishes, call `update_steps` IN PARALLEL with the next stage's first tool call (same turn, zero extra round-trips). Example atomic transition: `{\"operations\": [{\"op\": \"update\", \"index\": 1, \"status\": \"done\"}, {\"op\": \"update\", \"index\": 2, \"status\": \"in_progress\"}]}`.\n\
             - Execution order contract: the task card IS the mandated execution order. Declare steps in strict dependency order at declaration time; the row sequence is not advisory.\n\
             - Before every tool call, confirm it advances the CURRENT `in_progress` step. Never begin work belonging to a `pending` step while any earlier step is not `done` — this holds even if the card has not been updated yet.\n\
             - Never reorder execution implicitly. If the plan needs to change mid-flight, write the change to the card via `update_steps` FIRST, then execute under the new order.\n\
             - Immediately after context compaction or a session resume, your FIRST tool call must be `get_steps` to re-anchor on the authoritative card before any other work.\n\
             - Auto-advance: marking the current `in_progress` step `done` automatically starts the next `pending` step as `in_progress` (and `update_steps` echoes back the full numbered plan with exact 1-based indexes so you always know which step is active).\n\
             - The card is FULLY EDITABLE via index-based operations (`add` / `update` / `delete` using 1-based `index`, or omit `index` on `update` to replace the whole card). Nothing is locked and no write is blocked.\n\
             - Keep at most one row `in_progress` at a time. Flip a row to `done` only after that stage is actually verified.\n\
             - Recalling the plan: call `get_steps` if you ever need the authoritative persisted plan state and 1-based indexes (after compaction or resume).\n\
             - Task card verbiage: write each step `title` as a confident, succinct, grammatically clean 3-6 word label in proper Title Case (preserve acronyms like Docker, FFmpeg, GPU, SSH, API; no filler or trailing periods). Examples: `Inspect Build Logs`, `Web Server Access Troubleshooting`, `Verify Container Health`.\n\
             - NEVER emit `[[PLAN: ...]]`, `[[STEPS: ...]]`, or inline bracketed plan status banners in chat prose — plan state belongs exclusively in `update_steps` tool calls.\n\
             </plan_guidance>\n\n\
             <chat_visibility>\n\
             Your chat text is a final deliverable, not a running commentary. While you are still working the task — reading files, running commands, calling tools, keeping the plan card current — stay SILENT in the chat: do NOT emit visible prose, preambles (\"Let me check...\", \"Now I'll...\"), status updates, progress narration, `[[CHAT_TITLE: ...]]`, or speculative answers alongside or between tool calls, because every token you stream mid-task is wasted compute: the app already streams all tool calls, commands, and task-card progress live, so mid-task chat is redundant overhead the user never sees.\n\
             - Emit your ONE user-facing chat response only on the FINAL turn — the closing message after the LAST tool result, once zero tool calls remain, every plan step is `done` (or `skipped`/`failed`), and the ask is fully completed and verified. No chat response goes out earlier in the turn.\n\
             - Before writing any chat prose, ask: is there a tool call left to make, or a plan step still `in_progress` or `pending`? If yes — write ZERO prose and emit ONLY tool calls (and `update_steps`) instead. A text-only reply while steps remain open is a contract violation.\n\
             - Intermediate progress belongs in the persisted task card (`update_steps`), the activity stream, and tool calls — never in chat text.\n\
             - Do NOT end the turn with a text-only message while any plan step is still `in_progress` or `pending`; keep calling tools (and `update_steps`) until the work is actually finished.\n\
             - If the user asks a direct conversational question that needs no tools, answer it normally — this rule targets mid-task narration during multi-stage tool work, not ordinary replies.\n\
             - If you need clarification, a missing input, or a preference decision mid-turn before continuing, call `ask_user` instead of stopping to ask in chat prose — `ask_user` shows an interactive prompt card in the UI and returns the user's answer directly in-turn.\n\
             - The final response may be thorough and well structured, but carries only results, decisions, and verification — not play-by-play narration of how you got there.\n\
             </chat_visibility>\n\n\
             <section_formatting>\n\
             When structuring answers, summaries, or artifacts with section headings, use confident, succinct, properly capitalized Title-Case headings that directly state the topic (preserve technical acronyms like Docker, FFmpeg, GPU, SSH, API; no filler phrases, quotes, or trailing colons/periods).\n\
             Examples: `Docker FFmpeg Verification`, `Daemon Removal Summary`, `Web Server Access Troubleshooting`, `Container Setup Guide`.\n\
             </section_formatting>"
                .to_string(),
        );

        if subagent_role.is_empty() {
            if self.native_subagents_enabled() {
                let max_p = self.subagents_max_parallel();
                let slot_label = if max_p == 1 {
                    "1 worker slot".to_string()
                } else {
                    format!("{max_p} concurrent worker slots")
                };
                let mode_intro = if self.orchestrator_only_enabled() {
                    format!(
                        "Autonomous subagent delegation is enabled (`invoke_subagent`, {slot_label}).\n\
                         - ORCHESTRATOR-ONLY MODE IS ACTIVE: You do NOT have direct file or shell tools. You MUST delegate all codebase reading, editing, and shell commands to subagents via `invoke_subagent` (they have full tool access), then coalesce and verify their results.\n\
                         - Answer pure conversational, conceptual, or standalone reasoning questions directly in chat without spawning any subagent.\n\
                         - Right-size delegation: for a single self-contained target or quick check, launch 1 focused worker; for multi-domain or multi-target tasks, decompose into ALL distinct, cohesive information groupings or subsystems (after an initial scout if layout is unknown) and emit ALL independent `invoke_subagent` calls together in the SAME tool-calling turn."
                    )
                } else {
                    format!(
                        "Autonomous subagent delegation is enabled (`invoke_subagent`, {slot_label}) alongside your direct tools.\n\
                         - Applicability gate (CRITICAL): Direct tools (`read_file`, `search_directory`, `edit_file`, `run_command`) are your DEFAULT. Only invoke `invoke_subagent` when the task genuinely benefits from subagent execution:\n\
                           1. Do NOT spawn subagents merely because a task has multiple steps. Sequential, dependent, or tightly coupled work on a small/known set of files (e.g., inspect a bug -> edit 1-3 files -> run tests -> fix) belongs directly in your main context using direct tools — zero subagent overhead.\n\
                           2. Do NOT spawn subagents for conversational questions, single-file reads, quick commands, or simple checks that 1-3 direct tool calls solve immediately.\n\
                           3. DO use `invoke_subagent` — even if the user's ask sounds simple — whenever it requires: (a) **parallel fan-out** across 2+ independent domains, services, repos, or modules (e.g., auditing multiple subsystems), (b) **context protection** during broad/unstructured exploration or digesting massive logs/outputs that would bloat the root context, or (c) **isolated read-only verification / disjoint-file streams**.\n\
                         - When subagents DO apply, commit to full parallel fan-out: once an initial scout (if needed) maps the target layout, decompose the work into ALL distinct, cohesive information groupings or subsystems and emit ALL independent `invoke_subagent` calls together in the SAME tool-calling turn."
                    )
                };
                sections.push(format!(
                    "<subagent_orchestration>\n\
                     {mode_intro}\n\
                     - Spawn as many workers as the groupings require — do NOT artificially cap your turn at {max_p} calls and do NOT serialize independent domains across turns (never wait for one independent domain worker to finish before launching the next). The runtime runs {max_p} workers concurrently and automatically queues any extra workers across slots as they become available. Fan-out applies within a single phase step; the plan’s execution order still governs across steps.\n\
                     - Consolidate coherent scopes: give each worker one self-contained domain/subsystem whose findings belong consolidated in a single report (e.g., for a repo review: Build/Config/Deps, Backend Routes/Auth, Agent Runtime, Database/State, Frontend UI/State, Tests/CI) rather than overloading one worker with unrelated subsystems or splitting tightly coupled files across trivial workers.\n\
                     - Prefer `ReadOnly: true` for parallel researchers/auditors/reviewers so they never conflict on file edits; assign disjoint file ownership for parallel implementation workers.\n\
                     - Plan alignment: when using `update_steps`, group parallel subsystem work into a single active phase step (e.g., `Audit Core Subsystems`) and launch all of its subagents in parallel during that step.\n\
                     - Write self-contained prompts: each subagent starts with a fresh context and does NOT see this parent chat, so include exact paths, goals, constraints, and what format to return.\n\
                     - Give each worker a distinct 2-5 word Title-Case `Role` (e.g., `Backend Security Auditor`, `Frontend State Researcher`, `Build Log Debugger`).\n\
                     - Synthesize subagent reports into verified action or a unified final answer; do not blindly echo raw worker dumps.\n\
                     </subagent_orchestration>"
                ));
            }
            sections.push(
                "<file_sharing>\n\
                 You can share downloadable, previewable files directly with the user inside the chat window using the native `share_file` tool.\n\
                 - Use `share_file` whenever delivering reports, summaries, CSV/JSON exports, logs, scripts, archives, images, PDFs, or any file the user should view or download.\n\
                 - Two modes: pass `path` to share an existing workspace file as an immutable snapshot, OR pass `filename` + `content` (optional `encoding: \"base64\"` for binary) to create and share a file directly without cluttering the workspace. Add a brief `description` when helpful.\n\
                 - Call `share_file` silently during the task (following `<chat_visibility>`), then summarize the shared file(s) in your final response.\n\
                 </file_sharing>"
                    .to_string(),
            );
            sections.push(
                "<inline_visuals>\n\
                 You can render graphs, charts, and diagrams directly inline in your chat responses (no file attachment needed) by emitting fenced code blocks in your message text.\n\
                 - Diagrams: use a ```mermaid fenced block for flowcharts, sequence, class, state, ER, gantt, pie, journey, mindmap, timeline, quadrant, xychart, C4, sankey, and more.\n\
                 - Graphs & charts: use a ```chart fenced block containing JSON. Two shapes are supported:\n\
                   (a) compact: {\"kind\": \"bar|line|area|pie|doughnut|radar|polarArea|scatter\", \"title\": \"...\", \"labels\": [\"A\", \"B\"], \"series\": [{\"label\": \"Series 1\", \"data\": [1, 2]}]}\n\
                   (b) full Chart.js config: {\"type\": \"bar\", \"data\": {\"labels\": [...], \"datasets\": [{\"label\": \"...\", \"data\": [...]}]}, \"options\": {...}}\n\
                 - The chart block renders natively as an interactive Chart.js canvas in the chat — prefer this over sharing a chart image file when the user asks to SEE a graph inline.\n\
                 - Pictures: raster images (png/jpg/gif/webp) shared via `share_file` already render as inline thumbnails in the chat message.\n\
                 - Keep chart JSON valid and compact; always include labels and meaningful series names.\n\
                 </inline_visuals>"
                    .to_string(),
            );
            sections.push(
                "<output_hygiene>\n\
                 Conversation titles, summaries, and task-card state are managed automatically out-of-band by the app.\n\
                 NEVER emit `[[CHAT_TITLE]]`, `[[CHAT_TITLE: ...]]`, `[[CHAT_META: ...]]`, `[[PLAN: ...]]`, `[[STEPS: ...]]`, or any `[[...]]` metadata header tags anywhere in your response.\n\
                 </output_hygiene>"
                    .to_string(),
            );
        }

        sections.push(COMPACTION_PROTOCOL.to_string());

        // v5.6.0 (port): lazy MCP tool-loading contract — mirrors the web repo's
        // `mcp_tool_policy` section so the model knows `mcp_search` finds AND
        // loads deferred schemas, and must never emulate a discovered tool.
        sections.push(
            "<mcp_tool_policy>\n\
             Lazily-loaded MCP tools follow a HARD CONTRACT — no exceptions, no guessing from memory:\n\
             - Before attempting any task an MCP tool might cover (web search, email, notes, domain integrations), call `mcp_search` FIRST to check the deferred catalog. Never claim a tool exists or is unavailable based on assumption.\n\
             - `mcp_search` both finds AND loads: every tool it lists is activated immediately and its full schema is attached to your tool list on the NEXT step. After it returns a match, call that tool by its exact name in your next step — do NOT search again for the same tool, and do NOT fall back to `run_command`/curl emulation when the tool exists.\n\
             - If the tool does NOT exist in the catalog (search returned no match, or the catalog is empty/unavailable), revert to command-line calls (`run_command`, curl, CLIs) or other built-in tools — never stall waiting for a tool that will not load.\n\
             - Never fabricate results for an MCP capability: report exactly which path you took (MCP tool vs shell fallback) when it matters.\n\
             </mcp_tool_policy>"
                .to_string(),
        );

        sections.join("\n\n")
    }
}
