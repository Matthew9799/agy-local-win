//! Host operations summary, logs viewer, Docker container controls, file backup maintenance, and consistent ZIP backup export.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::sse::Event;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sysinfo::System;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use uuid::Uuid;

use crate::backups;

use super::common::{api_err, api_ok_true, sse_response, ApiErr, AuthSession};
use super::AppState;

struct TempFileCleanup(PathBuf);
impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/logs/sources", get(api_logs_sources))
        .route("/api/logs/stream", get(api_logs_stream))
        .route("/api/docker/containers", get(api_docker_containers))
        .route(
            "/api/docker/containers/{name}/restart",
            post(api_docker_restart),
        )
        .route("/api/ops/summary", get(api_ops_summary))
        .route("/api/ops/fail2ban/unban", post(api_ok_true))
        .route("/api/ops/run-script", post(api_ok_true))
        // v5.5.1 (port of agy-local-web 444ab1f): self-update route removed — Windows
        // builds update via the installer/service; no self-update API surface.
        .route("/api/backup/export", get(api_backup_export))
        .route("/api/ops/file-backups", get(api_file_backup_status))
        .route("/api/ops/file-backups/sweep", post(api_file_backup_sweep))
}

/// Strictly confine a log filename within `log_dir` against path traversal and symlinks.
#[allow(clippy::result_unit_err)]
pub fn confine_log_path(log_dir: &Path, raw: &str) -> Result<PathBuf, ()> {
    let name = raw.trim();
    if name.is_empty()
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return Err(());
    }
    let mut comps = Path::new(name).components();
    if !matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(());
    }
    let dir_canon = std::fs::canonicalize(log_dir).map_err(|_| ())?;
    let resolved = std::fs::canonicalize(dir_canon.join(name)).map_err(|_| ())?;
    if !resolved.starts_with(&dir_canon) || !resolved.is_file() {
        return Err(());
    }
    Ok(resolved)
}

