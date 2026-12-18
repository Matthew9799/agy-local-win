//! llama.cpp slot persistence & prompt-cache helpers (agy-local-win v2.6.0).
//!
//! Slot behaviour (verified against upstream llama.cpp sources —
//! tools/server/README.md, discussions #8947/#13606/#15530, common/arg.cpp):
//! - The server keeps N KV slots (`--parallel`); each request is assigned to
//!   the slot with the best prompt-prefix match (`--slot-prompt-similarity`,
//!   default 0.10) and `cache_prompt` (default true) reuses the common prefix
//!   instead of re-evaluating it. `--cache-reuse N` additionally allows
//!   reusing >=N tokens via KV shifting when prefixes differ slightly. A hit
//!   requires a byte-identical prefix (text, whitespace, punctuation, role).
//! - `POST /slots/{id}?action=save|restore|erase {"filename": ...}` moves a
//!   slot's full KV state to/from `<slot-save-path>/<filename>`; restore takes
//!   ~seconds instead of a full re-prefill. Requires the server to run with
//!   `--slot-save-path`.
//! - `-cram N` (`--cache-ram`, upstream PR #16391, merged 2025-10-09) keeps
//!   evicted slot KV in host RAM up to N MiB so switching chats hot-swaps
//!   state back in milliseconds. Newer builds add `-cdisk/--cache-disk`.
//!
//! This module owns the win-side half of the "golden prefill" experience:
//! Tier 1 bakes/restores the static system prompt into a saved slot so the
//! first turn of a boot starts pre-warmed; Tier 2 snapshots idle
//! conversations so switching back is a restore, not a re-prefill.
//!
//! All operations are best-effort: any probe/save/restore failure degrades
//! silently to the normal prefill path and never blocks a turn.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::{AppConfig, EngineConfig};
use crate::db::Database;

/// Setting key toggling the whole feature (default ON).
pub const SETTING_KEY: &str = "llama_slot_caching";

/// Setting key: bake/restore the static system prompt into a "golden" saved
/// slot so the first turn of every boot starts pre-warmed (Tier 1).
pub const SETTING_KEY_GOLDEN: &str = "llama_golden_prefill";

/// Setting key: MiB reserved for the server's `-cram` host-RAM prompt cache
/// (default 4096). Written into config.json's `engine.cache_ram_mib` and
/// passed to llama-server as `--cram <N>`.
pub const SETTING_KEY_CRAM_MIB: &str = "llama_cram_mib";

/// Setting key: block chat submission until the golden prefill is baked or
/// restored (default ON). Mirrors agy-local-web `llama_golden_blocking`: with
/// it OFF the first message pays the full static prefix prefill again; with it
/// ON the UI shows a progress banner while the bake/restore runs once per boot
/// (or after a stale-hash re-bake).
pub const SETTING_KEY_BLOCKING: &str = "llama_golden_blocking";

/// Setting key holding the SHA-256 of the static prefix the current golden
/// slot file was baked from (hex). Any mismatch between this hash and the
/// current prefix (persona edit, mandatory-notes toggle, first run) marks the
/// bake stale; the blocking path then re-bakes before the first message.
const SETTING_KEY_GOLDEN_HASH: &str = "llama_golden_prefix_hash";

/// Setting key holding the golden bake/restore bookkeeping blob
/// (`{phase, pct, detail, ts, hash, error}`) surfaced by the status endpoint
/// so the UI can render a live progress bar during the blocking bake.
const SETTING_KEY_GOLDEN_PROGRESS: &str = "llama_golden_progress";

/// Lifecycle phase of a golden bake/restore, surfaced to the UI.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GoldenPhase {
    /// Nothing running; the slot is warm or the feature is off.
    Idle,
    /// Waiting for the engine to come online before probing slots.
    WaitingEngine,
    /// Restoring the baked golden file into slot 0.
    Restoring,
    /// Baking the golden slot from scratch (first run or stale hash).
    Baking,
    /// The last attempt failed; the error text is in the progress blob.
    Failed,
}

impl GoldenPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            GoldenPhase::Idle => "idle",
            GoldenPhase::WaitingEngine => "waiting_engine",
            GoldenPhase::Restoring => "restoring",
            GoldenPhase::Baking => "baking",
            GoldenPhase::Failed => "failed",
        }
    }
}

fn phase_to_u8(p: GoldenPhase) -> u8 {
    match p {
        GoldenPhase::Idle => 0,
        GoldenPhase::WaitingEngine => 1,
        GoldenPhase::Restoring => 2,
        GoldenPhase::Baking => 3,
        GoldenPhase::Failed => 4,
    }
}

fn u8_to_phase(n: u8) -> GoldenPhase {
    match n {
        1 => GoldenPhase::WaitingEngine,
        2 => GoldenPhase::Restoring,
        3 => GoldenPhase::Baking,
        4 => GoldenPhase::Failed,
        _ => GoldenPhase::Idle,
    }
}

