use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use anyhow::Result;
use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use axum::http::HeaderMap;
use rand_core::OsRng;
use sha2::{Digest, Sha256};

use crate::db::Database;
use crate::util::{env_csv, lock_unpoison};

pub const SESSION_COOKIE_NAME: &str = "agy_win_session";
pub const SESSION_TTL_SECONDS: u64 = 30 * 24 * 3600;
const LOGIN_WINDOW_SECONDS: f64 = 300.0;
const LOGIN_MAX_FAILURES: usize = 5;

static RATE_LIMIT: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> = OnceLock::new();
static DUMMY_HASH: OnceLock<String> = OnceLock::new();

pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("argon2 hash error: {}", e))?
        .to_string();
    Ok(hash)
}

pub fn verify_password(password: &str, phc: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Constant-time verification work when a username lookup fails so callers
/// cannot distinguish bad usernames from bad passwords via response latency.
pub fn dummy_verify_password(password: &str) {
    let dummy = DUMMY_HASH.get_or_init(|| {
        hash_password("agy-dummy-timing-oracle-guard")
            .unwrap_or_else(|_| "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string())
    });
    let _ = verify_password(password, dummy);
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn canonical_ip_str(raw: &str) -> String {
    let t = raw.trim();
    if let Ok(ip) = t.parse::<std::net::IpAddr>() {
        return ip.to_canonical().to_string();
    }
    t.to_string()
}

fn is_trusted_proxy(host: &str) -> bool {
    let norm = canonical_ip_str(host);
    if matches!(norm.as_str(), "127.0.0.1" | "::1" | "localhost") {
        return true;
    }
    env_csv("AGY_TRUSTED_PROXIES")
        .iter()
        .any(|x| canonical_ip_str(x) == norm)
}

pub fn get_client_ip(headers: &HeaderMap, peer_ip: &str) -> String {
    let norm_peer = canonical_ip_str(peer_ip);
    if !norm_peer.is_empty() && is_trusted_proxy(&norm_peer) {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            let hops: Vec<String> = xff
                .split(',')
                .map(canonical_ip_str)
                .filter(|s| !s.is_empty())
                .collect();
            // Walk right-to-left skipping trusted proxy hops so a client-supplied
            // leftmost X-Forwarded-For entry cannot spoof its IP for rate limiting.
            for hop in hops.iter().rev() {
                if !is_trusted_proxy(hop) {
                    return hop.clone();
                }
            }
            if let Some(first) = hops.first() {
                return first.clone();
            }
        }
    }
    if !norm_peer.is_empty() {
        norm_peer
    } else {
        "unknown".to_string()
    }
}

pub fn check_login_rate_limit(ip: &str) -> Result<(), u64> {
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    let now = Instant::now();
    if let Some(q) = map.get_mut(ip) {
        while let Some(&front) = q.front() {
            if now.duration_since(front).as_secs_f64() > LOGIN_WINDOW_SECONDS {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() >= LOGIN_MAX_FAILURES {
            if let Some(&oldest) = q.front() {
                let rem = (LOGIN_WINDOW_SECONDS - now.duration_since(oldest).as_secs_f64())
                    .max(1.0)
                    .ceil() as u64;
                return Err(rem);
            }
        }
        if q.is_empty() {
            map.remove(ip);
        }
    }
    Ok(())
}

pub fn record_login_failure(ip: &str) {
    const MAX_RATE_LIMIT_IPS: usize = 4096;
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    let now = Instant::now();
    if map.len() >= MAX_RATE_LIMIT_IPS && !map.contains_key(ip) {
        // Single O(n) eviction pass (was O(n log n): a min_by_key scan per
        // removed entry). Drop every expired queue first; if still at capacity,
        // evict the globally oldest entries in one more scan.
        map.retain(|_, q| {
            q.back()
                .map(|t| now.duration_since(*t).as_secs_f64() <= LOGIN_WINDOW_SECONDS)
                .unwrap_or(false)
        });
        if map.len() >= MAX_RATE_LIMIT_IPS {
            let mut oldest: Option<(String, Instant)> = None;
            for (k, q) in map.iter() {
                let t = q.back().copied().unwrap_or(now);
                if oldest.as_ref().is_none_or(|(_, ot)| t < *ot) {
                    oldest = Some((k.clone(), t));
                }
            }
            if let Some((k, _)) = oldest {
                map.remove(&k);
            }
        }
    }
    map.entry(ip.to_string()).or_default().push_back(now);
}

pub fn clear_login_failures(ip: &str) {
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    lock_unpoison(lock).remove(ip);
}

pub fn reset_rate_limits() {
    if let Some(m) = RATE_LIMIT.get() {
        lock_unpoison(m).clear();
    }
}

pub fn generate_session_token() -> (String, String) {
    let raw = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let hash = hash_token(&raw);
    (raw, hash)
}

pub fn hash_token(raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn is_setup_complete(db: &Database) -> bool {
    db.get_setting("auth_password_hash")
        .and_then(|v| v.as_str().map(|s| !s.is_empty()))
        .unwrap_or(false)
}

pub fn setup_initial_user(db: &Database, username: &str, password: &str) -> Result<()> {
    if password.len() < 6 {
        anyhow::bail!("Password must be at least 6 characters");
    }
    let uname = if username.trim().is_empty() {
        "admin"
    } else {
        username.trim()
    };
    let phc = hash_password(password)?;
    db.set_setting("auth_username", &serde_json::json!(uname))?;
    db.set_setting("auth_password_hash", &serde_json::json!(phc))?;
    Ok(())
}

pub fn extract_cookie(cookie_header: Option<&str>, name: &str) -> Option<String> {
    let hdr = cookie_header?;
    for part in hdr.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

pub fn extract_session_token(headers: &HeaderMap) -> Option<String> {
    if let Some(cookie) = headers.get("cookie").and_then(|v| v.to_str().ok()) {
        if let Some(tok) = extract_cookie(Some(cookie), SESSION_COOKIE_NAME) {
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        let trimmed = auth.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let t = rest.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}
