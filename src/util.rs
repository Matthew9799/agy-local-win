//! Shared pure utility helpers across backend modules (time, base64, slugs, env, mutexes, JSON maps).

use std::collections::BTreeMap;
use std::fs::Metadata;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::Value;

/// Current UNIX timestamp in fractional seconds.
pub fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Extract file modification time as fractional UNIX epoch seconds.
pub fn mtime_secs(md: &Metadata) -> f64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Decode base64/base64url strings flexibly across padded and unpadded variants.
pub fn decode_b64u_flex(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let t = s.trim();
    URL_SAFE_NO_PAD
        .decode(t)
        .or_else(|_| URL_SAFE.decode(t))
        .or_else(|_| STANDARD_NO_PAD.decode(t))
        .or_else(|_| STANDARD.decode(t))
}

/// Zero-regex lowercase ASCII slugifier, collapsing non-allowed runs to `-`.
pub fn slugify_chars(raw: &str, allow_dot: bool, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    let mut prev_dash = true; // suppresses leading '-'
    for ch in raw.trim().chars() {
        let low = ch.to_ascii_lowercase();
        let allowed =
            low.is_ascii_alphanumeric() || low == '_' || low == '-' || (allow_dot && low == '.');
        if allowed {
            if low == '-' {
                if !prev_dash && !out.is_empty() {
                    out.push('-');
                    prev_dash = true;
                }
            } else {
                out.push(low);
                prev_dash = false;
            }
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let capped: String = out.chars().take(max_len).collect();
    capped
        .trim_matches(|c| c == '-' || c == '_' || (allow_dot && c == '.'))
        .to_string()
}

/// Lowercase ASCII slugifier allowing `[a-z0-9_-]`.
pub fn slugify(raw: &str, max_len: usize) -> String {
    slugify_chars(raw, false, max_len)
}

/// Parse a comma-separated environment variable into trimmed non-empty strings.
pub fn env_csv(var: &str) -> Vec<String> {
    let Ok(raw) = std::env::var(var) else {
        return Vec::new();
    };
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Return true if an environment variable holds a common truthy literal.
pub fn env_truthy(var: &str) -> bool {
    matches!(
        std::env::var(var)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Lock a `Mutex`, recovering gracefully if a prior thread panicked (`panic = "unwind"`).
pub fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Coerce a JSON object's entries into a sorted `BTreeMap<String, String>`.
pub fn json_string_map(v: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            let clean_k = k.trim();
            if !clean_k.is_empty() {
                let s = val
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| val.to_string());
                out.insert(clean_k.to_string(), s);
            }
        }
    }
    out
}
