//! Agent runtime, LiveTurn SSE pubsub, OpenAI streaming tool loops, approvals,
//! interactive questions, file sharing, subagent orchestration, compaction, and summaries.

mod live_turn;
mod llm;
mod loop_detector;
mod prompt;
mod runner;
mod sanitize;
mod subagents;
mod summaries;
mod transcript;

pub mod context_hygiene;

pub use context_hygiene::{
    build_reflection_notes_block, build_reflection_prompt, build_turn_trajectory_digest,
    clear_stale_tool_results_named, parse_reflection_reply, reflection_enabled,
    store_reflection_note, CLEAR_MIN_CHARS, CLEAR_KEEP_RECENT,
};

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;

use crate::config::AppConfig;
use crate::db::Database;
use crate::engine::EngineManager;
use crate::tools::ShellPool;

pub use live_turn::{LiveTurn, PendingApproval, PendingQuestion, QueuedPrompt, SseFrame};
pub use llm::normalize_url_cmp;
pub use loop_detector::{
    LoopScanInfo, ThinkingLoopDetector, LOOP_DETECTION_COOLDOWN_SECS, LOOP_DETECTION_MAX_CYCLE,
    LOOP_DETECTION_MIN_CYCLE, LOOP_DETECTION_THRESHOLD, LOOP_DETECTION_WINDOW,
    LOOP_RESTART_NOTICE, LOOP_SCAN_INTERVAL_CHARS, LOOP_SENTENCE_REPEATS,
    LOOP_SENTENCE_SIMILARITY,
};
pub use prompt::{COMPACTION_PROTOCOL, COMPACT_MARKER, INITIAL_REQUEST_MARKER};
pub use sanitize::{
    clean_push_text, clean_sidebar_text, contains_leaked_meta_tag, contains_leaked_tool_markup,
    floor_char_boundary, format_clean_chat_title, parse_chat_meta_tag, strip_chat_meta_tags,
    strip_complete_leaked_calls_text, strip_leaked_tool_call_text, strip_thinking_blocks,
    StreamMetaParser,
};
pub use summaries::{
    conversation_summary_transcript, draft_tool_action_summary, fallback_push_summary,
    parse_json_or_text_title, parse_title_and_summary,
};
pub use transcript::{
    build_bookkeeping_messages, build_bookkeeping_request_body, build_compaction_digest,
    build_resume_history, build_resume_history_from_db, extract_preserved_user_messages,
    format_compacted_snapshot_body, is_framework_injected_user_message, is_pinned_root_message,
    prepare_continuation_messages, rebuild_compacted_messages,
    rebuild_compacted_messages_with_users, sanitize_live_transcript,
};

pub type SubagentCancelEntry = (Arc<AtomicBool>, Arc<Notify>);

/// RAII guard marking an out-of-band/bookkeeping helper LLM call as in-flight so
/// the main turn path skips slot-resetting engine probes while helpers run.
pub struct HelperLlmGuard<'a>(&'a AtomicUsize);

impl<'a> HelperLlmGuard<'a> {
    pub fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for HelperLlmGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedUpstream {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub is_local_managed: bool,
}

#[derive(Clone)]
pub struct AgentRuntime {
    pub db: Arc<Database>,
    pub cfg: Arc<Mutex<AppConfig>>,
    pub engine: Arc<EngineManager>,
    pub active_turns: Arc<Mutex<HashMap<String, Arc<LiveTurn>>>>,
    pub queues: Arc<Mutex<HashMap<String, VecDeque<QueuedPrompt>>>>,
    pub gen_counter: Arc<AtomicU64>,
    pub http_client: reqwest::Client,
    pub shell_pool: ShellPool,
    pub approvals: Arc<Mutex<HashMap<String, PendingApproval>>>,
    pub pending_questions: Arc<Mutex<HashMap<String, PendingQuestion>>>,
    pub helper_llm_inflight: Arc<AtomicUsize>,
    pub turn_done_since: Arc<Mutex<HashMap<String, f64>>>,
    pub(super) live_transcripts: Arc<std::sync::Mutex<HashMap<String, Vec<serde_json::Value>>>>,
    pub(super) conv_locks: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    pub(super) term_lru: Arc<std::sync::Mutex<HashMap<String, String>>>,
    pub(super) summary_inflight: Arc<std::sync::Mutex<HashSet<String>>>,
    pub(super) subagent_tasks: Arc<std::sync::Mutex<HashMap<String, JoinHandle<()>>>>,
    pub(super) subagent_cancels: Arc<std::sync::Mutex<HashMap<String, SubagentCancelEntry>>>,
    pub(super) single_slot_subagent_lock: Arc<tokio::sync::Mutex<()>>,
    pub(super) held_subagent_locks: Arc<std::sync::Mutex<HashSet<String>>>,
    pub(super) subagent_running_count: Arc<AtomicUsize>,
    pub(super) subagent_slot_notify: Arc<Notify>,
}

impl AgentRuntime {
    pub fn new(db: Arc<Database>, cfg: Arc<Mutex<AppConfig>>, engine: Arc<EngineManager>) -> Arc<Self> {
        let http_client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(20))
            .build()
            .unwrap_or_default();
        Arc::new(Self {
            db,
            cfg,
            engine,
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            queues: Arc::new(Mutex::new(HashMap::new())),
            gen_counter: Arc::new(AtomicU64::new(1)),
            http_client,
            shell_pool: ShellPool::new(),
            approvals: Arc::new(Mutex::new(HashMap::new())),
            pending_questions: Arc::new(Mutex::new(HashMap::new())),
            helper_llm_inflight: Arc::new(AtomicUsize::new(0)),
            turn_done_since: Arc::new(Mutex::new(HashMap::new())),
            live_transcripts: Arc::new(std::sync::Mutex::new(HashMap::new())),
            conv_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            term_lru: Arc::new(std::sync::Mutex::new(HashMap::new())),
            summary_inflight: Arc::new(std::sync::Mutex::new(HashSet::new())),
            subagent_tasks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            subagent_cancels: Arc::new(std::sync::Mutex::new(HashMap::new())),
            single_slot_subagent_lock: Arc::new(tokio::sync::Mutex::new(())),
            held_subagent_locks: Arc::new(std::sync::Mutex::new(HashSet::new())),
            subagent_running_count: Arc::new(AtomicUsize::new(0)),
            subagent_slot_notify: Arc::new(Notify::new()),
        })
    }
}
