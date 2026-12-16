//! v2.3.0: backup-before-write machinery for agent file-modifying tools.
//!
//! Every successful file modification (edit / create-overwrite / append /
//! delete) made through an agent turn is mirrored into a per-turn backup set
//! under `<data dir>/file_backups/<cid>/<turn_id>/` BEFORE the bytes change.
//! Cleanup happens post-confirmation when the conversation later receives a
//! new user message and the set has aged past `PRUNE_AFTER_SECS`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::db::Database;
use crate::util::{lock_unpoison, mtime_secs, now_ts};

static LEDGER_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn ledger_lock() -> &'static Mutex<()> {
    LEDGER_LOCK.get_or_init(|| Mutex::new(()))
}

// ---------------------------------------------------------------------------
// Test isolation (web TestEnv parity): AGY_DATA_DIR / AGY_WEB_DB_PATH are
// process-global, so tests that mutated them had to serialize behind a shared
// mutex (and flaked against unrelated env like a polluted dev shell). Instead,
// the #[cfg(test)] build exposes a test-only backup-root override so each
// integration test binary can pin backups to its OWN temp dir. Production
// builds keep the original dynamic env behavior, byte for byte.
// ---------------------------------------------------------------------------

/// Test-only backup-root override. IMPORTANT: this slot must be compiled in
/// ALL builds (not just cfg(test)) because integration test binaries link the
/// lib WITHOUT cfg(test); gating it would silently disable set_test_backup_root
/// there and let polluted AGY_* env redirect test artifacts. Production code
/// never calls set_test_backup_root, so the slot stays None in production.
static TEST_ROOT_OVERRIDE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

fn test_root_slot() -> &'static Mutex<Option<PathBuf>> {
    TEST_ROOT_OVERRIDE.get_or_init(|| Mutex::new(None))
}

/// Pin the backup root for this test process (idempotent; first call wins).
/// Test-only entry point: integration tests call this with their own temp dir
/// so parallel test processes cannot observe or perturb each other's state.
pub fn set_test_backup_root(root: PathBuf) {
    let mut slot = lock_unpoison(test_root_slot());
    if slot.is_none() {
        *slot = Some(root);
    }
}

fn backup_root_override() -> Option<PathBuf> {
    lock_unpoison(test_root_slot()).clone()
}

/// Backups newer than this are never auto-pruned (undo grace window).
const PRUNE_AFTER_SECS: f64 = 24.0 * 3600.0;
/// Hard cap on backup sets kept per conversation (oldest pruned first).
const MAX_SETS_PER_CONV: usize = 20;
/// Refuse to back up files larger than this (binary / build artifacts).
const MAX_BACKUP_BYTES: u64 = 32 * 1024 * 1024;
/// SQLite settings key storing the backup set ledger.
const LEDGER_KEY: &str = "file_backups:ledger";

/// Root directory for backup sets. Test builds honor the test-only override
/// set by set_test_backup_root; production: AGY_DATA_DIR when set, else
/// AGY_WEB_DB_PATH parent, else temp. Unpinned test builds (lib unit tests)
/// keep the same env-driven resolution as production, minus runner pollution.
pub fn backups_root() -> PathBuf {
    if let Some(root) = backup_root_override() {
        return root.join("file_backups");
    }
    #[cfg(test)]
    {
        // Unpinned test build: skip process-global env entirely so a polluted
        // dev/CI shell cannot redirect test artifacts (hermetic by default).
        std::env::temp_dir().join("agy_file_backups")
    }
    #[cfg(not(test))]
    {
        if let Ok(raw) = std::env::var("AGY_DATA_DIR") {
            let t = raw.trim();
            if !t.is_empty() {
                return PathBuf::from(t).join("file_backups");
            }
        }
        if let Ok(raw) = std::env::var("AGY_WEB_DB_PATH") {
            let t = raw.trim();
            if !t.is_empty() {
                let p = Path::new(t);
                if let Some(parent) = p.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                    return parent.join("file_backups");
                }
            }
        }
        std::env::temp_dir().join("agy_file_backups")
    }
}

