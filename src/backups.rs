//! v2.2.2: backup-before-write machinery for agent file-modifying tools.
//! Port of agy-local-web v5.1.4 (src/backups.rs) adapted to the desktop app:
//! the Database layer is typed (no serde_json rows) and there is no subagent
//! parent-linkage query in the hot path, so parent conversation ids are
//! resolved from the subagent_runs ledger at sweep time instead.
//!
//! Every successful file modification (edit / create-overwrite / append /
//! delete) made through an agent turn is mirrored into a per-turn backup set
//! under `<data dir>/file_backups/<cid>/<turn_id>/` BEFORE the bytes change:
//!
//!   * modified / deleted files -> full copy of the original bytes
//!   * overwritten / appended   -> a `.meta.json` sidecar recording what the
//!     tool did, so a human can reconstruct the pre-write state
//!   * newly created files      -> recorded as "created" (no original to keep)
//!
//! Backups survive the turn deliberately (they are the undo trail). Cleanup
//! happens post-confirmation: when the conversation later receives a NEW user
//! message — explicit proof the user saw the result and moved on — any backup
//! sets older than a 24h grace period are pruned. Anything newer is kept, so a
//! just-finished turn is never garbage-collected out from under an undo.
//!
//! The ledger lives in the SQLite `settings` table under key
//! `file_backups:ledger` so it survives restarts and needs no new table.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use uuid::Uuid;

use crate::db::Database;

/// Backups newer than this are never auto-pruned (undo grace window).
const PRUNE_AFTER_SECS: f64 = 24.0 * 3600.0;
/// Hard cap on backup sets kept per conversation (oldest pruned first).
const MAX_SETS_PER_CONV: usize = 20;
/// Refuse to back up files larger than this (binary / build artifacts).
const MAX_BACKUP_BYTES: u64 = 32 * 1024 * 1024;

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Root directory for backup sets. Uses AGY_DATA_DIR when set, else the
/// directory holding the SQLite DB (parent of AGY_DATA_DIR/agy_local.db),
/// else temp.
pub fn backups_root() -> PathBuf {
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
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    return parent.join("file_backups");
                }
            }
        }
    }
    std::env::temp_dir().join("agy_file_backups")
}

/// Set directory for one conversation turn (created lazily on first backup).
pub fn turn_set_dir(cid: &str, turn_id: &str) -> PathBuf {
    backups_root().join(safe_component(cid)).join(safe_component(turn_id))
}

fn safe_component(raw: &str) -> String {
    // Only alphanumerics, '-' and '_' survive. Dots are mapped to '_' so no
    // component can ever be "." or ".." (path traversal) — conversation ids
    // and turn ids are hex, so nothing legitimate needs a dot here.
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if cleaned.is_empty() {
        "conv".to_string()
    } else if cleaned.len() > 96 {
        let mut cut = 96;
        while cut > 0 && !cleaned.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}{}", &cleaned[..cut], &Uuid::new_v4().simple().to_string()[..6])
    } else {
        cleaned.to_string()
    }
}

/// Map an absolute file path to a flat, filesystem-safe backup directory name.
/// Windows-illegal filename characters (`< > : " / \ | ? *` and control chars,
/// including the drive-letter colon in `C:\...`) are mapped to '%'; everything
/// else survives. Truncation is char-boundary safe (UTF-8 paths).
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
    let mut flat = flat;
    if flat.len() > 180 {
        let mut cut = 150;
        while cut > 0 && !flat.is_char_boundary(cut) {
            cut -= 1;
        }
        flat = format!("{}{}", &flat[..cut], &Uuid::new_v4().simple().to_string()[..8]);
    }
    flat
}

