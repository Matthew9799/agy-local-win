//! Workspace file browser/editor, symlink-confined Git diff, and hardened WebSocket/run terminal routes.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};

use axum::extract::ws::{Message as WsMessage, WebSocket};
use axum::extract::{DefaultBodyLimit, Query, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::config::ensure_within_workspace;
use crate::tools::canonicalize_partial_strict;
use crate::util::env_truthy;

use super::common::{api_err, ApiErr, AuthSession};
use super::AppState;

const MAX_READ_BYTES: usize = 2_000_000;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/files", get(api_files_list))
        .route("/api/files/read", get(api_files_read))
        .route(
            "/api/files/write",
            put(api_files_write).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/git/diff", get(api_git_diff))
        .route("/api/terminal/run", post(api_terminal_run))
        .route("/api/terminal/ws", get(api_terminal_ws))
}

#[derive(Deserialize)]
struct PathQ {
    #[serde(default)]
    path: String,
    offset_line: Option<usize>,
    limit_lines: Option<usize>,
}

fn expand_home_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.starts_with('~') {
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            let rel = trimmed
                .trim_start_matches("~/")
                .trim_start_matches("~\\")
                .trim_start_matches('~');
            return PathBuf::from(home).join(rel);
        }
    }
    PathBuf::from(trimmed)
}

async fn files_confine(st: &AppState, raw: &str, _for_write: bool) -> Result<PathBuf, ApiErr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
    }
    let cfg = st.cfg.lock().await.clone();
    let def_ws = cfg.default_workspace.clone();
    if env_truthy("AGY_FILES_UNRESTRICTED") {
        let p = expand_home_path(trimmed);
        return Ok(if p.is_absolute() { p } else { def_ws.join(p) });
    }

    let p = expand_home_path(trimmed);
    let candidate = if p.is_absolute() { p } else { def_ws.join(p) };
    let skills_dir = cfg.shared_skills_dir();

    if let Ok(resolved) = ensure_within_workspace(&candidate, &def_ws, false) {
        return Ok(resolved);
    }
    if let (Ok(resolved), Ok(skills_canon)) = (
        canonicalize_partial_strict(&candidate),
        std::fs::canonicalize(&skills_dir),
    ) {
        if resolved.starts_with(&skills_canon) {
            return Ok(resolved);
        }
    }

    Err(api_err(
        StatusCode::FORBIDDEN,
        format!(
            "Refusing to access path outside configured workspace: {}",
            candidate.display()
        ),
    ))
}

async fn api_files_list(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<PathQ>,
) -> Result<Json<Value>, ApiErr> {
    let dir = if q.path.trim().is_empty() {
        st.cfg.lock().await.default_workspace.clone()
    } else {
        files_confine(&st, q.path.trim(), false).await?
    };
    if !dir.is_dir() {
        return Err(api_err(StatusCode::NOT_FOUND, "Directory not found"));
    }
    let dir_c = dir.clone();
    let entries = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, ApiErr> {
        let rd = std::fs::read_dir(&dir_c)
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut items = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let meta = e.metadata().ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            items.push(json!({
                "name": name,
                "path": e.path().display().to_string(),
                "is_dir": is_dir,
                "size": size,
                "mtime": mtime,
            }));
        }
        items.sort_by(|a, b| {
            let ad = a["is_dir"].as_bool().unwrap_or(false);
            let bd = b["is_dir"].as_bool().unwrap_or(false);
            bd.cmp(&ad)
                .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
        });
        Ok(items)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;

    Ok(Json(json!({
        "path": dir.display().to_string(),
        "entries": entries,
    })))
}

