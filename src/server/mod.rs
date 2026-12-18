//! Modular Axum HTTP/SSE/WebSocket server, background supervisor loops, and lifecycle entrypoints.

mod auth;
mod common;
mod conversations;
mod engine;
mod library;
mod middleware;
mod ops;
mod schedules;
mod settings;
mod static_assets;
mod subagents;
mod uploads;
mod workflows;
mod workspace;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use axum::extract::DefaultBodyLimit;
use axum::Router;
use tokio::sync::{oneshot, watch, Mutex};
use tower_http::compression::predicate::{NotForContentType, Predicate};
use tower_http::compression::CompressionLayer;

use crate::agent::AgentRuntime;
use crate::config::AppConfig;
use crate::db::Database;
use crate::engine::EngineManager;
use crate::models::ModelDownloader;

pub use engine::{probe_server_models_and_meta, ServerProbeResult};
pub use ops::confine_log_path;
pub use schedules::{compute_next_cron_run, schedule_inflight};

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Mutex<AppConfig>>,
    pub db: Arc<Database>,
    pub engine: Arc<EngineManager>,
    pub downloader: Arc<ModelDownloader>,
    pub agent: Arc<AgentRuntime>,
}

pub fn build_state(cfg: AppConfig) -> Result<AppState> {
    let db = Arc::new(Database::open(&cfg.db_path())?);
    let cfg_arc = Arc::new(Mutex::new(cfg));
    let engine = Arc::new(EngineManager::new(cfg_arc.clone()));
    let downloader = Arc::new(ModelDownloader::new());
    let agent = AgentRuntime::new(db.clone(), cfg_arc.clone(), engine.clone());
    Ok(AppState {
        cfg: cfg_arc,
        db,
        engine,
        downloader,
        agent,
    })
}

pub fn build_router(state: AppState) -> Router {
    let compress_pred = NotForContentType::new("text/event-stream")
        .and(NotForContentType::new("application/octet-stream"));

    Router::new()
        .merge(static_assets::routes())
        .merge(auth::routes())
        .merge(engine::routes())
        .merge(settings::routes())
        .merge(library::routes())
        .merge(uploads::routes())
        .merge(conversations::routes())
        .merge(subagents::routes())
        .merge(workflows::routes())
        .merge(schedules::routes())
        .merge(workspace::routes())
        .merge(ops::routes())
        .fallback(static_assets::fallback_handler)
        .layer(CompressionLayer::new().compress_when(compress_pred))
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(axum::middleware::from_fn(middleware::security_headers_mw))
        .with_state(state)
}

pub async fn serve_desktop(
    mut cfg: AppConfig,
    tx_url: std::sync::mpsc::Sender<String>,
    rx_shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    let bind_addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(_) => tokio::net::TcpListener::bind("127.0.0.1:0").await?,
    };
    let actual_port = listener.local_addr()?.port();
    cfg.port = actual_port;
    let url = format!("http://127.0.0.1:{actual_port}/");
    let state = build_state(cfg)?;
    let _ = tx_url.send(url);
    run_with_listener(state, listener, Some(rx_shutdown)).await
}

pub async fn serve_forever(
    cfg_opt: Option<AppConfig>,
    shutdown_rx: Option<oneshot::Receiver<()>>,
) -> Result<()> {
    let cfg = match cfg_opt {
        Some(c) => c,
        None => AppConfig::load_or_create(None)?,
    };
    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let state = build_state(cfg)?;
    run_with_listener(state, listener, shutdown_rx).await
}

fn cleanup_expired_dir_files(dir: &Path, max_age_secs: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Ok(meta) = p.metadata() else {
            continue;
        };
        let Ok(mod_time) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(mod_time) else {
            continue;
        };
        if age.as_secs() > max_age_secs {
            let _ = std::fs::remove_file(&p);
        }
    }
    let _ = UNIX_EPOCH;
}