/// Record a successful file modification into the turn's backup set.
///
/// `op` is one of: "delete" | "create" | "overwrite" | "append" | "edit".
/// For delete/edit/overwrite we also copy the pre-write bytes (read by the
/// caller BEFORE the tool runs via `read_text_snapshot`). For create/append
/// only a `.meta.json` sidecar is written.
/// `parent_cid` links subagent-child backup sets to their parent conversation
/// (child convs never receive user messages, so the parent's next message is
/// the confirmation signal that makes the set eligible for pruning).
///
/// Returns the backup set directory on success, or None when the file could
/// not be backed up (missing, too large, IO error) — backup failure must
/// never block the user's edit, it only skips the undo copy.
pub fn record_backup(
    db: &Database,
    cid: &str,
    turn_id: &str,
    op: &str,
    target: &Path,
    pre_text: Option<&str>,
    parent_cid: Option<&str>,
) -> Option<PathBuf> {
    let meta = std::fs::metadata(target).ok()?;
    if !meta.is_file() || meta.len() > MAX_BACKUP_BYTES {
        return None;
    }
    let root = backups_root();
    let set_dir = root.join(safe_component(cid)).join(safe_component(turn_id));
    if std::fs::create_dir_all(&set_dir).is_err() {
        return None;
    }
    let name = path_component(target);
    let ts = now_ts();
    // Copy the original bytes for anything destructive to existing content.
    match op {
        "delete" | "edit" | "overwrite" => {
            if let Some(text) = pre_text {
                let _ = std::fs::write(set_dir.join(format!("{name}.orig")), text.as_bytes());
            } else if target.is_file() {
                // Fallback: re-read from disk (caller did not hand us a snapshot).
                if let Ok(bytes) = std::fs::read(target) {
                    let _ = std::fs::write(set_dir.join(format!("{name}.orig")), bytes);
                }
            }
        }
        _ => {}
    }

    let entry = json!({
        "op": op,
        "path": target.display().to_string(),
        "backup_file": format!("{name}.orig"),
        "has_orig": set_dir.join(format!("{name}.orig")).is_file(),
        "size": meta.len(),
        "ts": ts,
    });
    let meta_path = set_dir.join(format!("{name}.meta.json"));
    // The meta sidecar is mandatory: without it the set is useless, and a
    // half-written set dir would be worse than no backup at all. On Windows
    // the pre-sanitization path_component could leave ':' in the file name
    // (drive letter), which NTFS rejects — hence this hard failure check.
    if std::fs::write(&meta_path, serde_json::to_string_pretty(&entry).unwrap_or_default()).is_err() {
        let _ = std::fs::remove_dir_all(&set_dir);
        return None;
    }

    // Ledger entry (append). Ledger is the source of truth for pruning.
    let mut ledger: Vec<Value> = db
        .get_setting("file_backups:ledger")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    ledger.push(json!({
        "cid": cid,
        "turn_id": turn_id,
        "set_dir": set_dir.display().to_string(),
        "created_at": ts,
        "parent_cid": parent_cid.unwrap_or(""),
    }));
    // Keep the ledger bounded; oldest entries beyond the cap are dropped here
    // (their directories are removed by prune_expired below on next sweep).
    if ledger.len() > MAX_SETS_PER_CONV.saturating_mul(4) {
        let drain = ledger.len() - MAX_SETS_PER_CONV.saturating_mul(4);
        ledger.drain(..drain);
    }
    let _ = db.set_setting("file_backups:ledger", &Value::Array(ledger));

    Some(set_dir)
}

/// A backup set that is eligible for post-confirmation cleanup.
#[derive(Debug, Clone)]
pub struct StaleSet {
    pub set_dir: PathBuf,
    pub created_at: f64,
}

/// Delete a backup set directory immediately (subagent child conversations,
/// conversation deletion, explicit user purge). Returns true when something
/// was removed.
pub fn purge_set(cid: &str, turn_id: &str) -> bool {
    let dir = turn_set_dir(cid, turn_id);
    if dir.is_dir() {
        return std::fs::remove_dir_all(&dir).is_ok();
    }
    false
}