async fn api_files_read(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<PathQ>,
) -> Result<Json<Value>, ApiErr> {
    let p = files_confine(&st, q.path.trim(), false).await?;
    let p_c = p.clone();
    let off = q.offset_line;
    let lim = q.limit_lines;

    let payload = tokio::task::spawn_blocking(move || -> Result<Value, ApiErr> {
        let mut f = std::fs::File::open(&p_c)
            .map_err(|_| api_err(StatusCode::NOT_FOUND, "File not found"))?;
        let meta = f
            .metadata()
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if !meta.is_file() {
            return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
        }
        let mut sample = [0u8; 4096];
        let n = f
            .read(&mut sample)
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if sample[..n].contains(&0) {
            return Ok(json!({
                "path": p_c.display().to_string(),
                "binary": true,
                "content": "",
                "total_lines": 0,
                "has_more": false,
            }));
        }
        if meta.len() > MAX_READ_BYTES as u64 && off.is_none() && lim.is_none() {
            return Err(api_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "File too large (>2MB)",
            ));
        }
        f.seek(SeekFrom::Start(0))
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_READ_BYTES));
        f.take((MAX_READ_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if bytes.len() > MAX_READ_BYTES {
            bytes.truncate(MAX_READ_BYTES);
        }
        let full = String::from_utf8_lossy(&bytes).into_owned();
        if off.is_some() || lim.is_some() {
            let lines: Vec<&str> = full.lines().collect();
            let total_lines = lines.len();
            let start = off.unwrap_or(1).saturating_sub(1).min(total_lines);
            let take_n = lim.unwrap_or(400).max(1);
            let end = (start + take_n).min(total_lines);
            let sliced = lines[start..end].join("\n");
            let has_more = end < total_lines;
            Ok(json!({
                "path": p_c.display().to_string(),
                "binary": false,
                "content": sliced,
                "total_lines": total_lines,
                "offset_line": start + 1,
                "limit_lines": take_n,
                "has_more": has_more,
            }))
        } else {
            let total_lines = full.lines().count();
            Ok(json!({
                "path": p_c.display().to_string(),
                "binary": false,
                "content": full,
                "total_lines": total_lines,
                "has_more": false,
            }))
        }
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;

    Ok(Json(payload))
}

async fn api_files_write(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let path_str = body["path"].as_str().unwrap_or("").trim();
    if path_str.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
    }
    let content = body["content"].as_str().unwrap_or("");
    let p = files_confine(&st, path_str, true).await?;
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let p_c = p.clone();
    let len = content.len();
    let data = content.to_string();
    tokio::task::spawn_blocking(move || std::fs::write(&p_c, data))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "ok": true,
        "path": p.display().to_string(),
        "size": len,
    })))
}

#[derive(Deserialize)]
struct DiffQ {
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    path: String,
}

fn configure_hidden_cmd(cmd: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

async fn api_git_diff(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<DiffQ>,
) -> Result<Json<Value>, ApiErr> {
    let req_ws = if !q.workspace.trim().is_empty() {
        q.workspace.trim()
    } else {
        q.path.trim()
    };
    let ws = if req_ws.is_empty() {
        st.cfg
            .lock()
            .await
            .default_workspace
            .display()
            .to_string()
    } else {
        files_confine(&st, req_ws, false)
            .await?
            .display()
            .to_string()
    };

    let mut st_cmd = Command::new("git");
    st_cmd.args(["-C", &ws, "status", "--short"]);
    configure_hidden_cmd(&mut st_cmd);

    let mut df_cmd = Command::new("git");
    df_cmd.args(["-C", &ws, "diff"]);
    configure_hidden_cmd(&mut df_cmd);

    let status_out = tokio::time::timeout(Duration::from_secs(15), st_cmd.output())
        .await
        .ok()
        .and_then(Result::ok);
    let diff_out = tokio::time::timeout(Duration::from_secs(15), df_cmd.output())
        .await
        .ok()
        .and_then(Result::ok);

    let cap_utf8 = |b: &[u8]| -> String {
        let slice = if b.len() > 2 * 1024 * 1024 {
            &b[..2 * 1024 * 1024]
        } else {
            b
        };
        String::from_utf8_lossy(slice).into_owned()
    };

    Ok(Json(json!({
        "workspace": ws,
        "status": status_out.map(|o| cap_utf8(&o.stdout)).unwrap_or_default(),
        "diff": diff_out.map(|o| cap_utf8(&o.stdout)).unwrap_or_default(),
    })))
}

async fn api_terminal_run(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let cmd = b["command"].as_str().unwrap_or("").trim().to_string();
    if cmd.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Command is required"));
    }
    let def_ws = st
        .cfg
        .lock()
        .await
        .default_workspace
        .display()
        .to_string();
    let cwd = if let Some(raw_cwd) = b["cwd"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        files_confine(&st, raw_cwd, false)
            .await?
            .display()
            .to_string()
    } else {
        def_ws
    };
    let pool = st.agent.shell_pool.clone();
    let args = json!({ "CommandLine": cmd, "Cwd": cwd, "WaitMsBeforeAsync": 10000 });
    let (out, _) = tokio::task::spawn_blocking(move || {
        crate::tools::execute_sync_fs_tool("run_command", &args, &cwd, true, false, &pool, None)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "output": out })))
}

#[derive(Deserialize)]
struct TermWsQ {
    #[serde(default)]
    cwd: String,
}

