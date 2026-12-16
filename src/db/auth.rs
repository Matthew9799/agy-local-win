use std::time::Instant;

use anyhow::Result;
use rusqlite::params;

use super::{now_ts, Database};

const SESSION_MAX_IDLE_SECS: f64 = 30.0 * 86400.0;
/// Minimum gap between persisted `last_seen` writes for the same session
/// (port of agy-local-web v5.5.9 SESSION_TOUCH_WRITE_SECS). Keeps an active
/// tab from issuing a SQLite UPDATE per authenticated request.
const SESSION_TOUCH_WRITE_SECS: f64 = 300.0;

impl Database {
    pub fn invalidate_session_cache(&self, token_hash: Option<&str>) {
        let mut cache = self.session_cache();
        match token_hash {
            Some(h) => {
                cache.remove(h);
            }
            None => cache.clear(),
        }
    }

    pub fn create_session(&self, token_hash: &str, username: &str) -> Result<()> {
        let conn = self.conn();
        let ts = now_ts();
        conn.execute(
            "INSERT INTO sessions (token_hash, username, created_at, last_seen, revoked)
             VALUES (?1, ?2, ?3, ?3, 0)",
            params![token_hash, username, ts],
        )?;
        self.invalidate_session_cache(Some(token_hash));
        Ok(())
    }

    pub fn verify_session(&self, token_hash: &str) -> Option<String> {
        let now = now_ts();
        {
            let cache = self.session_cache();
            if let Some((cached_at, user_opt)) = cache.get(token_hash) {
                if cached_at.elapsed().as_secs_f64() < 30.0 {
                    return user_opt.clone();
                }
            }
        }
        let conn = self.conn();
        let row: Option<(String, f64, i64)> = conn
            .query_row(
                "SELECT username, last_seen, revoked FROM sessions WHERE token_hash = ?1",
                params![token_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        let mut cache = self.session_cache();
        if cache.len() >= 2048 && !cache.contains_key(token_hash) {
            cache.retain(|_, (ts, _)| ts.elapsed().as_secs_f64() < 60.0);
        }
        let Some((username, last_seen, revoked)) = row else {
            cache.insert(token_hash.to_string(), (Instant::now(), None));
            return None;
        };
        if revoked != 0 || (now - last_seen) > SESSION_MAX_IDLE_SECS {
            cache.insert(token_hash.to_string(), (Instant::now(), None));
            return None;
        }
        // Review fix (port of agy-local-web v5.5.9 P1-3): throttle persisted
        // last_seen writes so an active tab does not turn every authenticated
        // request into a SQLite UPDATE on the shared connection mutex. The
        // cached row's idle expiry is still authoritative — this only delays
        // the last_seen bump.
        let should_touch = cache
            .get(token_hash)
            .map(|(ts, _)| ts.elapsed().as_secs_f64() >= SESSION_TOUCH_WRITE_SECS)
            .unwrap_or(true);
        if should_touch {
            let _ = conn.execute(
                "UPDATE sessions SET last_seen = ?1 WHERE token_hash = ?2",
                params![now, token_hash],
            );
        }
        cache.insert(token_hash.to_string(), (Instant::now(), Some(username.clone())));
        Some(username)
    }

    pub fn revoke_session(&self, token_hash: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE sessions SET revoked = 1 WHERE token_hash = ?1",
            params![token_hash],
        )?;
        self.invalidate_session_cache(Some(token_hash));
        Ok(())
    }

    pub fn prune_expired_sessions(&self) {
        let conn = self.conn();
        let now = now_ts();
        let _ = conn.execute(
            "DELETE FROM sessions WHERE revoked = 1 OR last_seen < ?1",
            params![now - SESSION_MAX_IDLE_SECS],
        );
        self.invalidate_session_cache(None);
    }

    pub fn prune_session_cache(&self) {
        let mut cache = self.session_cache();
        cache.retain(|_, (ts, _)| ts.elapsed().as_secs_f64() < 60.0);
    }

    #[cfg(test)]
    pub fn backdate_session(&self, token_hash: &str, ts: f64) {
        let conn = self.conn();
        let _ = conn.execute(
            "UPDATE sessions SET last_seen = ?1 WHERE token_hash = ?2",
            params![ts, token_hash],
        );
        self.invalidate_session_cache(Some(token_hash));
    }

    pub fn revoke_session_prefix(&self, prefix_or_hash: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE sessions SET revoked = 1 WHERE token_hash = ?1 OR substr(token_hash, 1, 12) = ?1",
            params![prefix_or_hash],
        )?;
        self.invalidate_session_cache(None);
        Ok(())
    }

    pub fn revoke_session_for_user(&self, prefix_or_hash: &str, username: &str) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET revoked = 1 WHERE username = ?2 AND (token_hash = ?1 OR substr(token_hash, 1, 12) = ?1)",
            params![prefix_or_hash, username],
        )?;
        if changed > 0 {
            self.invalidate_session_cache(None);
        }
        Ok(changed > 0)
    }

    pub fn revoke_other_sessions(&self, keep_hash: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE sessions SET revoked = 1 WHERE token_hash != ?1",
            params![keep_hash],
        )?;
        self.invalidate_session_cache(None);
        Ok(())
    }

    pub fn list_sessions(&self, current_hash: Option<&str>) -> Vec<serde_json::Value> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT token_hash, username, created_at, last_seen FROM sessions WHERE revoked = 0 ORDER BY last_seen DESC LIMIT 50")
            .unwrap();
        stmt.query_map([], |r| {
            let th: String = r.get(0)?;
            let short = th.chars().take(12).collect::<String>();
            Ok(serde_json::json!({
                "id": short,
                "username": r.get::<_, String>(1)?,
                "created_at": r.get::<_, f64>(2)?,
                "last_seen": r.get::<_, f64>(3)?,
                "current": current_hash.map(|c| c == th).unwrap_or(false),
            }))
        })
        .unwrap()
        .flatten()
        .collect()
    }
}