/// Scan the ledger + backup root and return sets that are BOTH older than the
/// grace window AND belong to a conversation that has received a new user
/// message since the set was created (the "post-confirmation" signal: the
/// user came back and said something new, proving they saw the result).
pub fn collect_stale_sets(db: &Database) -> Vec<StaleSet> {
    let now = now_ts();
    let mut ledger: Vec<Value> = db
        .get_setting("file_backups:ledger")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    if ledger.is_empty() {
        return Vec::new();
    }
    ledger.retain(|e| e.get("set_dir").is_some());

    // Newest user message per conversation (the confirmation signal).
    // For subagent-child sets the parent conversation's messages count.
    let mut confirm_cids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for entry in &ledger {
        let cid = entry["cid"].as_str().unwrap_or("").to_string();
        let parent = entry["parent_cid"].as_str().unwrap_or("").to_string();
        if !cid.is_empty() {
            confirm_cids.insert(cid);
        }
        if !parent.is_empty() {
            confirm_cids.insert(parent);
        }
    }
    let mut last_user_msg: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for cid in &confirm_cids {
        let last = db
            .get_messages(cid)
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.created_at)
            .fold(0.0f64, f64::max);
        last_user_msg.insert(cid.clone(), last);
    }

    let mut stale = Vec::new();
    let mut kept = Vec::new();
    for entry in ledger {
        let dir = PathBuf::from(entry["set_dir"].as_str().unwrap_or(""));
        let created = entry["created_at"].as_f64().unwrap_or(0.0);
        let cid = entry["cid"].as_str().unwrap_or("").to_string();
        let parent = entry["parent_cid"].as_str().unwrap_or("").to_string();
        let age = now - created;
        // Confirmation = a user message landed after the set was created, in
        // the conversation itself OR (for subagent sets) its parent.
        let own_confirmed = last_user_msg.get(&cid).copied().unwrap_or(0.0) > created;
        let parent_confirmed = !parent.is_empty() && last_user_msg.get(&parent).copied().unwrap_or(0.0) > created;
        if dir.is_dir() && age >= PRUNE_AFTER_SECS && (own_confirmed || parent_confirmed) {
            stale.push(StaleSet { set_dir: dir, created_at: created });
        } else {
            kept.push(entry);
        }
    }

    // Persist the pruned ledger so repeated sweeps stay cheap.
    if !stale.is_empty() {
        let _ = db.set_setting("file_backups:ledger", &Value::Array(kept));
    }
    stale.sort_by(|a, b| a.created_at.partial_cmp(&b.created_at).unwrap_or(std::cmp::Ordering::Equal));
    stale
}

