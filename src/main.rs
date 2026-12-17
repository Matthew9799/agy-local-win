#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use agy_local_win::{config, desktop, engine, hardware, models, optimizer, server, win_service};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

#[cfg(windows)]
fn attach_parent_console_if_cli() {
    // Only attach to an existing terminal when invoked with explicit CLI arguments
    // so GUI/installer launches never flash or spawn a console window.
    if std::env::args_os().len() > 1 {
        extern "system" {
            fn AttachConsole(dwProcessId: u32) -> i32;
        }
        unsafe {
            let _ = AttachConsole(0xFFFF_FFFF);
        }
    }
}

#[derive(Parser)]
#[command(
    name = "agy-local-win",
    version,
    about = "Self-contained standalone Rust Windows desktop app & service for local llama.cpp (RDNA 3.5 / Vulkan / ROCm)"
)]
struct Cli {
    /// Override data directory (default: %LOCALAPPDATA%\\AgyLocal, or ./data in portable mode)
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Store all engines, models, config.json, and DB in ./data next to the executable
    #[arg(long)]
    portable: bool,

    /// Run headless HTTP/SSE server without opening a native desktop window
    #[arg(long)]
    headless: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch standalone Antigravity Local desktop app (or headless server with --headless)
    App {
        #[arg(long)]
        port: Option<u16>,
    },
    /// Start the Antigravity Local headless web server + supervised llama-server
    Serve {
        #[arg(long)]
        port: Option<u16>,
    },
    /// Manage the Windows System Service (install | uninstall | start | stop | status | run)
    Service { action: String },
    /// Manage the built-in llama.cpp + ROCm/Vulkan engine (install | status | start | stop | restart)
    Engine {
        action: String,
        #[arg(long, default_value = "auto")]
        backend: String,
    },
    /// Model presets & Hugging Face GGUF downloader (presets | list | download)
    Model {
        action: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        file: Option<String>,
    },
    /// Probe hardware (CPU/RAM/RDNA 3.5 GPU/ROCm/Vulkan) and print/apply optimal config.json
    Optimize {
        #[arg(long, default_value_t = 19.2)]
        model_gib: f64,
        #[arg(long)]
        apply: bool,
    },
}

