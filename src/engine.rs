use crate::config::{AppConfig, EngineConfig};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    pub installed: bool,
    pub binary_path: String,
    pub running: bool,
    pub healthy: bool,
    pub backend: String,
    pub model_path: String,
    pub model_name: String,
    pub base_url: String,
    pub ctx_size: u32,
    pub pid: Option<u32>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseAssetInfo {
    pub tag: String,
    pub asset_name: String,
    pub download_url: String,
    pub size_bytes: u64,
    pub backend: String,
}

pub struct EngineManager {
    pub cfg: Arc<Mutex<AppConfig>>,
    child: Arc<Mutex<Option<Child>>>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl EngineManager {
    pub fn new(cfg: Arc<Mutex<AppConfig>>) -> Self {
        Self {
            cfg,
            child: Arc::new(Mutex::new(None)),
            last_error: Arc::new(Mutex::new(None)),
        }
    }

    /// Locate an installed `llama-server` binary (configured path, data_dir/engines, or PATH).
    pub fn discover_binary(cfg: &AppConfig) -> Option<PathBuf> {
        if !cfg.engine.binary_path.trim().is_empty() {
            let p = PathBuf::from(&cfg.engine.binary_path);
            if p.is_file() {
                return Some(p);
            }
        }
        let exe_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
        let eng_dir = cfg.engines_dir();
        if eng_dir.exists() {
            for entry in walkdir::WalkDir::new(&eng_dir).max_depth(4).into_iter().flatten() {
                if entry.file_type().is_file() && entry.file_name() == exe_name {
                    return Some(entry.into_path());
                }
            }
        }
        if let Ok(path_var) = std::env::var("PATH") {
            let sep = if cfg!(windows) { ';' } else { ':' };
            for dir in path_var.split(sep) {
                let candidate = Path::new(dir).join(exe_name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// Build exact CLI arguments for `llama-server` tuned for RDNA 3.5 / Vulkan / ROCm.
    pub fn build_server_args(ec: &EngineConfig, host: &str, port: u16) -> Vec<String> {
        let mut args = vec![
            "--model".to_string(),
            ec.model_path.clone(),
            "--host".to_string(),
            host.to_string(),
            "--port".to_string(),
            port.to_string(),
            "--ctx-size".to_string(),
            ec.ctx_size.to_string(),
            "--n-gpu-layers".to_string(),
            ec.n_gpu_layers.to_string(),
            "--batch-size".to_string(),
            ec.batch_size.to_string(),
            "--ubatch-size".to_string(),
            ec.ubatch_size.to_string(),
            "--parallel".to_string(),
            ec.parallel.max(1).to_string(),
            "--cache-type-k".to_string(),
            ec.cache_type_k.clone(),
            "--cache-type-v".to_string(),
            ec.cache_type_v.clone(),
            "--flash-attn".to_string(),
            ec.flash_attn.clone(),
            "--cache-reuse".to_string(),
            ec.cache_reuse.to_string(),
            "--cont-batching".to_string(),
            "--metrics".to_string(),
            "--slots".to_string(),
        ];
        if ec.no_mmap {
            args.push("--no-mmap".to_string());
        }
        if ec.jinja {
            args.push("--jinja".to_string());
        }
        if ec.threads > 0 {
            args.push("--threads".to_string());
            args.push(ec.threads.to_string());
        }
        args
    }

    /// Query GitHub Releases for `ggml-org/llama.cpp` and select the best Windows
    /// binary archive for the target backend (`vulkan` or `rocm`).
    pub async fn fetch_latest_release(backend: &str) -> Result<ReleaseAssetInfo> {
        let client = reqwest::Client::builder()
            .user_agent("agy-local-win/1.0")
            .build()?;
        let resp: serde_json::Value = client
            .get("https://api.github.com/repos/ggml-org/llama.cpp/releases/latest")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let tag = resp["tag_name"].as_str().unwrap_or("latest").to_string();
        let assets = resp["assets"].as_array().cloned().unwrap_or_default();

        let preferred_patterns: Vec<&str> = match backend {
            "rocm" | "hip" => vec!["bin-win-hip-radeon-x64.zip", "bin-win-rocm", "bin-win-vulkan-x64.zip"],
            "cpu" => vec!["bin-win-avx2-x64.zip", "bin-win-vulkan-x64.zip"],
            _ => vec!["bin-win-vulkan-x64.zip", "bin-win-hip-radeon-x64.zip"],
        };

        for pat in preferred_patterns {
            if let Some(a) = assets.iter().find(|a| {
                let name = a["name"].as_str().unwrap_or("").to_lowercase();
                name.contains(pat) && name.ends_with(".zip")
            }) {
                return Ok(ReleaseAssetInfo {
                    tag,
                    asset_name: a["name"].as_str().unwrap_or("").to_string(),
                    download_url: a["browser_download_url"].as_str().unwrap_or("").to_string(),
                    size_bytes: a["size"].as_u64().unwrap_or(0),
                    backend: backend.to_string(),
                });
            }
        }
        anyhow::bail!("No matching Windows llama.cpp release asset found for backend '{}'", backend)
    }

    /// Download and extract the latest `llama.cpp` binary bundle into `<data_dir>/engines/<tag>-<backend>`.
    pub async fn install_latest(&self, backend: &str) -> Result<PathBuf> {
        let info = Self::fetch_latest_release(backend).await?;
        let dest_root = {
            let cfg = self.cfg.lock().await;
            cfg.engines_dir().join(format!("{}-{}", info.tag, backend))
        };
        std::fs::create_dir_all(&dest_root)?;
        let zip_path = dest_root.join(&info.asset_name);

        let client = reqwest::Client::builder()
            .user_agent("agy-local-win/1.0")
            .build()?;
        let mut stream = client
            .get(&info.download_url)
            .send()
            .await?
            .error_for_status()?
            .bytes_stream();

        let mut file = tokio::fs::File::create(&zip_path).await?;
        while let Some(chunk) = stream.next().await {
            let data = chunk?;
            tokio::io::AsyncWriteExt::write_all(&mut file, &data).await?;
        }
        drop(file);

        // Extract zip archive safely (zip-slip protected)
        let zip_file = std::fs::File::open(&zip_path)?;
        let mut archive = zip::ZipArchive::new(zip_file)?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            let Some(enclosed) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
                continue;
            };
            let out_path = dest_root.join(enclosed);
            if entry.is_dir() {
                std::fs::create_dir_all(&out_path)?;
            } else {
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut out_f = std::fs::File::create(&out_path)?;
                std::io::copy(&mut entry, &mut out_f)?;
            }
        }
        let _ = std::fs::remove_file(&zip_path);

        let exe_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
        let found = walkdir::WalkDir::new(&dest_root)
            .into_iter()
            .flatten()
            .find(|e| e.file_type().is_file() && e.file_name() == exe_name)
            .map(|e| e.into_path())
            .context("llama-server binary not found inside downloaded release zip")?;

        {
            let mut cfg = self.cfg.lock().await;
            cfg.engine.binary_path = found.to_string_lossy().to_string();
            cfg.engine.backend = backend.to_string();
            let _ = cfg.save();
        }
        Ok(found)
    }

    /// Start the managed `llama-server` child process.
    pub async fn start(&self) -> Result<()> {
        let mut guard = self.child.lock().await;
        if let Some(ref mut ch) = *guard {
            if ch.try_wait()?.is_none() {
                return Ok(());
            }
        }

        let cfg = self.cfg.lock().await.clone();
        let bin = Self::discover_binary(&cfg)
            .context("llama-server is not installed. Run Engine Install first.")?;
        if cfg.engine.model_path.trim().is_empty() || !Path::new(&cfg.engine.model_path).is_file() {
            anyhow::bail!("No valid GGUF model selected. Download or select a model first.");
        }

        let args = Self::build_server_args(&cfg.engine, &cfg.llama_host, cfg.llama_port);
        let log_path = cfg.data_dir.join("logs").join("llama-server.log");
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let log_err = log_file.try_clone()?;

        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .kill_on_drop(true);

        if cfg.engine.backend == "rocm" && cfg.engine.hipblaslt {
            cmd.env("ROCBLAS_USE_HIPBLASLT", "1");
        }

        match cmd.spawn() {
            Ok(child) => {
                *guard = Some(child);
                *self.last_error.lock().await = None;
                Ok(())
            }
            Err(e) => {
                *self.last_error.lock().await = Some(e.to_string());
                Err(e.into())
            }
        }
    }

    pub async fn stop(&self) -> Result<()> {
        let mut guard = self.child.lock().await;
        if let Some(mut ch) = guard.take() {
            let _ = ch.kill().await;
            let _ = ch.wait().await;
        }
        Ok(())
    }

    pub async fn status(&self) -> EngineStatus {
        let cfg = self.cfg.lock().await.clone();
        let bin = Self::discover_binary(&cfg);
        let mut pid = None;
        let mut running = false;
        {
            let mut guard = self.child.lock().await;
            if let Some(ref mut ch) = *guard {
                if ch.try_wait().ok().flatten().is_none() {
                    running = true;
                    pid = ch.id();
                }
            }
        }

        let health_url = format!("http://{}:{}/health", cfg.llama_host, cfg.llama_port);
        let healthy = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(800))
            .build()
            .ok()
            .map(|c| c)
            .is_some()
            && matches!(
                reqwest::Client::builder()
                    .timeout(std::time::Duration::from_millis(800))
                    .build()
                    .unwrap()
                    .get(&health_url)
                    .send()
                    .await,
                Ok(r) if r.status().is_success()
            );

        let model_name = Path::new(&cfg.engine.model_path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();

        EngineStatus {
            installed: bin.is_some(),
            binary_path: bin.map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
            running: running || healthy,
            healthy,
            backend: cfg.engine.backend.clone(),
            model_path: cfg.engine.model_path.clone(),
            model_name,
            base_url: cfg.llama_base_url(),
            ctx_size: cfg.engine.ctx_size,
            pid,
            last_error: self.last_error.lock().await.clone(),
        }
    }
}