/// Delete stale backup sets (directories + their ledger rows already dropped).
pub fn prune_stale_sets(stale: &[StaleSet]) -> usize {
    let mut removed = 0;
    for s in stale {
        if std::fs::remove_dir_all(&s.set_dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Full cleanup sweep: prune sets confirmed + expired, then enforce the
/// per-conversation cap (oldest sets beyond MAX_SETS_PER_CONV go first,
/// regardless of confirmation). Returns number of directories removed.
pub fn sweep_backups(db: &Database) -> usize {
    let mut removed = prune_stale_sets(&collect_stale_sets(db));

    // Enforce per-conversation cap across everything still on disk.
    let root = backups_root();
    let Ok(conv_dirs) = std::fs::read_dir(&root) else {
        return removed;
    };
    for conv in conv_dirs.flatten() {
        let Ok(sets) = std::fs::read_dir(conv.path()) else {
            continue;
        };
        let mut set_dirs: Vec<(f64, PathBuf)> = sets
            .flatten()
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                if !meta.is_dir() {
                    return None;
                }
                // Use directory mtime as a coarse created_at.
                let created = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                Some((created, e.path()))
            })
            .collect();
        if set_dirs.len() <= MAX_SETS_PER_CONV {
            continue;
        }
        set_dirs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        for (_, dir) in set_dirs.iter().take(set_dirs.len() - MAX_SETS_PER_CONV) {
            if std::fs::remove_dir_all(dir).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Drop every backup set for one conversation (e.g. after the conversation
/// itself is deleted, or when a subagent child conversation is retired).
/// Returns number of directories removed.
pub fn purge_conversation(db: &Database, cid: &str) -> usize {
    let root = backups_root().join(safe_component(cid));
    let mut removed = 0;
    if root.is_dir() && std::fs::remove_dir_all(&root).is_ok() {
        removed += 1;
    }
    // Also drop ledger rows for this conversation.
    if let Some(Value::Array(ledger)) = db.get_setting("file_backups:ledger") {
        let kept: Vec<Value> = ledger
            .into_iter()
            .filter(|e| e["cid"].as_str() != Some(cid))
            .collect();
        let _ = db.set_setting("file_backups:ledger", &Value::Array(kept));
    }
    removed
}

/// Human-readable summary of pending backup sets (for the ops API / debug).
pub fn backup_status(db: &Database) -> Value {
    let root = backups_root();
    let ledger: Vec<Value> = db
        .get_setting("file_backups:ledger")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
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

    /// Serializes the env-var-driven tests (cargo runs tests in parallel
    /// threads within one binary; AGY_DATA_DIR is process-global).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn safe_component_blocks_traversal() {
        assert_eq!(safe_component("../../etc"), "______etc");
        assert_eq!(safe_component(".."), "__");
        assert_eq!(safe_component("abc-123_x.y"), "abc-123_x_y");
        assert_eq!(safe_component("we ird/name"), "we_ird_name");
    }

    #[test]
    fn path_component_flattens_and_caps() {
        let long = Path::new("/a/very/long/path/that/keeps/going/and/going/and/going/file.txt");
        let c = path_component(long);
        assert!(c.starts_with('%'));
        assert!(!c.contains('/'));
        let short = path_component(Path::new("/tmp/x.rs"));
        assert_eq!(short, "%tmp%x.rs");
    }

    #[test]
    fn path_component_windows_illegal_chars() {
        // Windows rejects < > : " / \ | ? * in file names — including the
        // drive-letter colon in C:\... paths (this was the Windows CI failure:
        // unsanitized ':' made every .orig/.meta.json write fail silently).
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
    fn backups_root_prefers_env() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // AGY_DATA_DIR wins when set.
        std::env::set_var("AGY_DATA_DIR", "/tmp/agy-test-data");
        std::env::remove_var("AGY_WEB_DB_PATH");
        assert_eq!(backups_root(), PathBuf::from("/tmp/agy-test-data/file_backups"));
        // Falls back to DB parent.
        std::env::remove_var("AGY_DATA_DIR");
        std::env::set_var("AGY_WEB_DB_PATH", "/tmp/agy-test-data/agy_local.db");
        assert_eq!(backups_root(), PathBuf::from("/tmp/agy-test-data/file_backups"));
        std::env::remove_var("AGY_WEB_DB_PATH");
    }

    /// End-to-end: record a backup, verify the .orig copy and ledger entry,
    /// then confirm sweep keeps fresh sets and prunes old confirmed ones.
    #[test]
    fn record_and_sweep_lifecycle() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("agy-bk-fn-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("AGY_DATA_DIR", tmp.display().to_string());
        std::env::remove_var("AGY_WEB_DB_PATH");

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

        // A real file to back up.
        let target = tmp.join("notes.txt");
        std::fs::write(&target, "original content\n").unwrap();

        // Record an edit backup with the pre-write text.
        let set = record_backup(&db, &cid, "turn1", "edit", &target, Some("original content\n"), None);
        assert!(set.is_some(), "record_backup should succeed");
        let set_dir = set.unwrap();
        let files: Vec<String> = set_dir
            .read_dir()
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(files.iter().any(|f| f.ends_with(".orig")), "set should hold the .orig copy: {files:?}");
        assert!(files.iter().any(|f| f.ends_with(".meta.json")), "set should hold a .meta.json sidecar: {files:?}");

        // Ledger has one entry.
        let ledger: Vec<Value> = db
            .get_setting("file_backups:ledger")
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger[0]["cid"].as_str().unwrap(), cid);

        // Fresh set: no user message yet -> not confirmed -> sweep keeps it.
        let removed = sweep_backups(&db);
        assert_eq!(removed, 0, "fresh unconfirmed set must survive sweep");

        // Age the ledger entry beyond the grace window, then add a user message
        // (the confirmation signal) and sweep again.
        {
            let aged: Vec<Value> = ledger
                .iter()
                .map(|e| {
                    let mut e2 = e.clone();
                    e2["created_at"] = json!(now_ts() - PRUNE_AFTER_SECS - 60.0);
                    e2
                })
                .collect();
            let _ = db.set_setting("file_backups:ledger", &Value::Array(aged));
        }
        db.add_message(&cid, "user", "looks good, next task", "done").unwrap();
        let removed = sweep_backups(&db);
        assert_eq!(removed, 1, "aged confirmed set should be pruned");
        assert!(!set_dir.exists(), "pruned set directory should be gone");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}