//! Live turn SSE broadcast state, pending tool approvals, and pending interactive questions.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot, Mutex, Notify};
use uuid::Uuid;

use crate::util::lock_unpoison;

use super::loop_detector::ThinkingLoopDetector;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SseFrame {
    pub event: String,
    pub data: String,
}

#[derive(Clone)]
pub struct PendingApproval {
    pub id: String,
    pub conversation_id: String,
    pub tool_name: String,
    pub args: Value,
    pub diff: String,
    pub created_at: f64,
    pub(super) tx: Arc<std::sync::Mutex<Option<oneshot::Sender<bool>>>>,
}

impl PendingApproval {
    pub fn new_with_sender(
        id: String,
        conversation_id: String,
        tool_name: String,
        args: Value,
        diff: String,
        created_at: f64,
        tx: oneshot::Sender<bool>,
    ) -> Self {
        Self {
            id,
            conversation_id,
            tool_name,
            args,
            diff,
            created_at,
            tx: Arc::new(std::sync::Mutex::new(Some(tx))),
        }
    }

    pub fn resolve(&self, approved: bool) -> bool {
        if let Some(tx) = lock_unpoison(&self.tx).take() {
            let _ = tx.send(approved);
            return true;
        }
        false
    }

    pub fn to_public_json(&self) -> Value {
        json!({
            "approval_id": self.id,
            "conversation_id": self.conversation_id,
            "name": self.tool_name,
            "tool_name": self.tool_name,
            "args": self.args,
            "diff": self.diff,
            "created_at": self.created_at,
        })
    }
}

#[derive(Clone)]
pub struct PendingQuestion {
    pub id: String,
    pub conversation_id: String,
    pub tool_call_id: String,
    pub title: String,
    pub questions: Vec<Value>,
    pub created_at: f64,
    pub(super) tx: Arc<std::sync::Mutex<Option<oneshot::Sender<Option<Value>>>>>,
}

impl PendingQuestion {
    pub fn new_with_sender(
        id: String,
        conversation_id: String,
        tool_call_id: String,
        title: String,
        questions: Vec<Value>,
        created_at: f64,
        tx: oneshot::Sender<Option<Value>>,
    ) -> Self {
        Self {
            id,
            conversation_id,
            tool_call_id,
            title,
            questions,
            created_at,
            tx: Arc::new(std::sync::Mutex::new(Some(tx))),
        }
    }

    pub fn resolve(&self, answer: Option<Value>) -> bool {
        if let Some(tx) = lock_unpoison(&self.tx).take() {
            let _ = tx.send(answer);
            return true;
        }
        false
    }

    pub fn to_public_json(&self) -> Value {
        json!({
            "question_id": self.id,
            "conversation_id": self.conversation_id,
            "tool_call_id": self.tool_call_id,
            "title": self.title,
            "questions": self.questions,
            "created_at": self.created_at,
        })
    }
}

#[derive(Clone)]
pub struct QueuedPrompt {
    pub prompt: String,
    pub force_compact: bool,
}

pub struct LiveTurn {
    pub turn_id: String,
    pub gen: u64,
    pub history: Mutex<Vec<SseFrame>>,
    pub tx: broadcast::Sender<SseFrame>,
    pub cancelled: AtomicBool,
    pub cancel_notify: Notify,
    pub finished: AtomicBool,
    pub interrupt_for_queue: AtomicBool,
    pub interrupted_for_queue: AtomicBool,
    pub running_tools: AtomicUsize,
    pub backup_sets: std::sync::Mutex<Vec<String>>,
    pub loop_detector: Mutex<ThinkingLoopDetector>,
    pub loop_notice_pending: AtomicBool,
    pub shared_files: std::sync::Mutex<Vec<Value>>,
    pub content: std::sync::Mutex<String>,
    pub assistant_msg_id: std::sync::Mutex<String>,
    pub total_tokens: AtomicU64,
    /// Pre-write file snapshots + edit ordering for file-change diff tracking
    /// (v5.5.0 port of agy-local-web 6e3efd5); also receives subagent-merged edits.
    pub file_snapshots: std::sync::Mutex<HashMap<String, Option<String>>>,
    pub edited_file_order: std::sync::Mutex<Vec<String>>,
    pub file_changes: std::sync::Mutex<Vec<Value>>,
}

impl LiveTurn {
    pub fn new(gen: u64) -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            turn_id: Uuid::new_v4().simple().to_string()[..12].to_string(),
            gen,
            history: Mutex::new(Vec::new()),
            tx,
            cancelled: AtomicBool::new(false),
            cancel_notify: Notify::new(),
            finished: AtomicBool::new(false),
            interrupt_for_queue: AtomicBool::new(false),
            interrupted_for_queue: AtomicBool::new(false),
            running_tools: AtomicUsize::new(0),
            backup_sets: std::sync::Mutex::new(Vec::new()),
            loop_detector: Mutex::new(ThinkingLoopDetector::new()),
            loop_notice_pending: AtomicBool::new(false),
            shared_files: std::sync::Mutex::new(Vec::new()),
            content: std::sync::Mutex::new(String::new()),
            assistant_msg_id: std::sync::Mutex::new(String::new()),
            total_tokens: AtomicU64::new(0),
            file_snapshots: std::sync::Mutex::new(HashMap::new()),
            edited_file_order: std::sync::Mutex::new(Vec::new()),
            file_changes: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub async fn emit(&self, event: &str, data: Value) {
        let frame = SseFrame {
            event: event.to_string(),
            data: data.to_string(),
        };
        {
            let mut h = self.history.lock().await;
            if h.len() < 2000 {
                h.push(frame.clone());
            }
        }
        let _ = self.tx.send(frame);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }
}
