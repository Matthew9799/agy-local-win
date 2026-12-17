//! Embedded frontend static asset serving, health/build endpoints, and SPA fallback.

use axum::extract::Path as AxumPath;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde_json::json;

use super::AppState;

#[derive(RustEmbed)]
#[folder = "static/"]
pub(super) struct StaticAssets;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(serve_index))
        .route("/favicon.ico", get(serve_favicon))
        .route("/apple-touch-icon.png", get(serve_apple_icon))
        .route("/apple-touch-icon-precomposed.png", get(serve_apple_icon))
        .route("/sw.js", get(serve_sw))
        .route("/manifest.json", get(serve_manifest))
        .route("/static/{*path}", get(serve_static_asset))
        .route("/models/{*path}", get(serve_model_icon))
        .route("/api/health", get(api_health))
        .route("/api/build", get(api_build))
}

fn validate_static_rel(raw: &str) -> Result<String, StatusCode> {
    let trimmed = raw.trim_start_matches('/');
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('\\')
        || trimmed.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(StatusCode::NOT_FOUND);
    }
    if trimmed == "BUILD_ID" {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(trimmed.to_string())
}

fn embed_file(rel: &str, cache_ctrl: &str) -> Response {
    let Ok(safe_rel) = validate_static_rel(rel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(file) = StaticAssets::get(&safe_rel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = if safe_rel.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if safe_rel.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if safe_rel.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if safe_rel.ends_with(".svg") {
        "image/svg+xml"
    } else if safe_rel.ends_with(".png") {
        "image/png"
    } else if safe_rel.ends_with(".ico") {
        "image/x-icon"
    } else if safe_rel.ends_with(".json") {
        "application/json; charset=utf-8"
    } else {
        "application/octet-stream"
    };
    let mut resp = (StatusCode::OK, file.data.into_owned()).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_str(mime)
            .unwrap_or_else(|_| header::HeaderValue::from_static("application/octet-stream")),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_str(cache_ctrl)
            .unwrap_or_else(|_| header::HeaderValue::from_static("no-cache")),
    );
    resp
}

pub(super) async fn serve_index() -> Response {
    embed_file("index.html", "no-store")
}

async fn serve_favicon() -> Response {
    embed_file("favicon.ico", "public, max-age=86400")
}

async fn serve_apple_icon() -> Response {
    embed_file("apple-touch-icon.png", "public, max-age=86400")
}

async fn serve_sw() -> Response {
    embed_file("sw.js", "no-store")
}

async fn serve_manifest() -> Response {
    embed_file("manifest.json", "no-cache")
}

async fn serve_static_asset(AxumPath(path): AxumPath<String>) -> Response {
    let rel = path.trim_start_matches('/');
    let cache = if rel.ends_with(".png")
        || rel.ends_with(".ico")
        || rel.ends_with(".svg")
        || rel.starts_with("vendor/")
    {
        "public, max-age=86400"
    } else {
        "no-cache, must-revalidate"
    };
    embed_file(rel, cache)
}

async fn serve_model_icon(AxumPath(path): AxumPath<String>) -> Response {
    let rel = format!("models/{}", path.trim_start_matches('/'));
    embed_file(&rel, "public, max-age=86400")
}

async fn api_health() -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "app": "agy-local-win",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn api_build() -> impl IntoResponse {
    let build_id = StaticAssets::get("BUILD_ID")
        .map(|f| String::from_utf8_lossy(&f.data).trim().to_string())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    Json(json!({
        "build_id": build_id,
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

pub(super) async fn fallback_handler(uri: axum::http::Uri) -> Response {
    let p = uri.path();
    if p.starts_with("/api/") {
        return (StatusCode::NOT_FOUND, Json(json!({ "detail": "Not found" }))).into_response();
    }
    serve_index().await
}
