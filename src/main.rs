use agy_local_win::{config, engine, hardware, models, optimizer, server, win_service};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Parser)]
#[command(
    name = "agy-local-win",
    version,
    about = "Self-contained Rust Windows service & web workspace for local llama.cpp (RDNA 3.5 / Vulkan / ROCm)"
)]
struct Cli {
    /// Override data directory (default: %LOCALAPPDATA%\\AgyLocal on Windows)
    #[arg(long)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the Antigravity Local web server + supervised llama-server
    Serve {
        #[arg(long)]
        port: Option<u16>,
    },
    /// Manage the Windows System Service (install | uninstall | start | stop | status | run)
    Service {
        action: String,
    },
    /// Manage the built-in llama.cpp engine (install | status | start | stop)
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
    /// Probe hardware (CPU/RAM/RDNA 3.5 GPU/ROCm/Vulkan) and print optimal llama.cpp config
    Optimize {
        #[arg(long, default_value_t = 19.2)]
        model_gib: f64,
        #[arg(long)]
        apply: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "agy_local_win=info,tower_http=warn".into()),
        )
        .init();

    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Serve { port: None }) {
        Commands::Serve { port } => {
            let mut cfg = config::AppConfig::load_or_create(cli.data_dir)?;
            if let Some(p) = port {
                cfg.port = p;
            }
            server::serve_forever(Some(cfg), None).await?;
        }
        Commands::Service { action } => match action.as_str() {
            "install" => println!("{}", win_service::install_service()?),
            "uninstall" => println!("{}", win_service::uninstall_service()?),
            "start" => println!("{}", win_service::control_service("start")?),
            "stop" => println!("{}", win_service::control_service("stop")?),
            "status" => println!("{}", win_service::control_service("query")?),
            "run" => win_service::run_windows_service_dispatcher()?,
            other => anyhow::bail!("Unknown service action '{}' (expected install|uninstall|start|stop|status|run)", other),
        },
        Commands::Engine { action, backend } => {
            let cfg = Arc::new(Mutex::new(config::AppConfig::load_or_create(cli.data_dir)?));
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
                other => anyhow::bail!("Unknown engine action '{}'", other),
            }
        }
        Commands::Model { action, repo, file } => {
            let cfg = config::AppConfig::load_or_create(cli.data_dir)?;
            match action.as_str() {
                "presets" => println!("{}", serde_json::to_string_pretty(&models::rdna35_presets())?),
                "list" => println!("{}", serde_json::to_string_pretty(&models::list_local_models(&cfg.models_dir()))?),
                "download" => {
                    let r = repo.ok_or_else(|| anyhow::anyhow!("--repo is required"))?;
                    let f = file.ok_or_else(|| anyhow::anyhow!("--file is required"))?;
                    let dl = models::ModelDownloader::new();
                    let prog = dl.start_download(cfg.models_dir(), r, f, std::env::var("HF_TOKEN").ok()).await?;
                    println!("Started download {}: {}", prog.id, prog.dest_path);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        let list = dl.list().await;
                        if let Some(cur) = list.into_iter().find(|x| x.id == prog.id) {
                            println!("{}: {:.1}% ({})", cur.filename, cur.percent, cur.status);
                            if cur.status != "downloading" {
                                break;
                            }
                        }
                    }
                }
                other => anyhow::bail!("Unknown model action '{}'", other),
            }
        }
        Commands::Optimize { model_gib, apply } => {
            let mut cfg = config::AppConfig::load_or_create(cli.data_dir)?;
            let hw = hardware::HardwareProfile::detect();
            let report = optimizer::recommend_engine_config(&hw, model_gib, &cfg.engine);
            println!("{}", serde_json::to_string_pretty(&report)?);
            if apply {
                cfg.engine = report.recommended;
                cfg.save()?;
                println!("Applied optimized config to {:?}", cfg.data_dir.join("config.json"));
            }
        }
    }
    Ok(())
}