fn configure_hidden_cmd(cmd: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

pub(crate) fn valid_container_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

async fn api_logs_sources(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let mut sources = BTreeMap::new();
    let log_dir = st.cfg.lock().await.logs_dir();
    if let Ok(rd) = std::fs::read_dir(&log_dir) {
        for e in rd.flatten() {
            if e.path().is_file() {
                let name = e.file_name().to_string_lossy().into_owned();
                sources.insert(
                    format!("file:{name}"),
                    json!({
                        "id": format!("file:{name}"),
                        "label": name,
                        "type": "file",
                        "path": e.path().display().to_string(),
                    }),
                );
            }
        }
    }
    Json(json!({ "sources": sources.into_values().collect::<Vec<_>>() }))
}

#[derive(Deserialize)]
struct LogQ {
    source: String,
    #[serde(default = "def_tail")]
    tail: usize,
}
fn def_tail() -> usize {
    120
}

async fn api_logs_stream(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<LogQ>,
) -> Result<Response, ApiErr> {
    let log_dir = st.cfg.lock().await.logs_dir();
    if let Some(fname) = q.source.strip_prefix("file:") {
        let p = confine_log_path(&log_dir, fname)
            .map_err(|_| api_err(StatusCode::FORBIDDEN, "Refusing to read outside log directory"))?;
        let tail = q.tail.clamp(10, 500);
        let text = tokio::task::spawn_blocking(move || std::fs::read_to_string(&p).unwrap_or_default())
            .await
            .unwrap_or_default();
        let all_lines: Vec<String> = text.lines().map(str::to_string).collect();
        let start = all_lines.len().saturating_sub(tail);
        let tail_lines = all_lines[start..].to_vec();
        let stream = async_stream::stream! {
            for ln in tail_lines {
                yield Ok::<_, Infallible>(
                    Event::default().event("log").data(json!({"line": ln}).to_string())
                );
            }
        };
        return Ok(sse_response(stream));
    }
    if let Some(cname) = q.source.strip_prefix("docker:") {
        if !valid_container_name(cname) {
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid container name"));
        }
        let tail = q.tail.clamp(10, 500);
        let mut cmd = Command::new("docker");
        cmd.args(["logs", "--tail", &tail.to_string(), "-f", cname])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_hidden_cmd(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(128);
        if let Some(stdout) = child.stdout.take() {
            let tx_out = tx.clone();
            tokio::spawn(async move {
                let mut r = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = r.next_line().await {
                    if tx_out.send(line).await.is_err() {
                        break;
                    }
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let tx_err = tx.clone();
            tokio::spawn(async move {
                let mut r = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = r.next_line().await {
                    if tx_err.send(line).await.is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let stream = async_stream::stream! {
            let mut child = child;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(15)) => {
                        yield Ok::<_, Infallible>(Event::default().event("ping").data("{}"));
                    }
                    maybe_line = rx.recv() => {
                        match maybe_line {
                            Some(line) => {
                                yield Ok::<_, Infallible>(
                                    Event::default().event("log").data(json!({"line": line}).to_string())
                                );
                            }
                            None => break,
                        }
                    }
                }
            }
            let _ = child.kill().await;
        };
        return Ok(sse_response(stream));
    }
    Err(api_err(StatusCode::BAD_REQUEST, "Invalid log source"))
}

async fn api_docker_containers(_auth: AuthSession) -> Json<Value> {
    let mut cmd = Command::new("docker");
    cmd.args(["ps", "-a", "--format", "{{json .}}"]);
    configure_hidden_cmd(&mut cmd);
    let out = cmd.output().await;
    let mut containers = Vec::new();
    if let Ok(o) = out {
        if o.status.success() {
            for ln in String::from_utf8_lossy(&o.stdout).lines() {
                if let Ok(v) = serde_json::from_str::<Value>(ln) {
                    containers.push(v);
                }
            }
        }
    }
    Json(json!({ "containers": containers }))
}

async fn api_docker_restart(
    _auth: AuthSession,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !valid_container_name(&name) {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid container name"));
    }
    let mut cmd = Command::new("docker");
    cmd.args(["restart", &name]);
    configure_hidden_cmd(&mut cmd);
    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
    .await
    .map_err(|_| api_err(StatusCode::GATEWAY_TIMEOUT, "Docker restart timed out"))?
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !out.status.success() {
        return Err(api_err(
            StatusCode::BAD_GATEWAY,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    Ok(Json(json!({ "ok": true, "container": name })))
}

async fn api_ops_summary(_auth: AuthSession, State(st): State<AppState>) -> Json<Value> {
    let (tot_gb, used_gb, cpu_pct) = tokio::task::spawn_blocking(|| {
        let mut sys = System::new_all();
        sys.refresh_all();
        let tot_gb =
            ((sys.total_memory() as f64 / (1024.0 * 1024.0 * 1024.0)) * 10.0).round() / 10.0;
        let used_gb =
            ((sys.used_memory() as f64 / (1024.0 * 1024.0 * 1024.0)) * 10.0).round() / 10.0;
        let cpu_pct = (sys.global_cpu_usage() as f64 * 10.0).round() / 10.0;
        (tot_gb, used_gb, cpu_pct)
    })
    .await
    .unwrap_or((0.0, 0.0, 0.0));
    let eng = st.engine.status().await;
    Json(json!({
        "ram": { "used_gb": used_gb, "total_gb": tot_gb },
        "load": [cpu_pct, 0.0, 0.0],
        "disks": [],
        "fail2ban": [],
        "scripts": [],
        "engine": eng,
    }))
}

async fn api_backup_export(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Response, ApiErr> {
    let cfg = st.cfg.lock().await.clone();
    let db = st.db.clone();
    let tmp = db
        .db_dir()
        .join(format!(".agy_backup_{}.db", Uuid::new_v4().simple()));

    let zip_bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let _cleanup = TempFileCleanup(tmp.clone());
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| e.to_string())?;
        }
        db.backup_sqlite_to_file(&tmp).map_err(|e| e.to_string())?;
        let db_bytes = std::fs::read(&tmp).map_err(|e| e.to_string())?;

        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            if let Ok(cfg_bytes) = std::fs::read(cfg.config_path()) {
                let _ = zip.start_file("config.json", opts);
                let _ = zip.write_all(&cfg_bytes);
            }
            let _ = zip.start_file("agy.db", opts);
            let _ = zip.write_all(&db_bytes);
            zip.finish().map_err(|e| e.to_string())?;
        }
        Ok(buf.into_inner())
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"agy-backup.zip\"",
        )
        .body(Body::from(zip_bytes))
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn api_file_backup_status(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let db = st.db.clone();
    let status = tokio::task::spawn_blocking(move || backups::backup_status(&db))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(status))
}

async fn api_file_backup_sweep(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Json<Value> {
    let removed = tokio::task::spawn_blocking({
        let db = st.db.clone();
        move || backups::sweep_backups(&db)
    })
    .await
    .unwrap_or(0);
    Json(json!({ "ok": true, "removed_sets": removed }))
}

#[cfg(test)]
mod tests {
    use super::valid_container_name;

    #[test]
    fn container_name_validation_blocks_flag_injection() {
        assert!(valid_container_name("agy-local-web"));
        assert!(valid_container_name("my_app.1"));
        assert!(!valid_container_name(""));
        assert!(!valid_container_name("-all"));
        assert!(!valid_container_name("--help"));
        assert!(!valid_container_name(".hidden"));
        assert!(!valid_container_name("bad/name"));
    }
}