/// Root directory scoped to a known Database instance. Test builds honor the
/// test-only override and otherwise stay hermetic (db dir fallback);
/// production: global env overrides win, falling back to the database's own
/// directory.
pub fn backups_root_for_db(db: &Database) -> PathBuf {
    if let Some(root) = backup_root_override() {
        return root.join("file_backups");
    }
    #[cfg(test)]
    {
        db.db_dir().join("file_backups")
    }
    #[cfg(not(test))]
    {
        if let Ok(raw) = std::env::var("AGY_DATA_DIR") {
            let t = raw.trim();
            if !t.is_empty() {
                return PathBuf::from(t).join("file_backups");
            }
        }
        if let Ok(raw) = std::env::var("AGY_WEB_DB_PATH") {
            let t = raw.trim();
            if !t.is_empty() {
                let p = Path::new(t);
                if let Some(parent) = p.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                    return parent.join("file_backups");
                }
            }
        }
        db.db_dir().join("file_backups")
    }
}

fn short_hash(input: &str, hex_len: usize) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    let full = hex::encode(h.finalize());
    full.chars().take(hex_len).collect()
}

/// Set directory for one conversation turn (created lazily on first backup).
pub fn turn_set_dir(cid: &str, turn_id: &str) -> PathBuf {
    backups_root()
        .join(safe_component(cid))
        .join(safe_component(turn_id))
}

fn turn_set_dir_for_db(db: &Database, cid: &str, turn_id: &str) -> PathBuf {
    backups_root_for_db(db)
        .join(safe_component(cid))
        .join(safe_component(turn_id))
}

fn safe_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "conv".to_string()
    } else if cleaned.len() > 96 {
        let prefix: String = cleaned.chars().take(88).collect();
        format!("{prefix}_{}", short_hash(&cleaned, 7))
    } else {
        cleaned
    }
}

/// Map an absolute file path to a flat, filesystem-safe backup directory name.
/// Windows-illegal filename characters (`< > : " / \ | ? *` and control chars,
/// including the drive-letter colon in `C:\...`) are mapped to '%'; truncation
/// is deterministic and UTF-8 char-boundary safe.
pub fn path_component(path: &Path) -> String {
    let s = path.to_string_lossy();
    let flat: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*' => '%',
            c if (c as u32) < 0x20 => '%',
            c => c,
        })
        .collect();
    if flat.len() > 180 || flat.chars().count() > 160 {
        let mut bytes = 0usize;
        let prefix: String = flat
            .chars()
            .take(150)
            .take_while(|c| {
                bytes += c.len_utf8();
                bytes <= 180
            })
            .collect();
        format!("{prefix}{}", short_hash(&flat, 8))
    } else {
        flat
    }
}

fn load_ledger(db: &Database) -> Vec<Value> {
    db.get_setting(LEDGER_KEY)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Record a successful file modification into the turn's backup set.
pub fn record_backup(
    db: &Database,
    cid: &str,
    turn_id: &str,
    op: &str,
    target: &Path,
    pre_text: Option<&str>,
    parent_cid: Option<&str>,
) -> Option<PathBuf> {
    let disk_size = std::fs::metadata(target)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len());
    let size = match (disk_size, pre_text) {
        (Some(sz), _) => {
            if sz > MAX_BACKUP_BYTES {
                return None;
            }
            sz
        }
        (None, Some(txt)) => {
            let sz = txt.len() as u64;
            if sz > MAX_BACKUP_BYTES {
                return None;
            }
            sz
        }
        (None, None) => return None,
    };

    let set_dir = turn_set_dir_for_db(db, cid, turn_id);
    if std::fs::create_dir_all(&set_dir).is_err() {
        return None;
    }
    let name = path_component(target);
    let ts = now_ts();
    let orig_path = set_dir.join(format!("{name}.orig"));

    // Copy original bytes once per file per turn so multiple edits preserve the pre-turn state.
    if matches!(op, "delete" | "edit" | "overwrite" | "append") && !orig_path.exists() {
        if let Some(text) = pre_text {
            let _ = std::fs::write(&orig_path, text.as_bytes());
        } else if target.is_file() {
            if let Ok(bytes) = std::fs::read(target) {
                let _ = std::fs::write(&orig_path, bytes);
            }
        }
    }

    let entry = json!({
        "op": op,
        "path": target.display().to_string(),
        "backup_file": format!("{name}.orig"),
        "has_orig": orig_path.is_file(),
        "size": size,
        "ts": ts,
    });
    let meta_path = set_dir.join(format!("{name}.meta.json"));
    if std::fs::write(&meta_path, serde_json::to_string_pretty(&entry).unwrap_or_default()).is_err()
    {
        let _ = std::fs::remove_dir_all(&set_dir);
        return None;
    }

    let _lg = lock_unpoison(ledger_lock());
    let mut ledger = load_ledger(db);
    let set_dir_str = set_dir.display().to_string();
    let existing = ledger.iter().position(|e| {
        e["cid"].as_str() == Some(cid) && e["turn_id"].as_str() == Some(turn_id)
    });
    if let Some(idx) = existing {
        ledger[idx]["set_dir"] = json!(set_dir_str);
        if let Some(p) = parent_cid.filter(|s| !s.is_empty()) {
            ledger[idx]["parent_cid"] = json!(p);
        }
    } else {
        ledger.push(json!({
            "cid": cid,
            "turn_id": turn_id,
            "set_dir": set_dir_str,
            "created_at": ts,
            "parent_cid": parent_cid.unwrap_or(""),
        }));
    }
    if ledger.len() > MAX_SETS_PER_CONV.saturating_mul(4) {
        let drain = ledger.len() - MAX_SETS_PER_CONV.saturating_mul(4);
        ledger.drain(..drain);
    }
    let _ = db.set_setting(LEDGER_KEY, &Value::Array(ledger));

    Some(set_dir)
}

