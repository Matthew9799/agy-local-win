//! SQLite database layer split across cohesive domain submodules.
//!
//! Connections come from a small lazy pool ([`ConnPool`]) instead of a single
//! `Mutex<Connection>`: SQLite WAL supports concurrent readers + one writer,
//! so parallel subagent fan-out (plan-step writes, message inserts, live
//! transcript updates, session checks) no longer serializes on one mutex.

mod agent_state;
mod auth;
mod backup;
mod conversations;
mod library;
mod messages;
mod recovery;
mod row_map;
mod schedules;
mod schema;
mod settings;
mod subagents;
mod workflows;

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::util::lock_unpoison;
pub use crate::util::now_ts;
pub use agent_state::{build_mandatory_notes_block, AgentNoteRow, MANDATORY_NOTE_TAG};
pub use recovery::RecoveryReport;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub workspace: String,
    pub backend: String,
    pub proxy_mode: String,
    pub model: String,
    pub persona_id: String,
    pub reasoning_level: String,
    pub lightweight: bool,
    pub allow_all_tools: bool,
    pub allow_outside_reads: bool,
    pub review_file_edits: bool,
    pub pinned: bool,
    pub summary: String,
    pub summary_updated_at: f64,
    pub resume_note: String,
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub conversation_id: String,
    pub role: String,
    pub content: String,
    pub thoughts: String,
    pub tools: serde_json::Value,
    pub segments: serde_json::Value,
    pub usage: serde_json::Value,
    pub file_changes: serde_json::Value,
    pub status: String,
    pub created_at: f64,
    pub hidden: bool,
}

pub fn hex12() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

pub fn hex10() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_string()
}

// ---------------------------------------------------------------------------
// Connection pool
// ---------------------------------------------------------------------------

/// Max simultaneously checked-out connections. SQLite serializes writers
/// regardless (WAL = one writer + many readers); a small pool lets concurrent
/// readers proceed in parallel instead of queueing behind one mutex.
const POOL_MAX_CONNECTIONS: usize = 4;

/// Bound on waiting for a free connection before failing loudly. Normal
/// operations hold a connection for milliseconds, so exceeding this means a
/// leaked guard or a stuck task — fail fast instead of hanging the app.
const POOL_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-connection PRAGMAs. `journal_mode` persists in the database file, but
/// `synchronous`, `foreign_keys`, and `busy_timeout` are per-connection and
/// must be re-applied to every pooled connection.
const CONN_PRAGMAS: &str = "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;";

struct PoolInner {
    idle: Vec<Connection>,
    checked_out: usize,
}

/// Lazy bounded connection pool. Connections open on demand up to
/// [`POOL_MAX_CONNECTIONS`] and return on [`ConnGuard`] drop.
struct ConnPool {
    path: PathBuf,
    inner: Mutex<PoolInner>,
    released: Condvar,
    /// Test-only shortened acquire timeout (see `set_pool_acquire_timeout`).
    acquire_timeout_ms: std::sync::atomic::AtomicU64,
}

impl ConnPool {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(PoolInner {
                idle: Vec::new(),
                checked_out: 0,
            }),
            released: Condvar::new(),
            acquire_timeout_ms: std::sync::atomic::AtomicU64::new(
                POOL_ACQUIRE_TIMEOUT.as_millis() as u64,
            ),
        }
    }

    fn acquire_timeout(&self) -> Duration {
        Duration::from_millis(
            self.acquire_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    fn open_connection(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)?;
        conn.execute_batch(CONN_PRAGMAS)?;
        Ok(conn)
    }

    fn acquire(&self) -> Result<ConnGuard<'_>> {
        let timeout = self.acquire_timeout();
        let deadline = Instant::now() + timeout;
        let mut inner = lock_unpoison(&self.inner);
        loop {
            // Reuse an idle connection when one is available.
            if let Some(conn) = inner.idle.pop() {
                inner.checked_out += 1;
                return Ok(ConnGuard { pool: self, conn: Some(conn) });
            }
            // Otherwise grow the pool while under the cap.
            if inner.checked_out < POOL_MAX_CONNECTIONS {
                inner.checked_out += 1;
                match self.open_connection() {
                    Ok(conn) => return Ok(ConnGuard { pool: self, conn: Some(conn) }),
                    Err(e) => {
                        inner.checked_out -= 1;
                        return Err(e);
                    }
                }
            }
            // Pool is saturated: wait for a release, bounded by the deadline.
            // The mutex stays held across the idle check and the wait, so a
            // concurrent drop either happens before we check (we see the freed
            // slot) or wakes us via notify — no lost wakeups.
            let now = Instant::now();
            if now >= deadline {
                return Err(anyhow::anyhow!(
                    "database connection pool exhausted ({POOL_MAX_CONNECTIONS} connections busy for \
                     {:?}); a connection guard may be leaked",
                    timeout
                ));
            }
            let (guard, _timeout) = self
                .released
                .wait_timeout(inner, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner = guard;
        }
    }
}