/// Live golden bake/restore phase (atomic so status polls never block).
static GOLDEN_PHASE: AtomicU8 = AtomicU8::new(0);

fn set_phase(p: GoldenPhase) {
    GOLDEN_PHASE.store(phase_to_u8(p), Ordering::SeqCst);
}

/// Current live golden bake/restore phase (cheap; safe to poll).
pub fn golden_phase() -> GoldenPhase {
    u8_to_phase(GOLDEN_PHASE.load(Ordering::SeqCst))
}

/// True when a blocking golden bake/restore is currently in flight.
pub fn golden_work_in_flight() -> bool {
    matches!(
        golden_phase(),
        GoldenPhase::WaitingEngine | GoldenPhase::Restoring | GoldenPhase::Baking
    )
}

fn write_progress(db: &Database, phase: GoldenPhase, pct: u8, detail: &str, error: &str) {
    let _ = db.set_setting(
        SETTING_KEY_GOLDEN_PROGRESS,
        &json!({
            "phase": phase.as_str(),
            "pct": pct,
            "detail": detail,
            "error": error,
            "ts": now_secs_f64(),
        }),
    );
}

/// Last persisted golden progress blob (for the status endpoint / UI).
pub fn golden_progress(db: &Database) -> Value {
    db.get_setting(SETTING_KEY_GOLDEN_PROGRESS).unwrap_or(json!({
        "phase": "idle",
        "pct": 0,
        "detail": "",
        "error": "",
    }))
}

fn clear_progress(db: &Database) {
    let _ = db.delete_setting(SETTING_KEY_GOLDEN_PROGRESS);
}

/// Directory (inside the app data dir) holding saved-slot state files; the
/// managed llama-server is launched with `--slot-save-path <this dir>`.
pub const SLOT_CACHE_SUBDIR: &str = "slot_cache";

/// Server-side filename of the baked golden system-prompt slot (Tier 1).
pub const GOLDEN_SLOT_FILENAME: &str = "agy_golden_system.bin";

/// Server-side filename prefix for per-conversation snapshots (Tier 2).
pub const CONV_SLOT_PREFIX: &str = "agy_conv_";

/// Default `-cram` budget in MiB when the setting is absent.
pub const DEFAULT_CRAM_MIB: i64 = 4096;

/// Max saved-slot files kept per conversation (older ones are swept).
const CONV_SLOT_MAX_FILES: usize = 4;

/// How many conversation snapshots one idle sweep may write.
const IDLE_SWEEP_BATCH: usize = 3;

/// Minimum transcript bytes before a conversation snapshot is worth saving.
const MIN_SNAPSHOT_BYTES: usize = 400;

/// Skip conversations snapshotted more recently than this (seconds).
const SNAPSHOT_COOLDOWN_SECS: f64 = 600.0;

/// In-flight guard for the turn-start golden restore (one at a time).
static GOLDEN_RESTORE_BUSY: AtomicBool = AtomicBool::new(false);

/// Serialized guard for the idle sweep loop (one sweep at a time).
static IDLE_SWEEP_BUSY: AtomicBool = AtomicBool::new(false);

/// Per-process marker: the golden slot is warm this run (baked or restored),
/// so the turn-start hook skips all probing.
static GOLDEN_READY_THIS_RUN: AtomicBool = AtomicBool::new(false);

/// Remember the slot-cache dir of the last healthy server so a restart
/// (fresh, empty slot RAM) can be detected without re-probing every turn.
static LAST_HEALTHY_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