fn check_ws_origin(headers: &HeaderMap) -> Result<(), ApiErr> {
    if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if !sfs.trim().eq_ignore_ascii_case("same-origin") {
            return Err(api_err(
                StatusCode::FORBIDDEN,
                "Cross-site WebSocket rejected",
            ));
        }
    }
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(api_err(StatusCode::FORBIDDEN, "Missing WebSocket Origin"));
    };
    let origin_norm = origin.trim_end_matches('/').to_ascii_lowercase();
    if let Ok(pinned) = std::env::var("AGY_WEB_ORIGIN") {
        let p = pinned.trim().trim_end_matches('/').to_ascii_lowercase();
        if !p.is_empty() {
            if origin_norm == p {
                return Ok(());
            }
            return Err(api_err(StatusCode::FORBIDDEN, "WebSocket Origin mismatch"));
        }
    }
    let host_hdr = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost")
        .trim()
        .to_ascii_lowercase();
    let expected_http = format!("http://{host_hdr}");
    let expected_https = format!("https://{host_hdr}");
    if origin_norm == expected_http || origin_norm == expected_https {
        return Ok(());
    }
    Err(api_err(StatusCode::FORBIDDEN, "WebSocket Origin mismatch"))
}

async fn api_terminal_ws(
    _auth: AuthSession,
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TermWsQ>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiErr> {
    check_ws_origin(&headers)?;
    let def_ws = st.cfg.lock().await.default_workspace.clone();
    let cwd = if q.cwd.trim().is_empty() {
        def_ws
    } else {
        files_confine(&st, q.cwd.trim(), false)
            .await
            .unwrap_or(def_ws)
    };
    Ok(ws.on_upgrade(move |socket| handle_terminal_ws(socket, cwd)))
}

fn spawn_utf8_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    tx: tokio::sync::mpsc::Sender<String>,
    is_windows: bool,
) {
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        let mut pending = Vec::<u8>::new();
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                break;
            }
            pending.extend_from_slice(&buf[..n]);
            let valid_len = match std::str::from_utf8(&pending) {
                Ok(_) => pending.len(),
                Err(e) => e.valid_up_to(),
            };
            let emit_len = if valid_len > 0 {
                valid_len
            } else if pending.len() >= 4 {
                pending.len()
            } else {
                continue;
            };
            let chunk = String::from_utf8_lossy(&pending[..emit_len]).into_owned();
            pending.drain(..emit_len);
            let normalized = if !is_windows {
                chunk.replace("\r\n", "\n").replace('\n', "\r\n")
            } else {
                chunk
            };
            if tx.send(normalized).await.is_err() {
                break;
            }
        }
        if !pending.is_empty() {
            let tail = String::from_utf8_lossy(&pending).into_owned();
            let _ = tx.send(tail).await;
        }
    });
}

async fn handle_terminal_ws(mut socket: WebSocket, cwd: PathBuf) {
    let dir: &Path = if cwd.is_dir() { &cwd } else { Path::new(".") };
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd.exe");
        c.args(["/Q", "/K"]);
        configure_hidden_cmd(&mut c);
        c
    } else {
        let mut c = Command::new("/bin/bash");
        c.arg("-i");
        c
    };
    let Ok(mut child) = cmd
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    else {
        return;
    };

    let mut stdin = child.stdin.take();
    let (tx_out, mut rx_out) = tokio::sync::mpsc::channel::<String>(128);
    if let Some(out) = child.stdout.take() {
        spawn_utf8_reader(out, tx_out.clone(), cfg!(windows));
    }
    if let Some(err) = child.stderr.take() {
        spawn_utf8_reader(err, tx_out.clone(), cfg!(windows));
    }
    drop(tx_out);

    loop {
        tokio::select! {
            maybe_chunk = rx_out.recv() => {
                match maybe_chunk {
                    Some(text) => {
                        if socket.send(WsMessage::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            maybe_msg = socket.recv() => {
                match maybe_msg {
                    Some(Ok(WsMessage::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            match v["type"].as_str() {
                                Some("resize") => continue,
                                Some("input") => {
                                    if let (Some(data), Some(ref mut si)) = (v["data"].as_str(), stdin.as_mut()) {
                                        let _ = si.write_all(data.as_bytes()).await;
                                        let _ = si.flush().await;
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        if let Some(ref mut si) = stdin {
                            let _ = si.write_all(txt.as_bytes()).await;
                            let _ = si.flush().await;
                        }
                    }
                    Some(Ok(WsMessage::Binary(bin))) => {
                        if let Some(ref mut si) = stdin {
                            let _ = si.write_all(&bin).await;
                            let _ = si.flush().await;
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
    drop(stdin);
    let _ = child.kill().await;
}
