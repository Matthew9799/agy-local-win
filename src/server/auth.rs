//! Authentication, session cookie lifecycle, password management, and stub passkey/TOTP/push routes.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Extension, Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::auth::{
    check_login_rate_limit, clear_login_failures, dummy_verify_password, generate_session_token,
    get_client_ip, hash_password, is_setup_complete, record_login_failure, setup_initial_user,
    verify_password, SESSION_COOKIE_NAME, SESSION_TTL_SECONDS,
};

use super::common::{
    api_err, api_ok_true, require_user, session_hash_from_headers, ApiErr, AuthSession,
};
use super::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/auth/me", get(api_auth_me))
        .route("/api/auth/login", post(api_auth_login))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/auth/passkey/login/options", post(api_not_configured))
        .route("/api/auth/passkey/login/verify", post(api_not_configured))
        .route("/api/auth/passkey/register/options", post(api_not_configured))
        .route("/api/auth/passkey/register/verify", post(api_not_configured))
        .route("/api/security/passkeys", get(api_list_passkeys))
        .route("/api/security/passkeys/{id}", delete(api_ok_true))
        .route("/api/security/sessions", get(api_security_sessions))
        .route("/api/security/sessions/{id}", delete(api_security_revoke_session))
        .route("/api/security/sessions/revoke-others", post(api_security_revoke_others))
        .route("/api/security/password", post(api_security_change_password))
        .route("/api/security/totp/setup", post(api_not_configured))
        .route("/api/security/totp/enable", post(api_not_configured))
        .route("/api/security/totp/disable", post(api_ok_true))
        .route("/api/push/vapid-public-key", get(api_push_key))
        .route("/api/push/subscribe", post(api_ok_true))
        .route("/api/push/unsubscribe", post(api_ok_true))
        .route("/api/push/test", post(api_ok_true))
}

fn force_secure_cookies() -> bool {
    matches!(
        std::env::var("AGY_FORCE_SECURE_COOKIE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn peer_ip_str(connect_info: Option<ConnectInfo<SocketAddr>>, headers: &HeaderMap) -> String {
    let raw_peer = connect_info
        .map(|ci| ci.0.ip().to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    get_client_ip(headers, &raw_peer)
}

async fn api_auth_me(State(st): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    if !is_setup_complete(&st.db) {
        return Json(json!({
            "authenticated": false,
            "needs_setup": true,
            "user": null,
        }));
    }
    match require_user(&st, &headers) {
        Ok((user, _)) => Json(json!({
            "authenticated": true,
            "needs_setup": false,
            "user": { "username": user },
            "username": user,
        })),
        Err(_) => Json(json!({
            "authenticated": false,
            "needs_setup": false,
            "user": null,
        })),
    }
}

#[derive(Deserialize)]
struct LoginReq {
    username: Option<String>,
    password: String,
}

async fn api_auth_login(
    State(st): State<AppState>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(req): Json<LoginReq>,
) -> Result<Response, ApiErr> {
    let ip = peer_ip_str(connect_info.map(|ext| ext.0), &headers);
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed login attempts. Try again in {wait}s."),
        ));
    }

    let uname = req.username.as_deref().unwrap_or("admin").trim().to_string();
    let uname_eff = if uname.is_empty() {
        "admin".to_string()
    } else {
        uname
    };

    if !is_setup_complete(&st.db) {
        let db = st.db.clone();
        let u = uname_eff.clone();
        let p = req.password.clone();
        tokio::task::spawn_blocking(move || setup_initial_user(&db, &u, &p))
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    } else {
        let saved_user = st
            .db
            .get_setting("auth_username")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        let saved_hash = st
            .db
            .get_setting("auth_password_hash")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        let pw = req.password.clone();
        let uname_mismatch = !saved_user.is_empty()
            && !uname_eff.eq_ignore_ascii_case(&saved_user)
            && uname_eff != "admin";
        let pw_ok = if uname_mismatch || saved_hash.is_empty() {
            tokio::task::spawn_blocking(move || {
                dummy_verify_password(&pw);
                false
            })
            .await
            .unwrap_or(false)
        } else {
            tokio::task::spawn_blocking(move || verify_password(&pw, &saved_hash))
                .await
                .unwrap_or(false)
        };
        if !pw_ok {
            record_login_failure(&ip);
            return Err(api_err(
                StatusCode::UNAUTHORIZED,
                "Invalid username or password",
            ));
        }
    }

    clear_login_failures(&ip);
    let (raw, thash) = generate_session_token();
    st.db
        .create_session(&thash, &uname_eff)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let cookie_val = format!(
        "{session}={raw}; Path=/; HttpOnly; SameSite=Lax; Max-Age={ttl}{secure}",
        session = SESSION_COOKIE_NAME,
        ttl = SESSION_TTL_SECONDS,
        secure = if force_secure_cookies() { "; Secure" } else { "" }
    );
    let mut resp = Json(json!({ "ok": true, "username": uname_eff })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie_val) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    Ok(resp)
}