fn now_secs_f64() -> f64 {
    UNIX_EPOCH.elapsed().map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Slot-cache directory for this deployment: `<data_dir>/slot_cache`.
pub fn slot_cache_dir(cfg: &AppConfig) -> PathBuf {
    cfg.data_dir.join(SLOT_CACHE_SUBDIR)
}

fn conv_slot_filename(cid: &str) -> String {
    format!("{CONV_SLOT_PREFIX}{cid}.bin")
}

/// True when the golden slot is already warm in this process.
pub fn golden_ready_this_run() -> bool {
    GOLDEN_READY_THIS_RUN.load(Ordering::SeqCst)
}

/// Feature gate: `engine.slot_caching` (default ON). The win engine always
/// targets the managed local llama-server, so no provider probe is needed
/// here (unlike agy-local-web, which can point at any provider).
pub fn slot_caching_enabled(ec: &EngineConfig) -> bool {
    ec.slot_caching
}

fn golden_enabled(ec: &EngineConfig) -> bool {
    ec.golden_prefill
}

/// Current `-cram` budget (MiB) from engine config. 0 disables the RAM cache;
/// negative is treated as "no limit" by the server.
pub fn cram_mib(ec: &EngineConfig) -> i64 {
    ec.cache_ram_mib
}

/// Probe the server's slot-management surface. Returns
/// `(n_slots, slot_save_supported)` when `/slots` answers, else None.
///
/// Capability detection (v2.7.1): the `/slots` JSON does NOT reliably expose a
/// `slot_save_path` field across llama.cpp builds (verified empirically against
/// build b13368: the field is absent even when the server runs with
/// `--slot-save-path` and save/restore work). The authoritative signal is the
/// save ACTION itself: a server without `--slot-save-path` answers
/// `POST /slots/0?action=save` with HTTP 501
/// (`"This server does not support slots action. Start it with
/// --slot-save-path"`), while a supported server returns 200 (or a 4xx for a
/// bad filename, which still proves the action exists). So we probe with a
/// throwaway save and treat 501 as "unsupported".
/// Tri-state result of probing the server's slot surface, so the blocking
/// startup gate can tell "server still loading" (keep waiting) apart from
/// "server answered but has no /slots route" (fail fast — it never will have
/// one, e.g. a mock endpoint or a slot-less llama build).
#[derive(Debug)]
enum SlotProbe {
    /// `/slots` answered with a non-empty slot list: `(n_slots, save_supported)`.
    Ready(usize, bool),
    /// The server responded to `/slots` but the route is missing/empty/non-JSON
    /// (404/405 or an empty array). Waiting longer will not change this.
    NoRoute,
    /// Connection error / timeout / non-success HTTP: the server may still be
    /// loading, so the caller may keep polling.
    Unreachable,
}

/// Probe the server's slot-management surface (tri-state; see [`SlotProbe`]).
async fn probe_slot_support(
    client: &reqwest::Client,
    base_url: &str,
) -> SlotProbe {
    let root = root_url(base_url);
    if root.is_empty() {
        return SlotProbe::Unreachable;
    }
    let resp = match client
        .get(format!("{root}/slots"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return SlotProbe::Unreachable,
    };
    let status = resp.status();
    if !status.is_success() {
        // 404/405 = the server is up but has no /slots route (mock endpoints,
        // slot-less builds): fail fast instead of polling for 90s.
        if status.as_u16() == 404 || status.as_u16() == 405 {
            return SlotProbe::NoRoute;
        }
        return SlotProbe::Unreachable;
    }
    let arr: Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return SlotProbe::NoRoute,
    };
    let Some(items) = arr.as_array() else {
        return SlotProbe::NoRoute;
    };
    if items.is_empty() {
        return SlotProbe::NoRoute;
    }
    let n_slots = items.len();
    // Prefer the explicit field when a build DOES expose it (cheap, no write);
    // otherwise fall back to the authoritative save-action probe.
    let field_says = items
        .iter()
        .any(|s| !s["slot_save_path"].as_str().unwrap_or("").trim().is_empty());
    let has_save_path = if field_says {
        true
    } else {
        probe_slot_save_action(client, &root).await.unwrap_or(false)
    };
    SlotProbe::Ready(n_slots, has_save_path)
}

/// Convenience wrapper used by the non-blocking paths: `Some((n_slots, save))`
/// when `/slots` answers with slots, else None.
pub async fn probe_slot_support_opt(
    client: &reqwest::Client,
    base_url: &str,
) -> Option<(usize, bool)> {
    match probe_slot_support(client, base_url).await {
        SlotProbe::Ready(n, s) => Some((n, s)),
        _ => None,
    }
}

/// Authoritative slot-save capability probe: POST a restore of a deliberately
/// nonexistent filename to slot 0 and inspect the HTTP status. This writes NO
/// file (unlike a save probe, which would litter the slot-cache dir with a
/// throwaway .bin on every status poll). Returns `Some(true)` when the action
/// is supported (any non-501 response — a supported server answers 400
/// "invalid slot save file" for the missing file), `Some(false)` on the
/// documented 501 "not supported" error, and `None` when the server is
/// unreachable so the caller can degrade silently.
async fn probe_slot_save_action(client: &reqwest::Client, root: &str) -> Option<bool> {
    let url = format!("{root}/slots/0?action=restore");
    let resp = client
        .post(&url)
        .timeout(Duration::from_secs(5))
        .json(&json!({"filename": "__agy_capprobe_missing.bin"}))
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    // Unsupported when:
    // - 501: documented "server does not support slots action" (no --slot-save-path);
    // - 404/405: the POST /slots/{id} route does not exist at all (e.g. a test
    //   mock that only implements GET /slots, or an older server without the
    //   slot-action surface) — waiting/retrying will not change this.
    // Any other status (400 invalid-file for the probe name, or 200) means the
    // action exists => slot saving is supported.
    Some(status != 501 && status != 404 && status != 405)
}

/// Find the slot that actually holds warmed KV state. llama-server assigns a
/// request to the slot with the best prefix match / free capacity — with `-np`
/// greater than 1 that is NOT necessarily slot 0 (verified empirically against
/// build b13368, where a warm-up completion landed on slot 1 while slot 0
/// stayed empty). Saving the wrong slot writes an empty KV file (zero tokens
/// saved) that restores to nothing. So after warming, query `/slots` and pick
/// the slot with the most `n_prompt_tokens`; fall back to slot 0 when the
/// field is absent (single-slot or older builds) so behavior is unchanged.
async fn find_warmed_slot(client: &reqwest::Client, root: &str) -> u32 {
    let Ok(resp) = client.get(format!("{root}/slots")).timeout(Duration::from_secs(3)).send().await else {
        return 0;
    };
    let Ok(arr) = resp.json::<Value>().await else {
        return 0;
    };
    let Some(items) = arr.as_array() else {
        return 0;
    };
    let mut best: Option<(u32, u64)> = None;
    for item in items.iter() {
        let Some(id) = item["id"].as_u64() else { continue };
        let n = item["n_prompt_tokens"].as_u64().unwrap_or(0);
        if n == 0 {
            continue;
        }
        if best.map(|(_, bn)| n > bn).unwrap_or(true) {
            best = Some((id as u32, n));
        }
    }
    best.map(|(id, _)| id).unwrap_or(0)
}

fn root_url(base_url: &str) -> String {
    let t = base_url.trim().trim_end_matches('/');
    t.strip_suffix("/v1").unwrap_or(t).to_string()
}

/// POST /slots/{id}?action=<save|restore|erase> with the documented body.
pub async fn slot_action(
    client: &reqwest::Client,
    base_url: &str,
    slot_id: u32,
    action: &str,
    filename: &str,
) -> Option<Value> {
    let root = root_url(base_url);
    if root.is_empty() {
        return None;
    }
    let url = format!("{root}/slots/{slot_id}?action={action}");
    let mut req = client.post(&url).timeout(Duration::from_secs(60));
    if !filename.is_empty() {
        req = req.json(&json!({"filename": filename}));
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

/// The static, conversation-independent prefix of the system prompt: the
/// identity line. Deliberately excludes per-conversation content (resume
/// note, reflection notes, mandatory-notes block, workspace) so the baked
/// prefix stays valid for every conversation of this deployment; the first
/// real turn prefix-matches against it and only evaluates the tail.
pub fn static_system_prefix() -> String {
    "You are Antigravity, an autonomous coding and operations agent.".to_string()
}

/// SHA-256 (hex) of the static prefix the golden slot must be baked from.
/// Recomputed on every turn start; a mismatch against the stored hash means
/// the on-disk golden file is stale (persona changed, first run, …). The win
/// static prefix is currently a constant, so `db` is unused today — the
/// parameter is kept so the signature mirrors agy-local-web (where the prefix
/// includes the default persona) and stays port-compatible.
pub fn golden_prefix_hash(_db: &Database) -> String {
    let mut h = Sha256::new();
    h.update(static_system_prefix().as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn stored_golden_hash(db: &Database) -> String {
    db.get_setting(SETTING_KEY_GOLDEN_HASH)
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// True when the golden slot file is missing or was baked from a different
/// static prefix (persona edit / toggle flip / first run). The blocking
/// startup path re-bakes in this case; the non-blocking path defers to the
/// normal first-prefill.
pub fn golden_stale(db: &Database, cfg: &AppConfig) -> bool {
    let path = slot_cache_dir(cfg).join(GOLDEN_SLOT_FILENAME);
    if !path.is_file() {
        return true;
    }
    stored_golden_hash(db) != golden_prefix_hash(db)
}

/// Blocking-golden setting (default ON): the UI blocks chat submission until
/// the golden slot is baked/restored, showing a progress bar. Mirrors
/// agy-local-web `llama_golden_blocking`; on win the toggle lives in
/// config.json's `engine.golden_blocking` (mirrored to the db setting key for
/// the status endpoint).
pub fn golden_blocking_enabled(db: &Database) -> bool {
    db.get_setting(SETTING_KEY_BLOCKING)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Engine-config view of the blocking toggle (config.json `engine.golden_blocking`).
pub fn golden_blocking_enabled_ec(ec: &EngineConfig) -> bool {
    ec.golden_blocking
}

/// Tier 1 (bake): warm slot 0 with the static system prefix via one minimal
/// completion (max_tokens=1, cache_prompt=true), then persist the slot KV to
/// `<slot-cache-dir>/agy_golden_system.bin`. Idempotent; safe to re-run.
pub async fn bake_golden_slot(
    db: &Database,
    client: &reqwest::Client,
    cfg: &AppConfig,
) -> Value {
    if !slot_caching_enabled(&cfg.engine) || !golden_enabled(&cfg.engine) {
        return json!({"ok": false, "skipped": true});
    }
    let dir = slot_cache_dir(cfg);
    if std::fs::create_dir_all(&dir).is_err() {
        return json!({"ok": false, "error": "slot cache dir unavailable"});
    }
    let base = cfg.llama_base_url();
    let Some((_, has_save_path)) = probe_slot_support_opt(client, &base).await else {
        return json!({"ok": false, "skipped": true, "reason": "server /slots endpoint unavailable"});
    };
    if !has_save_path {
        return json!({
            "ok": false,
            "skipped": true,
            "reason": "llama-server was not started with --slot-save-path; golden prefill unavailable"
        });
    }
    let prefix = static_system_prefix();
    let model = if cfg.engine.model_path.trim().is_empty() {
        "auto".to_string()
    } else {
        crate::engine::clean_model_display_name(&cfg.engine.model_path)
    };
    let body = json!({
        "model": model,
        "messages": [{"role": "system", "content": prefix}],
        "max_tokens": 1,
        "cache_prompt": true,
        "stream": false,
    });
    let warmed = tokio::time::timeout(
        Duration::from_secs(300),
        client
            .post(format!("{}/chat/completions", base.trim_end_matches('/')))
            .json(&body)
            .send(),
    )
    .await;
    let Ok(Ok(resp)) = warmed else {
        return json!({"ok": false, "error": "warm prefill request failed or timed out"});
    };
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        return json!({"ok": false, "error": format!("warm prefill HTTP {code}")});
    }
    // The warm-up completion landed on WHATEVER slot the server assigned (not
    // necessarily slot 0 with -np > 1). Save that slot, not a hardcoded 0 —
    // saving an empty slot writes a 0-token file that restores to nothing.
    let warm_slot = find_warmed_slot(client, &root_url(&base)).await;
    match slot_action(client, &base, warm_slot, "save", GOLDEN_SLOT_FILENAME).await {
        Some(v) if v["n_saved"].as_u64().unwrap_or(0) > 0 => {
            GOLDEN_READY_THIS_RUN.store(true, Ordering::SeqCst);
            let hash = golden_prefix_hash(db);
            let _ = db.set_setting(
                "llama_golden_last_saved",
                &json!({
                    "filename": GOLDEN_SLOT_FILENAME,
                    "n_saved": v["n_saved"],
                    "hash": hash,
                    "ts": now_secs_f64(),
                }),
            );
            let _ = db.set_setting(SETTING_KEY_GOLDEN_HASH, &json!(hash));
            tracing::info!(
                n_saved = v["n_saved"].as_u64().unwrap_or(0),
                "golden system-prompt slot baked to disk"
            );
            json!({"ok": true, "n_saved": v["n_saved"], "filename": GOLDEN_SLOT_FILENAME, "hash": hash})
        }
        _ => json!({"ok": false, "error": "slot save rejected by server"}),
    }
}

/// Turn-start hook (Tier 1): make sure the golden static prefix is warm in
/// slot 0 — restore the baked file after a restart, or bake it on the very
/// first run. Best-effort and non-blocking; any failure degrades silently to
/// the normal first-prefill path.
pub async fn ensure_golden_prefill(
    db: &Database,
    client: &reqwest::Client,
    cfg: &AppConfig,
) {
    if golden_ready_this_run() {
        return;
    }
    if GOLDEN_RESTORE_BUSY
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let result = ensure_golden_prefill_inner(db, client, cfg).await;
    GOLDEN_RESTORE_BUSY.store(false, Ordering::SeqCst);
    match result {
        Some(v) => tracing::info!(
            n_restored = v["n_restored"].as_u64().unwrap_or(0),
            "golden system-prompt slot ready (instant startup prefill)"
        ),
        None => tracing::debug!("golden prefill skipped or unavailable"),
    }
}

async fn ensure_golden_prefill_inner(
    db: &Database,
    client: &reqwest::Client,
    cfg: &AppConfig,
) -> Option<Value> {
    if !slot_caching_enabled(&cfg.engine) || !golden_enabled(&cfg.engine) {
        return None;
    }
    let dir = slot_cache_dir(cfg);
    let base = cfg.llama_base_url();
    let (_, has_save_path) = probe_slot_support_opt(client, &base).await?;
    if !has_save_path {
        return None;
    }
    let golden_path = dir.join(GOLDEN_SLOT_FILENAME);
    if !golden_path.is_file() || golden_stale(db, cfg) {
        // First run (or the static prefix changed): bake it now.
        let baked = bake_golden_slot(db, client, cfg).await;
        return if baked["ok"].as_bool().unwrap_or(false) {
            Some(baked)
        } else {
            None
        };
    }
    // File exists and is fresh: restore into slot 0 so this boot's first
    // request hits a warm KV prefix instead of re-prefilling the static prompt.
    let restored = slot_action(client, &base, 0, "restore", GOLDEN_SLOT_FILENAME).await?;
    let n = restored["n_restored"].as_u64().unwrap_or(0);
    if n > 0 {
        GOLDEN_READY_THIS_RUN.store(true, Ordering::SeqCst);
        note_healthy_server(&dir);
    }
    (n > 0).then_some(restored)
}

/// How long the blocking path waits for the engine's slot endpoint to come
/// online before giving up (the UI keeps the chat unlocked after this so the
/// user is never hard-wedged by a dead engine).
const BLOCKING_HEALTH_WAIT_SECS: u64 = 90;

/// Blocking golden-prefill gate: run the full bake/restore cycle with live
/// progress reporting so the UI can hold chat submission until the golden slot
/// is warm. Called from the turn-start path when `llama_golden_blocking` is ON
/// and the golden slot is not ready this run. Mirrors agy-local-web.
///
/// Returns the bake/restore result. Never panics and always terminates:
/// - engine unreachable within [`BLOCKING_HEALTH_WAIT_SECS`] → phase=failed
///   (chat stays usable; the normal first-prefill path takes over);
/// - feature/toggle OFF → immediate idle no-op;
/// - success → phase=idle + hash persisted (next turn skips everything).
pub async fn ensure_golden_prefill_blocking(
    db: &Database,
    client: &reqwest::Client,
    cfg: &AppConfig,
) -> Value {
    if golden_ready_this_run() {
        return json!({"ok": true, "skipped": true, "reason": "already warm this run"});
    }
    if !slot_caching_enabled(&cfg.engine) || !golden_enabled(&cfg.engine) {
        return json!({"ok": true, "skipped": true, "reason": "golden prefill disabled"});
    }
    let base = cfg.llama_base_url();
    let root = root_url(&base);
    if root.is_empty() {
        return json!({"ok": true, "skipped": true, "reason": "no engine endpoint"});
    }
    if GOLDEN_RESTORE_BUSY
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        // Another bake/restore is already running (startup task or parallel
        // turn): report its in-flight state instead of starting a second one.
        return json!({
            "ok": true,
            "in_flight": true,
            "phase": golden_phase().as_str(),
            "progress": golden_progress(db),
        });
    }
    let result = run_blocking_golden(db, client, cfg, &root).await;
    GOLDEN_RESTORE_BUSY.store(false, Ordering::SeqCst);
    result
}

async fn run_blocking_golden(
    db: &Database,
    client: &reqwest::Client,
    cfg: &AppConfig,
    root: &str,
) -> Value {
    // Phase 1: wait for the engine to answer /slots (it may still be loading
    // the model when the app boots). Polling /slots directly is the readiness
    // signal this whole feature depends on.
    set_phase(GoldenPhase::WaitingEngine);
    write_progress(
        db,
        GoldenPhase::WaitingEngine,
        5,
        "Waiting for llama-server to come online…",
        "",
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(BLOCKING_HEALTH_WAIT_SECS);
    let mut slots: Option<(usize, bool)> = None;
    let mut waited_ms = 0u64;
    while tokio::time::Instant::now() < deadline {
        match probe_slot_support(client, root).await {
            SlotProbe::Ready(n, save) => {
                slots = Some((n, save));
                break;
            }
            SlotProbe::NoRoute => {
                // The server answered /slots but the route is missing/empty —
                // it will never appear (mock endpoint, slot-less llama build).
                // Fail fast instead of polling for the full health-wait window;
                // the turn proceeds with a normal prefill.
                let err = "llama-server has no /slots endpoint; golden prefill unavailable";
                set_phase(GoldenPhase::Failed);
                write_progress(db, GoldenPhase::Failed, 0, "", err);
                return json!({"ok": false, "error": err});
            }
            SlotProbe::Unreachable => {
                // Server not up yet (still loading) — keep polling.
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        waited_ms += 500;
        let pct = (5 + waited_ms / (BLOCKING_HEALTH_WAIT_SECS * 4)).min(25);
        write_progress(
            db,
            GoldenPhase::WaitingEngine,
            pct as u8,
            "Waiting for llama-server to come online…",
            "",
        );
    }
    let Some((_, has_save_path)) = slots else {
        let err = format!(
            "llama-server did not come online within {}s",
            BLOCKING_HEALTH_WAIT_SECS
        );
        set_phase(GoldenPhase::Failed);
        write_progress(db, GoldenPhase::Failed, 0, "", &err);
        return json!({"ok": false, "error": err});
    };
    if !has_save_path {
        // Server runs without --slot-save-path: the feature cannot work at
        // all. Do NOT wedge the UI — fail soft with a clear reason.
        let err =
            "llama-server was not started with --slot-save-path; golden prefill unavailable";
        set_phase(GoldenPhase::Failed);
        write_progress(db, GoldenPhase::Failed, 0, "", err);
        return json!({"ok": false, "error": err});
    }

    // Phase 2: restore (fast path) or bake (first run / stale hash).
    let dir = slot_cache_dir(cfg);
    let golden_path = dir.join(GOLDEN_SLOT_FILENAME);
    let stale = golden_stale(db, cfg);
    if golden_path.is_file() && !stale {
        set_phase(GoldenPhase::Restoring);
        write_progress(
            db,
            GoldenPhase::Restoring,
            45,
            "Restoring golden system-prompt slot…",
            "",
        );
        match slot_action(client, root, 0, "restore", GOLDEN_SLOT_FILENAME).await {
            Some(v) if v["n_restored"].as_u64().unwrap_or(0) > 0 => {
                GOLDEN_READY_THIS_RUN.store(true, Ordering::SeqCst);
                note_healthy_server(&dir);
                set_phase(GoldenPhase::Idle);
                clear_progress(db);
                let n = v["n_restored"].as_u64().unwrap_or(0);
                tracing::info!(n_restored = n, "golden slot restored (blocking path)");
                return json!({"ok": true, "n_restored": n, "restored": true});
            }
            Some(v) => {
                // Restore rejected (e.g. file/model mismatch): fall through to
                // a full re-bake rather than failing the whole gate.
                tracing::warn!("golden restore rejected; re-baking: {v}");
            }
            None => {
                tracing::warn!("golden restore request failed; re-baking");
            }
        }
    }

    set_phase(GoldenPhase::Baking);
    write_progress(
        db,
        GoldenPhase::Baking,
        55,
        if stale && golden_path.is_file() {
            "System prompt changed — re-baking golden slot…"
        } else {
            "Baking golden system-prompt slot (first run)…"
        },
        "",
    );
    let baked = bake_golden_slot(db, client, cfg).await;
    if baked["ok"].as_bool().unwrap_or(false) {
        set_phase(GoldenPhase::Idle);
        clear_progress(db);
        tracing::info!("golden slot baked (blocking path)");
        return baked;
    }
    let err = baked["error"]
        .as_str()
        .unwrap_or("golden bake failed")
        .to_string();
    set_phase(GoldenPhase::Failed);
    write_progress(db, GoldenPhase::Failed, 0, "", &err);
    json!({"ok": false, "error": err})
}

/// Save a conversation's hot KV state into its own slot file (Tier 2).
pub async fn save_conversation_slot(
    db: &Database,
    client: &reqwest::Client,
    cfg: &AppConfig,
    cid: &str,
    slot_id: u32,
) -> Value {
    if !slot_caching_enabled(&cfg.engine) || cid.is_empty() {
        return json!({"ok": false, "skipped": true});
    }
    let dir = slot_cache_dir(cfg);
    if std::fs::create_dir_all(&dir).is_err() {
        return json!({"ok": false, "error": "slot cache dir unavailable"});
    }
    let base = cfg.llama_base_url();
    let Some((n_slots, has_save_path)) = probe_slot_support_opt(client, &base).await else {
        return json!({"ok": false, "skipped": true});
    };
    if !has_save_path {
        return json!({"ok": false, "skipped": true, "reason": "no --slot-save-path"});
    }
    let slot_id = slot_id.min(n_slots.saturating_sub(1) as u32);
    let filename = conv_slot_filename(cid);
    match slot_action(client, &base, slot_id, "save", &filename).await {
        Some(v) if v["n_saved"].as_u64().unwrap_or(0) > 0 => {
            let _ = db.set_setting(
                &format!("llama_conv_slot:{cid}"),
                &json!({
                    "filename": filename,
                    "slot": slot_id,
                    "n_saved": v["n_saved"],
                    "ts": now_secs_f64(),
                }),
            );
            json!({"ok": true, "n_saved": v["n_saved"], "filename": filename})
        }
        _ => json!({"ok": false, "error": "slot save rejected"}),
    }
}

/// Delete a conversation's saved slot file + bookkeeping (conversation
/// delete path) and sweep old snapshots past the retention cap.
pub async fn clear_conversation_slots(db: &Database, cfg: &AppConfig, cid: &str) {
    let dir = slot_cache_dir(cfg);
    let _ = std::fs::remove_file(dir.join(conv_slot_filename(cid)));
    let _ = db.delete_setting(&format!("llama_conv_slot:{cid}"));
    sweep_old_conv_files(&dir, cid);
}

fn sweep_old_conv_files(dir: &Path, keep_cid: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(CONV_SLOT_PREFIX))
                .unwrap_or(false)
        })
        .collect();
    if files.len() <= CONV_SLOT_MAX_FILES {
        return;
    }
    files.sort();
    let keep_name = conv_slot_filename(keep_cid);
    let mut removed = 0usize;
    let cap = CONV_SLOT_MAX_FILES.saturating_sub(1);
    files.retain(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == keep_name || removed < cap {
            true
        } else {
            removed += 1;
            false
        }
    });
    for old in files.into_iter().skip(cap.max(1)) {
        let _ = std::fs::remove_file(old);
    }
}

/// Idle sweep (background tick, Tier 2): snapshot conversations touched
/// recently but NOT currently resident in the server's slots, so their KV
/// state survives eviction and can be restored after a restart. Bounded
/// batch per tick; all probes best-effort.
pub async fn sweep_idle_conversation_slots(
    db: &Database,
    client: &reqwest::Client,
    cfg: &AppConfig,
) -> usize {
    if IDLE_SWEEP_BUSY
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return 0;
    }
    let saved = sweep_idle_conversation_slots_inner(db, client, cfg).await;
    IDLE_SWEEP_BUSY.store(false, Ordering::SeqCst);
    if saved > 0 {
        tracing::info!(saved, "idle-swept conversation slot snapshots");
    }
    saved
}

async fn sweep_idle_conversation_slots_inner(
    db: &Database,
    client: &reqwest::Client,
    cfg: &AppConfig,
) -> usize {
    if !slot_caching_enabled(&cfg.engine) {
        return 0;
    }
    let base = cfg.llama_base_url();
    let Ok(resp) = client
        .get(format!("{}/slots", root_url(&base)))
        .timeout(Duration::from_secs(2))
        .send()
        .await
    else {
        return 0;
    };
    if !resp.status().is_success() {
        return 0;
    }
    let Ok(arr) = resp.json::<Value>().await else {
        return 0;
    };
    let Some(items) = arr.as_array() else {
        return 0;
    };
    let has_save_path = items
        .iter()
        .any(|s| !s["slot_save_path"].as_str().unwrap_or("").trim().is_empty());
    if !has_save_path {
        return 0;
    }
    let n_slots = items.len();
    // Conversations currently resident in a slot: skip them (KV is hot).
    let mut resident: Vec<String> = Vec::new();
    for item in items.iter() {
        if let Some(cid) = item
            .get("chat_history")
            .and_then(|h| h.get("chat_id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            resident.push(cid.to_string());
        }
    }
    let cutoff = now_secs_f64() - SNAPSHOT_COOLDOWN_SECS;
    let mut saved = 0usize;
    let mut considered = 0usize;
    // Prefer an idle slot (last one) for snapshots; slot 0 stays golden.
    let snap_slot = 1u32.min(n_slots.saturating_sub(1) as u32);
    for conv in db.list_conversations(None) {
        if saved >= IDLE_SWEEP_BATCH {
            break;
        }
        if resident.contains(&conv.id) {
            continue;
        }
        if conv.updated_at < cutoff {
            continue; // untouched for >cooldown — nothing new to snapshot
        }
        let meta = db
            .get_setting(&format!("llama_conv_slot:{}", conv.id))
            .unwrap_or(json!({}));
        if meta["ts"].as_f64().unwrap_or(0.0) > cutoff {
            continue; // already snapshotted recently
        }
        considered += 1;
        if considered > IDLE_SWEEP_BATCH * 3 {
            break;
        }
        let Some(transcript) = db
            .get_setting(&format!("live_transcript:{}", conv.id))
            .and_then(|v| v.as_array().cloned())
            .filter(|a| !a.is_empty())
        else {
            continue;
        };
        let bytes = serde_json::to_string(&transcript).map(|s| s.len()).unwrap_or(0);
        if bytes < MIN_SNAPSHOT_BYTES {
            continue;
        }
        let filename = conv_slot_filename(&conv.id);
        if let Some(v) = slot_action(client, &base, snap_slot, "save", &filename).await {
            if v["n_saved"].as_u64().unwrap_or(0) > 0 {
                let _ = db.set_setting(
                    &format!("llama_conv_slot:{}", conv.id),
                    &json!({
                        "filename": filename,
                        "slot": snap_slot,
                        "n_saved": v["n_saved"],
                        "ts": now_secs_f64(),
                    }),
                );
                saved += 1;
            }
        }
    }
    saved
}

/// Status payload fragment for the UI: settings, slot-cache dir state, and
/// server capability probe results.
pub async fn slot_cache_status(db: &Database, client: &reqwest::Client, cfg: &AppConfig) -> Value {
    let dir = slot_cache_dir(cfg);
    let enabled = slot_caching_enabled(&cfg.engine);
    let base = cfg.llama_base_url();
    let mut server_slots: Option<usize> = None;
    let mut server_save_path = false;
    let mut probe_error: Option<String> = None;
    if enabled {
        match probe_slot_support_opt(client, &base).await {
            Some((n, sp)) => {
                server_slots = Some(n);
                server_save_path = sp;
            }
            None => probe_error = Some("unreachable or /slots unavailable".to_string()),
        }
    }
    let golden_file = dir.join(GOLDEN_SLOT_FILENAME);
    let conv_files = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(CONV_SLOT_PREFIX))
                .count()
        })
        .unwrap_or(0);
    let last_saved = db.get_setting("llama_golden_last_saved").unwrap_or(json!({}));
    json!({
        "enabled": enabled,
        "golden_enabled": golden_enabled(&cfg.engine),
        "golden_blocking": golden_blocking_enabled(db),
        "cram_mib": cram_mib(&cfg.engine),
        "slot_cache_dir": dir.to_string_lossy(),
        "golden_file_present": golden_file.is_file(),
        "golden_ready_this_run": golden_ready_this_run(),
        "golden_stale": golden_stale(db, cfg),
        "golden_prefix_hash": golden_prefix_hash(db),
        "golden_baked_hash": last_saved["hash"].as_str().unwrap_or(""),
        "golden_last_saved": last_saved,
        "golden_phase": golden_phase().as_str(),
        "golden_progress": golden_progress(db),
        "conv_snapshots": conv_files,
        "server_slots": server_slots,
        "server_slot_save_path": server_save_path,
        "probe_error": probe_error,
    })
}

/// Record the slot-cache dir of the last healthy server (restart detection).
pub fn note_healthy_server(dir: &Path) {
    if let Ok(mut g) = LAST_HEALTHY_DIR.lock() {
        *g = Some(dir.to_path_buf());
    }
}