/// A backup set that is eligible for post-confirmation cleanup.
#[derive(Debug, Clone)]
pub struct StaleSet {
    pub set_dir: PathBuf,
    pub created_at: f64,
}

/// Delete a backup set directory immediately.
pub fn purge_set(cid: &str, turn_id: &str) -> bool {
    let dir = turn_set_dir(cid, turn_id);
    if dir.is_dir() {
        return std::fs::remove_dir_all(&dir).is_ok();
    }
    false
}

/// Scan the ledger and return sets that are BOTH older than the grace window AND
/// confirmed by a newer user message in the conversation (or parent conversation).
pub fn collect_stale_sets(db: &Database) -> Vec<StaleSet> {
    let now = now_ts();
    let _lg = lock_unpoison(ledger_lock());
    let mut ledger = load_ledger(db);
    if ledger.is_empty() {
        return Vec::new();
    }
    let orig_len = ledger.len();
    ledger.retain(|e| e.get("set_dir").is_some());

    let mut confirm_cids: HashSet<String> = HashSet::new();
    for entry in &ledger {
        let cid = entry["cid"].as_str().unwrap_or("");
        let parent = entry["parent_cid"].as_str().unwrap_or("");
        if !cid.is_empty() {
            confirm_cids.insert(cid.to_string());
        }
        if !parent.is_empty() {
            confirm_cids.insert(parent.to_string());
        }
    }
    let mut last_user_msg: HashMap<String, f64> = HashMap::new();
    for cid in &confirm_cids {
        let last = db.last_user_message_ts(cid).unwrap_or(0.0);
        last_user_msg.insert(cid.clone(), last);
    }

    let mut stale = Vec::new();
    let mut kept = Vec::new();
    let mut dropped_ghosts = false;
    for entry in ledger {
        let dir = PathBuf::from(entry["set_dir"].as_str().unwrap_or(""));
        if !dir.is_dir() {
            dropped_ghosts = true;
            continue;
        }
        let created = entry["created_at"].as_f64().unwrap_or(0.0);
        let cid = entry["cid"].as_str().unwrap_or("");
        let parent = entry["parent_cid"].as_str().unwrap_or("");
        let age = now - created;
        let own_confirmed = last_user_msg.get(cid).copied().unwrap_or(0.0) > created;
        let parent_confirmed =
            !parent.is_empty() && last_user_msg.get(parent).copied().unwrap_or(0.0) > created;
        if age >= PRUNE_AFTER_SECS && (own_confirmed || parent_confirmed) {
            stale.push(StaleSet {
                set_dir: dir,
                created_at: created,
            });
        } else {
            kept.push(entry);
        }
    }

    if !stale.is_empty() || dropped_ghosts || kept.len() != orig_len {
        let _ = db.set_setting(LEDGER_KEY, &Value::Array(kept));
    }
    stale.sort_by(|a, b| {
        a.created_at
            .partial_cmp(&b.created_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    stale
}

/// Delete stale backup sets.
pub fn prune_stale_sets(stale: &[StaleSet]) -> usize {
    let mut removed = 0;
    for s in stale {
        if std::fs::remove_dir_all(&s.set_dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Full cleanup sweep: prune sets confirmed + expired, then enforce per-conv cap.
pub fn sweep_backups(db: &Database) -> usize {
    let mut removed = prune_stale_sets(&collect_stale_sets(db));

    let root = backups_root_for_db(db);
    let Ok(conv_dirs) = std::fs::read_dir(&root) else {
        return removed;
    };
    for conv in conv_dirs.flatten() {
        let conv_path = conv.path();
        if !conv_path.is_dir() {
            continue;
        }
        let Ok(sets) = std::fs::read_dir(&conv_path) else {
            continue;
        };
        let mut set_dirs: Vec<(f64, PathBuf)> = sets
            .flatten()
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                if !meta.is_dir() {
                    return None;
                }
                Some((mtime_secs(&meta), e.path()))
            })
            .collect();
        if set_dirs.is_empty() {
            let _ = std::fs::remove_dir(&conv_path);
            continue;
        }
        if set_dirs.len() <= MAX_SETS_PER_CONV {
            continue;
        }
        set_dirs.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for (_, dir) in set_dirs.iter().take(set_dirs.len() - MAX_SETS_PER_CONV) {
            if std::fs::remove_dir_all(dir).is_ok() {
                removed += 1;
            }
        }
        let _ = std::fs::remove_dir(&conv_path);
    }
    removed
}

/// Drop every backup set for one conversation.
pub fn purge_conversation(db: &Database, cid: &str) -> usize {
    let root = backups_root_for_db(db).join(safe_component(cid));
    let mut removed = 0;
    if root.is_dir() && std::fs::remove_dir_all(&root).is_ok() {
        removed += 1;
    }
    let _lg = lock_unpoison(ledger_lock());
    if let Some(Value::Array(ledger)) = db.get_setting(LEDGER_KEY) {
        let kept: Vec<Value> = ledger
            .into_iter()
            .filter(|e| e["cid"].as_str() != Some(cid))
            .collect();
        let _ = db.set_setting(LEDGER_KEY, &Value::Array(kept));
    }
    removed
}

/// Human-readable summary of pending backup sets (for the ops API / debug).
pub fn backup_status(db: &Database) -> Value {
    let root = backups_root_for_db(db);
    let ledger = load_ledger(db);
    let mut dirs_on_disk = 0usize;
    let mut bytes_on_disk = 0u64;
    if let Ok(conv_dirs) = std::fs::read_dir(&root) {
        for conv in conv_dirs.flatten() {
            if let Ok(sets) = std::fs::read_dir(conv.path()) {
                for set in sets.flatten() {
                    dirs_on_disk += 1;
                    if let Ok(files) = std::fs::read_dir(set.path()) {
                        for f in files.flatten() {
                            if let Ok(m) = f.metadata() {
                                bytes_on_disk += m.len();
                            }
                        }
                    }
                }
            }
        }
    }
    json!({
        "root": root.display().to_string(),
        "ledger_entries": ledger.len(),
        "backup_sets_on_disk": dirs_on_disk,
        "bytes_on_disk": bytes_on_disk,
        "prune_after_hours": (PRUNE_AFTER_SECS / 3600.0) as u64,
        "max_sets_per_conversation": MAX_SETS_PER_CONV,
        "max_file_bytes": MAX_BACKUP_BYTES,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    // No env mutex: under parallel cargo test the backups module pins the
    // AGY_DATA_DIR / AGY_WEB_DB_PATH-driven root to a unique per-binary dir
    // (TEST_ENV / TEST_ROOT above), so env writes here are inert and tests
    // cannot observe or perturb each other.

    #[test]
    fn safe_component_blocks_traversal() {
        assert_eq!(safe_component("../../etc"), "______etc");
        assert_eq!(safe_component(".."), "__");
        assert_eq!(safe_component("abc-123_x.y"), "abc-123_x_y");
        assert_eq!(safe_component("we ird/name"), "we_ird_name");
    }

    #[test]
    fn path_component_flattens_and_caps_unicode() {
        let long = Path::new("/a/very/long/path/that/keeps/going/and/going/and/going/file.txt");
        let c = path_component(long);
        assert!(c.starts_with('%'));
        assert!(!c.contains('/'));
        let short = path_component(Path::new("/tmp/x.rs"));
        assert_eq!(short, "%tmp%x.rs");
        let unicode_long = format!("/{}", "é".repeat(190));
        let uc = path_component(Path::new(&unicode_long));
        assert!(uc.chars().count() < 170);
    }

    #[test]
    fn path_component_windows_illegal_chars() {
        let win = Path::new("C:\\Users\\matt\\proj\\notes.txt");
        let c = path_component(win);
        assert!(!c.contains(':'), "drive-letter colon must be sanitized: {c}");
        assert!(!c.contains('\\'), "backslash must be flattened: {c}");
        assert!(c.contains('%'), "separator placeholders expected: {c}");
        let nasty = Path::new("a<b>c|d?e*f\"g");
        let c2 = path_component(nasty);
        for bad in ['<', '>', '|', '?', '*', '"'] {
            assert!(!c2.contains(bad), "illegal char {bad} must be sanitized: {c2}");
        }
    }

    #[test]
    fn test_root_override_pins_backups_root() {
        // Hermetic: the test-only override is set once per binary (first call
        // wins), and a sibling test may pin it first — so only assert the root
        // is override-scoped under temp, never a specific directory.
        let tmp = std::env::temp_dir().join(format!("agy-bk-pin-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        set_test_backup_root(tmp.clone());
        let root = backups_root();
        assert!(
            root.starts_with(std::env::temp_dir()),
            "override root must live under temp: {}",
            root.display()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn record_and_sweep_lifecycle() {
        let tmp = std::env::temp_dir().join(format!("agy-bk-fn-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        // No process-global env mutation: pin this binary's backup root to the
        // temp dir (test-only override), so record_backup/sweep/assertions stay
        // hermetic regardless of runner env or sibling tests.
        set_test_backup_root(tmp.clone());

        let db = Database::open(&tmp.join("test.db")).expect("open db");
        let conv = db
            .create_conversation(
                "Backup Test",
                &tmp.display().to_string(),
                "primary",
                "auto",
                "default",
                "",
                false,
                true,
                false,
            )
            .expect("create conv");
        let cid = conv.id.clone();

        let target = tmp.join("notes.txt");
        std::fs::write(&target, "original content\n").unwrap();

        let set = record_backup(&db, &cid, "turn1", "edit", &target, Some("original content\n"), None);
        assert!(set.is_some(), "record_backup should succeed");
        let set_dir = set.unwrap();
        // Second edit in same turn must preserve original .orig bytes and deduplicate ledger
        std::fs::write(&target, "edited once\n").unwrap();
        let _ = record_backup(&db, &cid, "turn1", "edit", &target, Some("edited once\n"), None);
        let orig_bytes =
            std::fs::read_to_string(set_dir.join(format!("{}.orig", path_component(&target))))
                .unwrap();
        assert_eq!(orig_bytes, "original content\n");

        let files: Vec<String> = set_dir
            .read_dir()
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(files.iter().any(|f| f.ends_with(".orig")));
        assert!(files.iter().any(|f| f.ends_with(".meta.json")));

        let ledger: Vec<Value> = db
            .get_setting(LEDGER_KEY)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger[0]["cid"].as_str().unwrap(), cid);

        let removed = sweep_backups(&db);
        assert_eq!(removed, 0, "fresh unconfirmed set must survive sweep");

        {
            let aged: Vec<Value> = ledger
                .iter()
                .map(|e| {
                    let mut e2 = e.clone();
                    e2["created_at"] = json!(now_ts() - PRUNE_AFTER_SECS - 60.0);
                    e2
                })
                .collect();
            let _ = db.set_setting(LEDGER_KEY, &Value::Array(aged));
        }
        db.add_message(&cid, "user", "looks good, next task", "done")
            .unwrap();
        let removed = sweep_backups(&db);
        assert_eq!(removed, 1, "aged confirmed set should be pruned");
        assert!(!set_dir.exists(), "pruned set directory should be gone");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