async fn api_auth_logout(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(thash) = session_hash_from_headers(&headers) {
        if let Err(e) = st.db.revoke_session(&thash) {
            tracing::warn!("logout: failed to revoke session {thash}: {e}");
        }
        st.db.invalidate_session_cache(Some(&thash));
    }
    let clear = format!(
        "{session}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure}",
        session = SESSION_COOKIE_NAME,
        secure = if force_secure_cookies() { "; Secure" } else { "" }
    );
    let mut resp = Json(json!({ "ok": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

async fn api_not_configured() -> impl IntoResponse {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({ "detail": "Hardware passkeys/TOTP disabled in local desktop mode" })),
    )
}

async fn api_list_passkeys(_auth: AuthSession) -> impl IntoResponse {
    Json(json!({ "passkeys": [] }))
}

async fn api_push_key(_auth: AuthSession) -> impl IntoResponse {
    Json(json!({ "publicKey": "" }))
}

async fn api_security_sessions(
    auth: AuthSession,
    State(st): State<AppState>,
) -> Json<serde_json::Value> {
    Json(json!({ "sessions": st.db.list_sessions(Some(&auth.token_hash)) }))
}

async fn api_security_revoke_session(
    auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let ok = st
        .db
        .revoke_session_for_user(&sid, &auth.user)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !ok {
        return Err(api_err(StatusCode::NOT_FOUND, "Session not found"));
    }
    st.db.invalidate_session_cache(None);
    Ok(Json(json!({ "ok": true })))
}

async fn api_security_revoke_others(
    auth: AuthSession,
    State(st): State<AppState>,
) -> Json<serde_json::Value> {
    if let Err(e) = st.db.revoke_other_sessions(&auth.token_hash) {
        tracing::warn!("revoke-others: failed to revoke sibling sessions: {e}");
    }
    st.db.invalidate_session_cache(None);
    Json(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct ChangePassReq {
    current_password: String,
    new_password: String,
}

async fn api_security_change_password(
    auth: AuthSession,
    State(st): State<AppState>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(req): Json<ChangePassReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let ip = peer_ip_str(connect_info.map(|ext| ext.0), &headers);
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed password attempts. Try again in {wait}s."),
        ));
    }

    let saved_hash = st
        .db
        .get_setting("auth_password_hash")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    let cur_pw = req.current_password.clone();
    let cur_ok = tokio::task::spawn_blocking(move || verify_password(&cur_pw, &saved_hash))
        .await
        .unwrap_or(false);
    if !cur_ok {
        record_login_failure(&ip);
        return Err(api_err(StatusCode::BAD_REQUEST, "Current password incorrect"));
    }
    if req.new_password.len() < 8 {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Password must be at least 8 characters",
        ));
    }
    clear_login_failures(&ip);

    let new_pw = req.new_password.clone();
    let new_phc = tokio::task::spawn_blocking(move || hash_password(&new_pw))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if let Err(e) = st.db.set_setting("auth_password_hash", &json!(new_phc)) {
        tracing::error!("password change: failed to persist new password hash: {e}");
    }
    if let Err(e) = st.db.revoke_other_sessions(&auth.token_hash) {
        tracing::warn!("password change: failed to revoke other sessions: {e}");
    }
    st.db.invalidate_session_cache(None);
    Ok(Json(json!({ "ok": true })))
}
