//! Security response headers and CSRF origin / Sec-Fetch-Site protection middleware.

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::auth;

fn is_mutating_method(m: &Method) -> bool {
    matches!(m, &Method::POST | &Method::PUT | &Method::PATCH | &Method::DELETE)
}

fn origin_matches_host(headers: &HeaderMap, origin_raw: &str) -> bool {
    let norm = origin_raw.trim().trim_end_matches('/').to_ascii_lowercase();
    if norm.is_empty() {
        return true;
    }
    if let Ok(pinned) = std::env::var("AGY_WEB_ORIGIN") {
        let p = pinned.trim().trim_end_matches('/').to_ascii_lowercase();
        if !p.is_empty() && norm == p {
            return true;
        }
    }
    let Some(host_hdr) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let expected_http = format!("http://{host_hdr}");
    let expected_https = format!("https://{host_hdr}");
    norm == expected_http || norm == expected_https
}

pub(super) async fn security_headers_mw(req: Request<Body>, next: Next) -> Response {
    if is_mutating_method(req.method()) {
        let headers = req.headers();
        if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            let sfs_low = sfs.trim().to_ascii_lowercase();
            if sfs_low == "cross-site" {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "detail": "Cross-site state-changing request rejected" })),
                )
                    .into_response();
            }
            let has_cookie_auth = headers
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .and_then(|c| auth::extract_cookie(Some(c), auth::SESSION_COOKIE_NAME))
                .is_some();
            if sfs_low == "same-site"
                && has_cookie_auth
                && headers.get(header::ORIGIN).is_none()
            {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "detail": "Cross-subdomain cookie request missing Origin" })),
                )
                    .into_response();
            }
        }

        if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            if !origin_matches_host(headers, origin) {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "detail": "Origin mismatch on state-changing request" })),
                )
                    .into_response();
            }
        }
    }

    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    h.entry(header::X_FRAME_OPTIONS)
        .or_insert(HeaderValue::from_static("SAMEORIGIN"));
    h.entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("strict-origin-when-cross-origin"));
    h.entry(header::HeaderName::from_static("permissions-policy")).or_insert(
        HeaderValue::from_static("camera=(), microphone=(self), geolocation=()"),
    );
    h.entry(header::CONTENT_SECURITY_POLICY).or_insert(
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data: blob:; media-src 'self' blob:; frame-src 'self' blob:; \
             connect-src 'self' ws: wss:; worker-src 'self'; base-uri 'self'; \
             form-action 'self'; object-src 'none'",
        ),
    );
    resp
}
