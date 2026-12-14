//! Agent-to-user chat file sharing (`share_file` tool) with workspace
//! confinement, filename sanitization, Windows reserved-name protection,
//! size/count caps, and immutable snapshots.

use std::io::Read;
use std::path::Path;

use base64::Engine as _;
use serde_json::{json, Value};
use uuid::Uuid;

use super::path::resolve_workspace_path;
use super::truncate_chars;

pub const MAX_SHARED_FILES_PER_TURN: usize = 12;

fn guard_windows_reserved_name(name: &str) -> String {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    let is_reserved = matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_reserved {
        format!("_{name}")
    } else {
        name.to_string()
    }
}

/// Sanitize a user/model-supplied display filename into a safe single-segment
/// basename (no path separators, no `..`, ASCII-safe, max 120 chars preserving
/// extension, Windows reserved stems prefixed).
pub fn sanitize_shared_filename(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Error: filename is required.".to_string());
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if base.is_empty() || base == "." || base == ".." {
        return Err("Error: invalid filename.".to_string());
    }
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.');
    if cleaned.is_empty() || cleaned.contains("..") {
        return Err("Error: invalid filename.".to_string());
    }
    if cleaned.len() <= 120 {
        return Ok(guard_windows_reserved_name(cleaned));
    }
    if let Some(dot) = cleaned.rfind('.') {
        let ext = &cleaned[dot..];
        if ext.len() <= 16 && dot > 0 {
            let stem_max = 120usize.saturating_sub(ext.len());
            let stem = cleaned[..stem_max.min(dot)].trim_end_matches('.');
            if !stem.is_empty() {
                let out = format!("{stem}{ext}");
                if !out.contains("..") {
                    return Ok(guard_windows_reserved_name(&out));
                }
            }
        }
    }
    let clamped = cleaned[..120].trim_matches('.');
    if clamped.is_empty() || clamped.contains("..") {
        return Err("Error: invalid filename.".to_string());
    }
    Ok(guard_windows_reserved_name(clamped))
}

/// Execute the `share_file` tool, returning structured file metadata on success.
pub fn execute_share_file(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    skills_dir: Option<&Path>,
    shared_dir: &Path,
    max_bytes: usize,
    already_shared_count: usize,
) -> Result<Value, String> {
    if already_shared_count >= MAX_SHARED_FILES_PER_TURN {
        return Err(format!(
            "Error: maximum of {MAX_SHARED_FILES_PER_TURN} shared files per turn reached."
        ));
    }

    let raw_path = args
        .get("path")
        .or_else(|| args.get("Path"))
        .or_else(|| args.get("file_path"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_content = args
        .get("content")
        .or_else(|| args.get("Content"))
        .and_then(|v| v.as_str());
    let raw_filename = args
        .get("filename")
        .or_else(|| args.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let encoding = args
        .get("encoding")
        .and_then(|v| v.as_str())
        .unwrap_or("utf8")
        .trim()
        .to_ascii_lowercase();
    let description = args
        .get("description")
        .or_else(|| args.get("caption"))
        .and_then(|v| v.as_str())
        .map(|s| truncate_chars(s.trim(), 240))
        .unwrap_or_default();

    let (display_name, bytes): (String, Vec<u8>) = if let Some(path_str) = raw_path {
        let resolved =
            resolve_workspace_path(path_str, workspace, allow_outside_reads, false, skills_dir)?;
        let f = std::fs::File::open(&resolved)
            .map_err(|e| format!("Error: cannot read {}: {e}", resolved.display()))?;
        let meta = f
            .metadata()
            .map_err(|e| format!("Error: cannot read {}: {e}", resolved.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "Error: {} is not a regular file.",
                resolved.display()
            ));
        }
        if meta.len() as usize > max_bytes {
            return Err(format!(
                "Error: file exceeds the {} MB sharing limit.",
                (max_bytes / (1024 * 1024)).max(1)
            ));
        }
        let mut data = Vec::new();
        f.take((max_bytes + 1) as u64)
            .read_to_end(&mut data)
            .map_err(|e| format!("Error: failed reading {}: {e}", resolved.display()))?;
        if data.len() > max_bytes {
            return Err(format!(
                "Error: file exceeds the {} MB sharing limit.",
                (max_bytes / (1024 * 1024)).max(1)
            ));
        }
        let fallback_name = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("shared_file");
        let name = sanitize_shared_filename(raw_filename.unwrap_or(fallback_name))?;
        (name, data)
    } else if let Some(content_str) = raw_content {
        let fname = raw_filename.ok_or_else(|| {
            "Error: `filename` is required when creating a shared file from `content`.".to_string()
        })?;
        let name = sanitize_shared_filename(fname)?;
        let data = match encoding.as_str() {
            "base64" => {
                let max_b64_chars = (max_bytes / 3 + 2) * 4;
                let non_ws_count = content_str
                    .bytes()
                    .filter(|b| !b.is_ascii_whitespace())
                    .count();
                if non_ws_count > max_b64_chars {
                    return Err(format!(
                        "Error: base64 content exceeds the {} MB sharing limit.",
                        (max_bytes / (1024 * 1024)).max(1)
                    ));
                }
                let compact: String = content_str
                    .chars()
                    .filter(|c| !c.is_ascii_whitespace())
                    .collect();
                base64::engine::general_purpose::STANDARD
                    .decode(compact)
                    .map_err(|e| format!("Error: invalid base64 content: {e}"))?
            }
            "" | "utf8" | "utf-8" | "text" => content_str.as_bytes().to_vec(),
            other => {
                return Err(format!(
                    "Error: unsupported encoding '{other}' (expected utf8 or base64)."
                ));
            }
        };
        if data.len() > max_bytes {
            return Err(format!(
                "Error: content exceeds the {} MB sharing limit.",
                (max_bytes / (1024 * 1024)).max(1)
            ));
        }
        (name, data)
    } else {
        return Err(
            "Error: provide either `path` (existing file in workspace) or `filename` + `content`."
                .to_string(),
        );
    };

    std::fs::create_dir_all(shared_dir)
        .map_err(|e| format!("Error: failed creating shared files directory: {e}"))?;

    let id = Uuid::new_v4().simple().to_string()[..10].to_string();
    let stored_name = format!("{id}_{display_name}");
    let dest = shared_dir.join(&stored_name);
    std::fs::write(&dest, &bytes)
        .map_err(|e| format!("Error: failed writing shared file: {e}"))?;

    let ext = dest
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = mime_guess::from_path(&dest)
        .first_or_octet_stream()
        .as_ref()
        .to_string();
    // Raster images can be previewed inline; SVG is intentionally false for XSS safety.
    let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp");
    let is_pdf = ext == "pdf";

    Ok(json!({
        "id": id,
        "stored_name": stored_name,
        "name": display_name,
        "size": bytes.len(),
        "ext": ext,
        "mime": mime,
        "is_image": is_image,
        "is_pdf": is_pdf,
        "description": description,
        "url": format!("/api/shared/{stored_name}"),
        "preview_url": format!("/api/shared/{stored_name}/preview"),
    }))
}
