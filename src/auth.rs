use crate::db::Database;
use anyhow::Result;
use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use rand_core::OsRng;
use sha2::{Digest, Sha256};

pub const SESSION_COOKIE_NAME: &str = "agy_win_session";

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

pub fn generate_session_token() -> (String, String) {
    let raw = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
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
    let uname = if username.trim().is_empty() { "admin" } else { username.trim() };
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