fn main() -> Result<()> {
    #[cfg(windows)]
    attach_parent_console_if_cli();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "agy_local_win=info,tower_http=warn".into()),
        )
        .init();

    let cli = Cli::parse();
    let effective_data_dir = if cli.portable {
        Some(config::AppConfig::portable_data_dir())
    } else {
        cli.data_dir
    };

    // On Windows double-click (no subcommand and not --headless), launch native WebView2 desktop app!
    // Otherwise run Tokio runtime for headless Serve / Service / CLI commands.
    let cmd = cli.command.unwrap_or({
        if cfg!(windows) && !cli.headless {
            Commands::App { port: None }
        } else {
            Commands::Serve { port: None }
        }
    });

    match cmd {
        Commands::App { port } => {
            let mut cfg = config::AppConfig::load_or_create(effective_data_dir)?;
            if let Some(p) = port {
                cfg.port = p;
            }
            if !cfg!(windows) || cli.headless || !cfg.desktop_window {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(server::serve_forever(Some(cfg), None))?;
                return Ok(());
            }

            let data_dir = cfg.data_dir.clone();
            // Review P1-7: set WEBVIEW2_USER_DATA_FOLDER before ANY thread is
            // spawned — std::env::set_var is unsound once other threads exist.
            desktop::prepare_webview_data_dir(&data_dir);
            let (tx_url, rx_url) = std::sync::mpsc::channel::<String>();
            let (tx_shutdown, rx_shutdown) = tokio::sync::oneshot::channel::<()>();

            let srv_handle = std::thread::spawn(move || {
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::error!("Failed to start runtime: {}", e);
                        return;
                    }
                };
                rt.block_on(async move {
                    if let Err(e) = server::serve_desktop(cfg, tx_url, rx_shutdown).await {
                        tracing::error!("Desktop server error: {}", e);
                    }
                });
            });

            let url = rx_url
                .recv_timeout(std::time::Duration::from_secs(15))
                .map_err(|_| anyhow::anyhow!("Timed out waiting for local embedded server"))?;
            let _ = desktop::run_native_window(&url, &data_dir);
            let _ = tx_shutdown.send(());
            let _ = srv_handle.join();
            Ok(())
        }
        Commands::Serve { port } => {
            let mut cfg = config::AppConfig::load_or_create(effective_data_dir)?;
            if let Some(p) = port {
                cfg.port = p;
            }
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(server::serve_forever(Some(cfg), None))?;
            Ok(())
        }
        Commands::Service { action } => {
            let res = match action.as_str() {
                "install" => win_service::install_service()?,
                "uninstall" => win_service::uninstall_service()?,
                "start" => win_service::control_service("start")?,
                "stop" => win_service::control_service("stop")?,
                "status" => win_service::control_service("query")?,
                "run" => {
                    win_service::run_windows_service_dispatcher()?;
                    return Ok(());
                }
                other => anyhow::bail!("Unknown service action '{}'", other),
            };
            println!("{}", res);
            Ok(())
        }
        Commands::Engine { action, backend } => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                let cfg = Arc::new(Mutex::new(config::AppConfig::load_or_create(effective_data_dir)?));
                let mgr = engine::EngineManager::new(cfg.clone());
                match action.as_str() {
                    "install" => {
                        let eff = if backend == "auto" {
                            hardware::HardwareProfile::detect().recommended_backend
                        } else {
                            backend
                        };
                        println!("Installing latest llama.cpp ({})...", eff);
                        let bin = mgr.install_latest(&eff).await?;
                        println!("Installed llama-server at: {}", bin.display());
                    }
                    "status" => println!("{}", serde_json::to_string_pretty(&mgr.status().await)?),
                    "start" => {
                        mgr.start().await?;
                        println!("llama-server started.");
                    }
                    "stop" => {
                        mgr.stop().await?;
                        println!("llama-server stopped.");
                    }
                    "restart" => {
                        mgr.restart().await?;
                        println!("llama-server restarted cleanly with current config.json.");
                    }
                    other => anyhow::bail!("Unknown engine action '{}'", other),
                }
                Ok::<(), anyhow::Error>(())
            })?;
            Ok(())
        }
        Commands::Model { action, repo, file } => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                let cfg = config::AppConfig::load_or_create(effective_data_dir)?;
                match action.as_str() {
                    "presets" => println!("{}", serde_json::to_string_pretty(&models::rdna35_presets())?),
                    "list" => println!("{}", serde_json::to_string_pretty(&models::list_local_models(&cfg.models_dir()))?),
                    "download" => {
                        let r = repo.unwrap_or_else(|| "unsloth/Qwen3-30B-A3B-GGUF".to_string());
                        let f = file.unwrap_or_else(|| "Qwen3-30B-A3B-UD-IQ4_XS.gguf".to_string());
                        let mgr = models::ModelDownloader::new();
                        let prog = mgr.start_download(cfg.models_dir(), r, f, None).await?;
                        let id = prog.id.clone();
                        println!("Started download task: {}", id);
                        // v2.4.0 (review P2-13): bounded polling. The loop used to
                        // spin forever if the downloader never reported done/error
                        // (e.g. server hang mid-stream). Overall deadline + stall
                        // detection make the CLI exit with a clear error instead.
                        const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
                        const OVERALL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
                        const STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
                        let start = std::time::Instant::now();
                        let mut last_pct: f64 = -1.0;
                        let mut last_progress = std::time::Instant::now();
                        loop {
                            tokio::time::sleep(POLL_INTERVAL).await;
                            if start.elapsed() > OVERALL_DEADLINE {
                                anyhow::bail!("Download exceeded the 6h overall deadline; task {id} left running server-side");
                            }
                            if let Some(p) = mgr.list().await.into_iter().find(|d| d.id == id) {
                                println!("[{}] {:.1}% -> {}", p.status, p.percent, p.dest_path);
                                if p.status == "done" {
                                    break;
                                }
                                if p.status == "error" {
                                    anyhow::bail!("Download task {id} reported an error");
                                }
                                if p.percent > last_pct {
                                    last_pct = p.percent;
                                    last_progress = std::time::Instant::now();
                                } else if last_progress.elapsed() > STALL_LIMIT && p.percent > 0.0 {
                                    anyhow::bail!("Download stalled at {:.1}% for over 10 minutes; task {id} left running server-side", p.percent);
                                }
                            } else if last_progress.elapsed() > STALL_LIMIT {
                                anyhow::bail!("Download task {id} disappeared from the downloader list for over 10 minutes");
                            }
                        }
                    }
                    other => anyhow::bail!("Unknown model action '{}'", other),
                }
                Ok::<(), anyhow::Error>(())
            })?;
            Ok(())
        }
        Commands::Optimize { model_gib, apply } => {
            let mut cfg = config::AppConfig::load_or_create(effective_data_dir)?;
            let hw = hardware::HardwareProfile::detect();
            let report = optimizer::recommend_engine_config(&hw, model_gib, &cfg.engine);
            if apply {
                cfg.engine = report.recommended.clone();
                cfg.save()?;
            }
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
    }
}
