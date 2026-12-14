//! Shared server types, auth session extractor, SSE helpers, and response utilities.

use std::convert::Infallible;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::auth;

use super::AppState;

pub(super) type ApiErr = (StatusCode, Json<Value>);

pub(super) fn api_err(status: StatusCode, detail: impl Into<String>) -> ApiErr {
    (status, Json(json!({ "detail": detail.into() })))
}

pub(super) fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(super) fn session_hash_from_headers(headers: &HeaderMap) -> Option<String> {
    auth::extract_session_token(headers).map(|tok| auth::hash_token(&tok))
}

pub(super) fn require_user(st: &AppState, headers: &HeaderMap) -> Result<(String, String), ApiErr> {
    let Some(token_hash) = session_hash_from_headers(headers) else {
        return Err(api_err(StatusCode::UNAUTHORIZED, "Authentication required"));
    };
    let Some(user) = st.db.verify_session(&token_hash) else {
        return Err(api_err(StatusCode::UNAUTHORIZED, "Session expired"));
    };
    Ok((user, token_hash))
}

#[derive(Clone, Debug)]
pub(super) struct AuthSession {
    pub(super) user: String,
    pub(super) token_hash: String,
}

#[axum::async_trait]
impl FromRequestParts<AppState> for AuthSession {
    type Rejection = ApiErr;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let (user, token_hash) = require_user(state, &parts.headers)?;
        Ok(Self { user, token_hash })
    }
}

pub(super) fn sse_response<S>(stream: S) -> Response
where
    S: futures_util::Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    let mut resp = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("ping"),
        )
        .into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache, no-transform"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        header::HeaderValue::from_static("no"),
    );
    resp
}

pub(super) async fn api_ok_true(_auth: AuthSession) -> Json<Value> {
    Json(json!({ "ok": true }))
}