/// RAII handle for a pooled connection. Derefs to [`Connection`] so existing
/// `conn.execute(...)` / `conn.transaction()` call sites work unchanged; the
/// connection returns to the pool when the guard drops.
pub struct ConnGuard<'a> {
    pool: &'a ConnPool,
    conn: Option<Connection>,
}

impl Deref for ConnGuard<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn
            .as_ref()
            .expect("ConnGuard used after connection returned to pool")
    }
}

impl DerefMut for ConnGuard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn
            .as_mut()
            .expect("ConnGuard used after connection returned to pool")
    }
}

impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut inner = lock_unpoison(&self.pool.inner);
            inner.idle.push(conn);
            inner.checked_out -= 1;
            self.pool.released.notify_all();
        }
    }
}

pub struct Database {
    pool: ConnPool,
    db_path: PathBuf,
    db_dir: PathBuf,
    session_cache: Mutex<HashMap<String, (Instant, Option<String>)>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let db_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let db = Self {
            pool: ConnPool::new(path.to_path_buf()),
            db_path: path.to_path_buf(),
            db_dir,
            session_cache: Mutex::new(HashMap::new()),
        };
        // init_schema acquires the first pooled connection, so an unusable
        // path still fails fast here.
        db.init_schema()?;
        db.seed_defaults()?;
        Ok(db)
    }

    pub(super) fn conn(&self) -> ConnGuard<'_> {
        self.pool.acquire().unwrap_or_else(|e| {
            tracing::error!("{e}");
            panic!("database connection unavailable: {e}")
        })
    }

    /// Test-only: shorten the pool acquire timeout so exhaustion regression
    /// tests don't wait the full production timeout. Production never calls
    /// this; the slot stays at the default.
    #[doc(hidden)]
    pub fn set_pool_acquire_timeout(&self, d: Duration) {
        self.pool
            .acquire_timeout_ms
            .store(d.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
    }

    pub(super) fn session_cache(&self) -> MutexGuard<'_, HashMap<String, (Instant, Option<String>)>> {
        lock_unpoison(&self.session_cache)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn db_dir(&self) -> &Path {
        &self.db_dir
    }

    pub fn checkpoint_wal(&self) {
        let conn = self.conn();
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    /// v2.4.0 (review P1-4): the pool replaces the single serialized
    /// `Mutex<Connection>`. This regression test hammers it from more threads
    /// than there are pooled connections to prove: (a) no deadlock when the
    /// pool saturates (waiters block, then get woken on drop), (b) guards
    /// return cleanly so repeated acquire/release cycles never exhaust the
    /// pool, and (c) concurrent writers all commit (WAL + busy_timeout).
    #[test]
    fn pool_survives_parallel_saturation_and_release() {
        let tmp = std::env::temp_dir().join(format!("agy-pool-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = std::sync::Arc::new(Database::open(&tmp.join("pool.db")).expect("open db"));

        // 3x the pool size: forces contention well past POOL_MAX_CONNECTIONS.
        let threads = POOL_MAX_CONNECTIONS * 3;
        let mut handles = Vec::new();
        for t in 0..threads {
            let db = db.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..20 {
                    {
                        let conn = db.conn();
                        conn.execute(
                            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
                             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
                            rusqlite::params![format!("pool_t{t}_k{i}"), "1"],
                        )
                        .expect("pooled write");
                    } // guard drops here -> connection returns to pool
                    let _ = db.conn().query_row("SELECT 1", [], |r| r.get::<_, i64>(0));
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread must not panic");
        }

        // Every write committed and the pool is fully reusable afterwards.
        let conn = db.conn();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM settings WHERE key LIKE 'pool_t%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, (threads * 20) as i64);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A leaked guard must not hang the app forever: acquisition is bounded by
    /// POOL_ACQUIRE_TIMEOUT and then fails loudly instead of blocking.
    #[test]
    fn pool_acquire_is_bounded_when_exhausted() {
        let tmp = std::env::temp_dir().join(format!("agy-pool-ex-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = Database::open(&tmp.join("pool.db")).expect("open db");

        // Hold every pooled connection open from this thread (leak simulation).
        let mut held = Vec::new();
        for _ in 0..POOL_MAX_CONNECTIONS {
            held.push(db.conn());
        }

        // The next acquire must fail (not block forever). Shrink the timeout
        // so the test stays fast instead of waiting the production 10s.
        db.set_pool_acquire_timeout(Duration::from_millis(250));
        let start = Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| db.conn()));
        let elapsed = start.elapsed();
        assert!(result.is_err(), "exhausted pool must fail, not hang");
        assert!(
            elapsed < Duration::from_secs(2),
            "acquire must respect the bounded timeout, took {elapsed:?}"
        );

        drop(held);
        // After release the pool works again.
        let conn = db.conn();
        conn.execute_batch("SELECT 1;").unwrap();

        let _ = std::fs::remove_dir_all(&tmp);
    }
}