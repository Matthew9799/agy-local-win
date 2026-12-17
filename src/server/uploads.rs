//! File uploads, chat shared files (`share_file` routes), SVG/HTML sandbox hardening, and artifacts CRUD.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use axum::extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::extract::extract_document_text;

use super::common::{api_err, ApiErr, AuthSession};
use super::AppState;

const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
const MAX_TOTAL_UPLOAD_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/artifacts",
            get(api_artifacts_list).post(api_artifacts_create),
        )
        .route("/api/artifacts/{aid}", delete(api_artifacts_delete))
        .route(
            "/api/uploads",
            post(api_upload_file).layer(DefaultBodyLimit::max(MAX_TOTAL_UPLOAD_BYTES)),
        )
        .route("/api/uploads/{fname}", get(api_serve_upload))
        .route("/api/uploads/{fname}/preview", get(api_preview_upload))
        .route("/api/shared/{fname}", get(api_serve_shared))
        .route("/api/shared/{fname}/preview", get(api_preview_shared))
}

#[derive(Deserialize)]
struct ArtifactQuery {
    #[serde(default)]
    conversation_id: Option<String>,
}

async fn api_artifacts_list(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<ArtifactQuery>,
) -> Json<Value> {
    Json(json!({ "artifacts": st.db.list_artifacts(q.conversation_id.as_deref()) }))
}

#[derive(Deserialize)]
struct ArtifactCreateReq {
    #[serde(default)]
    conversation_id: String,
    title: String,
    content: String,
    #[serde(default = "default_kind")]
    kind: String,
    #[serde(default)]
    language: String,
    #[serde(default)]
    file_path: String,
}

fn default_kind() -> String {
    "note".to_string()
}

async fn api_artifacts_create(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(req): Json<ArtifactCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    let a = st
        .db
        .create_artifact(
            &req.conversation_id,
            &req.title,
            &req.kind,
            &req.content,
            &req.language,
            &req.file_path,
        )
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "artifact": a })))
}

async fn api_artifacts_delete(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(aid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st
        .db
        .delete_artifact(&aid)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err(api_err(StatusCode::NOT_FOUND, "Artifact not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

fn sanitize_upload_filename(orig_name: &str) -> String {
    let base_name = orig_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("upload.bin");
    let mut cleaned: String = base_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || ".-_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", ".");
    }
    cleaned = cleaned.trim_matches('.').to_string();
    if cleaned.is_empty() {
        return "upload.bin".to_string();
    }
    if cleaned.len() > 160 {
        if let Some(dot) = cleaned.rfind('.') {
            let ext = &cleaned[dot..];
            if ext.len() > 1 && ext.len() <= 16 {
                let stem_max = 160 - ext.len();
                let stem = cleaned[..dot.min(stem_max)].trim_end_matches('.');
                return if stem.is_empty() {
                    format!("upload{ext}")
                } else {
                    format!("{stem}{ext}")
                };
            }
        }
        cleaned.truncate(160);
        cleaned = cleaned.trim_end_matches('.').to_string();
        if cleaned.is_empty() {
            return "upload.bin".to_string();
        }
    }
    cleaned
}

fn read_bounded_prefix(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    f.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

pub(super) fn confine_dir_file(dir: &Path, fname: &str) -> Result<PathBuf, ApiErr> {
    let candidate = Path::new(fname);
    if fname.is_empty()
        || fname.contains('\0')
        || fname.contains('/')
        || fname.contains('\\')
        || fname.contains("..")
    {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid filename"));
    }
    let mut comps = candidate.components();
    if !matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid filename"));
    }
    let dir_canon =
        std::fs::canonicalize(dir).map_err(|_| api_err(StatusCode::NOT_FOUND, "File not found"))?;
    let target = std::fs::canonicalize(dir_canon.join(fname))
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "File not found"))?;
    if !target.starts_with(&dir_canon) {
        return Err(api_err(StatusCode::FORBIDDEN, "Refusing escaped path"));
    }
    Ok(target)
}