async fn run_with_listener(
    state: AppState,
    listener: tokio::net::TcpListener,
    shutdown_rx: Option<oneshot::Receiver<()>>,
) -> Result<()> {
    let addr = listener.local_addr()?;
    tracing::info!(
        "Antigravity Local Server v{} listening on http://{}",
        env!("CARGO_PKG_VERSION"),
        addr
    );

    {
        let c = state.cfg.lock().await.clone();
        if c.engine.auto_start {
            if let Err(e) = state.engine.start().await {
                tracing::warn!("Initial llama-server start deferred: {e}");
            }
        }
    }

    let (stop_tx, mut stop_rx) = watch::channel(false);

    // Recover orphaned turns after restart
    {
        let agent = state.agent.clone();
        tokio::spawn(async move {
            agent.auto_resume_interrupted().await;
        });
    }

    // 30s turn/shell/schedule supervisor loop
    {
        let st_tick = state.clone();
        let mut rx_tick = stop_rx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = rx_tick.changed() => {
                        if *rx_tick.borrow() { break; }
                    }
                    _ = interval.tick() => {
                        st_tick.agent.sweep_finished_turns();
                        st_tick.agent.shell_pool.sweep_bg_tasks();
                        schedules::check_due_schedules(st_tick.clone()).await;
                    }
                }
            }
        });
    }

    // 60s engine idle unload monitor
    {
        let st_eng = state.clone();
        let mut rx_eng = stop_rx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = rx_eng.changed() => {
                        if *rx_eng.borrow() { break; }
                    }
                    _ = interval.tick() => {
                        let override_mins = st_eng
                            .db
                            .get_setting("idle_unload_minutes")
                            .and_then(|v| v.as_u64())
                            .map(|v| v as u32);
                        let _ = st_eng.engine.check_idle_unload(override_mins).await;
                    }
                }
            }
        });
    }

    // 120s llama.cpp idle slot-snapshot sweep (v2.6.0): persists hot
    // conversation KV state to --slot-save-path files so chats survive engine
    // eviction/restart; no-op unless slot caching is enabled and the managed
    // server runs with --slot-save-path.
    {
        let st_slot = state.clone();
        let mut rx_slot = stop_rx.clone();
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            let mut interval = tokio::time::interval(Duration::from_secs(120));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = rx_slot.changed() => {
                        if *rx_slot.borrow() { break; }
                    }
                    _ = interval.tick() => {
                        let cfg = st_slot.cfg.lock().await.clone();
                        if !cfg.engine.slot_caching {
                            continue;
                        }
                        crate::llama_slots::sweep_idle_conversation_slots(
                            &st_slot.db,
                            &client,
                            &cfg,
                        )
                        .await;
                    }
                }
            }
        });
    }

    // 5-minute session & upload pruning + hourly shared_dir TTL sweep
    {
        let st_maint = state.clone();
        let mut rx_maint = stop_rx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut ticks: u64 = 0;
            loop {
                tokio::select! {
                    _ = rx_maint.changed() => {
                        if *rx_maint.borrow() { break; }
                    }
                    _ = interval.tick() => {
                        ticks = ticks.wrapping_add(1);
                        let db = st_maint.db.clone();
                        let (uploads_dir, shared_dir) = {
                            let c = st_maint.cfg.lock().await;
                            (c.uploads_dir(), c.shared_dir())
                        };
                        let shared_ttl = AppConfig::shared_max_age_secs();
                        let _ = tokio::task::spawn_blocking(move || {
                            db.prune_expired_sessions();
                            db.prune_session_cache();
                            cleanup_expired_dir_files(&uploads_dir, 7 * 24 * 3600);
                            if ticks.is_multiple_of(12) {
                                cleanup_expired_dir_files(&shared_dir, shared_ttl);
                            }
                        })
                        .await;
                    }
                }
            }
        });
    }

    let app = build_router(state.clone());
    if let Some(rx) = shutdown_rx {
        let stop_tx_c = stop_tx.clone();
        tokio::spawn(async move {
            let _ = rx.await;
            let _ = stop_tx_c.send(true);
        });
        let mut rx_srv = stop_rx.clone();
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            while !*rx_srv.borrow() {
                if rx_srv.changed().await.is_err() {
                    break;
                }
            }
        })
        .await?;
    } else {
        let stop_tx_c = stop_tx.clone();
        let ctrl_c_fut = async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = stop_tx_c.send(true);
        };
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(ctrl_c_fut)
        .await?;
    }

    let _ = stop_tx.send(true);
    let _ = stop_rx.borrow_and_update();
    let _ = state.engine.stop().await;
    state.db.checkpoint_wal();
    Ok(())
}