async fn api_upload_file(
    _auth: AuthSession,
    State(st): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiErr> {
    let upload_dir = st.cfg.lock().await.uploads_dir();
    std::fs::create_dir_all(&upload_dir)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut total_bytes: usize = 0;
    let mut uploaded: Vec<Value> = Vec::new();
    loop {
        let next = multipart.next_field().await.map_err(|e| {
            api_err(StatusCode::BAD_REQUEST, format!("Invalid multipart payload: {e}"))
        })?;
        let Some(mut field) = next else {
            break;
        };
        let orig_name = field.file_name().unwrap_or("upload.bin").to_string();
        let safe_name = sanitize_upload_filename(&orig_name);
        let stored_name = format!("{}_{}", &Uuid::new_v4().simple().to_string()[..10], safe_name);
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_UPLOAD_BYTES {
                return Err(api_err(StatusCode::PAYLOAD_TOO_LARGE, "Upload exceeds 32MB"));
            }
            if total_bytes.saturating_add(bytes.len() + chunk.len()) > MAX_TOTAL_UPLOAD_BYTES {
                return Err(api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Total upload request exceeds 64MB",
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        let size = bytes.len();
        let dest = upload_dir.join(&stored_name);
        let ext = dest
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp");
        let is_pdf = ext == "pdf";
        let is_office = matches!(ext.as_str(), "docx" | "xlsx" | "xlsm" | "xls" | "pptx");
        let mime = mime_guess::from_path(&dest)
            .first_or_octet_stream()
            .as_ref()
            .to_string();

        let dest_c = dest.clone();
        let ext_c = ext.clone();
        let bytes_c = bytes.clone();
        let extracted = tokio::task::spawn_blocking(move || -> Result<String, String> {
            std::fs::write(&dest_c, &bytes_c).map_err(|e| e.to_string())?;
            Ok(extract_document_text(&dest_c, &ext_c, 120_000))
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e))?;

        let sample_len = bytes.len().min(4096);
        let binary = bytes[..sample_len].contains(&0) && !is_pdf && !is_office;
        let truncated_preview = extracted.chars().count() >= 120_000;

        uploaded.push(json!({
            "name": orig_name,
            "original_name": orig_name,
            "filename": stored_name,
            "stored_name": stored_name,
            "ext": ext,
            "path": dest.display().to_string(),
            "url": format!("/api/uploads/{stored_name}"),
            "preview_url": format!("/api/uploads/{stored_name}/preview"),
            "size": size,
            "binary": binary,
            "is_image": is_image,
            "is_pdf": is_pdf,
            "is_office": is_office,
            "truncated_preview": truncated_preview,
            "mime_type": mime,
            "text": extracted,
            "extracted_text": extracted,
        }));
    }

    let mut out = serde_json::Map::new();
    if let Some(first) = uploaded.first().and_then(|v| v.as_object()) {
        for (k, v) in first {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("ok".to_string(), json!(true));
    out.insert("files".to_string(), json!(uploaded));
    Ok(Json(Value::Object(out)))
}

fn display_name_from_stored(fname: &str) -> &str {
    if let Some((prefix, rest)) = fname.split_once('_') {
        if (prefix.len() == 8 || prefix.len() == 10 || prefix.len() == 12)
            && prefix.chars().all(|c| c.is_ascii_hexdigit())
            && !rest.is_empty()
        {
            return rest;
        }
    }
    fname
}

fn is_active_web_ext(ext: &str) -> bool {
    matches!(ext, "svg" | "html" | "htm" | "xhtml" | "xml" | "js" | "mjs")
}

fn build_file_response(
    fname: &str,
    path: &Path,
    bytes: Vec<u8>,
    force_inline: Option<bool>,
) -> Response {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let active = is_active_web_ext(&ext);
    let safe_inline = matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf" | "txt" | "md" | "json" | "csv" | "log"
    );
    let inline = match force_inline {
        Some(true) => !active && safe_inline,
        Some(false) => false,
        None => !active && safe_inline,
    };
    let clean_name = display_name_from_stored(fname).replace('"', "_");
    let disp = if inline {
        format!("inline; filename=\"{clean_name}\"")
    } else {
        format!("attachment; filename=\"{clean_name}\"")
    };
    let mime = mime_guess::from_path(path)
        .first_or_octet_stream()
        .as_ref()
        .to_string();
    let mut resp = (StatusCode::OK, bytes).into_response();
    let h = resp.headers_mut();
    if let Ok(hv) = HeaderValue::from_str(&mime) {
        h.insert(header::CONTENT_TYPE, hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&disp) {
        h.insert(header::CONTENT_DISPOSITION, hv);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    resp
}

#[derive(Deserialize)]
struct SharedDownloadQuery {
    #[serde(default)]
    inline: Option<String>,
}

async fn api_serve_upload(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(fname): AxumPath<String>,
    Query(q): Query<SharedDownloadQuery>,
) -> Result<Response, ApiErr> {
    let dir = st.cfg.lock().await.uploads_dir();
    let p = confine_dir_file(&dir, &fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    let p_c = p.clone();
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(&p_c))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let want_inline = matches!(
        q.inline.as_deref(),
        Some("1" | "true" | "yes" | "inline")
    );
    Ok(build_file_response(
        &fname,
        &p,
        bytes,
        if q.inline.is_some() {
            Some(want_inline)
        } else {
            None
        },
    ))
}

async fn api_preview_upload(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
    let dir = st.cfg.lock().await.uploads_dir();
    let p = confine_dir_file(&dir, &fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    preview_file_response(&fname, &p, "/api/uploads").await
}

async fn api_serve_shared(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(fname): AxumPath<String>,
    Query(q): Query<SharedDownloadQuery>,
) -> Result<Response, ApiErr> {
    let dir = st.cfg.lock().await.shared_dir();
    let p = confine_dir_file(&dir, &fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "Shared file not found"));
    }
    let p_c = p.clone();
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(&p_c))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let want_inline = matches!(
        q.inline.as_deref(),
        Some("1" | "true" | "yes" | "inline")
    );
    Ok(build_file_response(
        &fname,
        &p,
        bytes,
        Some(want_inline),
    ))
}

async fn api_preview_shared(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
    let dir = st.cfg.lock().await.shared_dir();
    let p = confine_dir_file(&dir, &fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "Shared file not found"));
    }
    preview_file_response(&fname, &p, "/api/shared").await
}

async fn preview_file_response(
    fname: &str,
    p: &Path,
    url_prefix: &str,
) -> Result<Response, ApiErr> {
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp") {
        let p_c = p.to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(&p_c))
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return Ok(build_file_response(fname, p, bytes, Some(true)));
    }
    if is_active_web_ext(&ext) {
        let p_c = p.to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(&p_c))
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return Ok(build_file_response(fname, p, bytes, Some(false)));
    }
    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let is_pdf = ext == "pdf";
    let p_c = p.to_path_buf();
    let ext_c = ext.clone();
    let text = tokio::task::spawn_blocking(move || {
        let extracted = extract_document_text(&p_c, &ext_c, 60_000);
        if !extracted.is_empty() {
            extracted
        } else if !is_pdf {
            let raw = read_bounded_prefix(&p_c, 256 * 1024).unwrap_or_default();
            let sample_len = raw.len().min(4096);
            if raw[..sample_len].contains(&0) {
                String::new()
            } else {
                String::from_utf8_lossy(&raw).chars().take(60_000).collect()
            }
        } else {
            String::new()
        }
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "filename": fname,
        "name": display_name_from_stored(fname),
        "size": size,
        "is_pdf": is_pdf,
        "is_image": false,
        "url": format!("{url_prefix}/{fname}"),
        "content": text,
        "text": text,
    }))
    .into_response())
}
