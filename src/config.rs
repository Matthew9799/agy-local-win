use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub default_workspace: PathBuf,
    pub llama_host: String,
    pub llama_port: u16,
    pub engine: EngineConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EngineConfig {
    /// Preferred GPU backend: "auto", "vulkan", "rocm", or "cpu"
    pub backend: String,
    /// Path to llama-server(.exe); auto-discovered if empty
    pub binary_path: String,
    /// Path to active GGUF model file
    pub model_path: String,
    /// Context window tokens (e.g. 65536 or 131072 for 32GB RDNA 3.5 UMA)
    pub ctx_size: u32,
    /// GPU layer offload (-ngl 999 = full GPU offload)
    pub n_gpu_layers: i32,
    /// Flash Attention ("on" | "off" | "auto")
    pub flash_attn: String,
    /// Disable mmap (--no-mmap) — critical on RDNA 3.5 UMA to prevent throttling
    pub no_mmap: bool,
    /// KV cache K quantization (q8_0 recommended on AMD RDNA 3.5)
    pub cache_type_k: String,
    /// KV cache V quantization (q8_0 avoids AMD flash-attn penalty vs q4_0)
    pub cache_type_v: String,
    /// Prompt processing batch size (-b)
    pub batch_size: u32,
    /// Micro-batch size (-ub)
    pub ubatch_size: u32,
    /// Parallel inference slots (-np)
    pub parallel: u32,
    /// CPU threads for prompt/token prep (-t); 0 = auto
    pub threads: u32,
    /// Enable continuous batching & Jinja chat templates
    pub jinja: bool,
    /// Prefix cache reuse minimum tokens (--cache-reuse)
    pub cache_reuse: u32,
    /// Set ROCBLAS_USE_HIPBLASLT=1 on ROCm/HIP backend
    pub hipblaslt: bool,
    /// Auto-start llama-server when service starts
    pub auto_start: bool,
    /// Idle unload timeout in minutes (0 = never)
    pub idle_unload_minutes: u32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            backend: "auto".to_string(),
            binary_path: String::new(),
            model_path: String::new(),
            ctx_size: 65536,
            n_gpu_layers: 999,
            flash_attn: "on".to_string(),
            no_mmap: true,
            cache_type_k: "q8_0".to_string(),
            cache_type_v: "q8_0".to_string(),
            batch_size: 2048,
            ubatch_size: 512,
            parallel: 1,
            threads: 0,
            jinja: true,
            cache_reuse: 256,
            hipblaslt: true,
            auto_start: true,
            idle_unload_minutes: 0,
        }
    }
}

impl AppConfig {
    pub fn default_data_dir() -> PathBuf {
        if let Ok(p) = std::env::var("AGY_DATA_DIR") {
            if !p.trim().is_empty() {
                return PathBuf::from(p);
            }
        }
        #[cfg(windows)]
        {
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                return PathBuf::from(local).join("AgyLocal");
            }
            return PathBuf::from(r"C:\ProgramData\AgyLocal");
        }
        #[cfg(not(windows))]
        {
            if let Ok(home) = std::env::var("HOME") {
                return PathBuf::from(home).join(".local").join("share").join("agy-local-win");
            }
            PathBuf::from("./data")
        }
    }

    pub fn default_workspace_dir() -> PathBuf {
        if let Ok(ws) = std::env::var("AGY_WORKSPACE") {
            if !ws.trim().is_empty() {
                return PathBuf::from(ws);
            }
        }
        #[cfg(windows)]
        {
            if let Ok(profile) = std::env::var("USERPROFILE") {
                return PathBuf::from(profile);
            }
            return PathBuf::from(r"C:\");
        }
        #[cfg(not(windows))]
        {
            std::env::var("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("."))
        }
    }

    pub fn load_or_create(data_dir: Option<PathBuf>) -> Result<Self> {
        let dir = data_dir.unwrap_or_else(Self::default_data_dir);
        std::fs::create_dir_all(&dir).with_context(|| format!("create data dir {:?}", dir))?;
        std::fs::create_dir_all(dir.join("engines"))?;
        std::fs::create_dir_all(dir.join("models"))?;
        std::fs::create_dir_all(dir.join("logs"))?;

        let cfg_path = dir.join("config.json");
        if cfg_path.exists() {
            let raw = std::fs::read_to_string(&cfg_path)?;
            let mut cfg: AppConfig = serde_json::from_str(&raw).unwrap_or_else(|_| Self::fresh(dir.clone()));
            cfg.data_dir = dir;
            return Ok(cfg);
        }

        let cfg = Self::fresh(dir);
        cfg.save()?;
        Ok(cfg)
    }

    pub fn fresh(data_dir: PathBuf) -> Self {
        Self {
            host: std::env::var("AGY_HOST").unwrap_or_else(|_| "0.0.0.0".to_string()),
            port: std::env::var("AGY_PORT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(8090),
            data_dir,
            default_workspace: Self::default_workspace_dir(),
            llama_host: "127.0.0.1".to_string(),
            llama_port: 8081,
            engine: EngineConfig::default(),
        }
    }

    pub fn save(&self) -> Result<()> {
        let cfg_path = self.data_dir.join("config.json");
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&cfg_path, json)?;
        Ok(())
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("agy_local.db")
    }

    pub fn engines_dir(&self) -> PathBuf {
        self.data_dir.join("engines")
    }

    pub fn models_dir(&self) -> PathBuf {
        self.data_dir.join("models")
    }

    pub fn llama_base_url(&self) -> String {
        format!("http://{}:{}/v1", self.llama_host, self.llama_port)
    }
}

pub fn ensure_within_workspace(path: &Path, workspace: &Path, allow_outside: bool) -> Result<PathBuf> {
    let ws = workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        ws.join(path)
    };
    let resolved = if let Ok(canon) = full.canonicalize() {
        canon
    } else {
        // For non-existent files (e.g. create_file on Windows with 8.3 short paths / \\?\ prefixes),
        // canonicalize the nearest existing ancestor directory and re-append the remaining components.
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut cur = full.as_path();
        while !cur.exists() {
            if let Some(name) = cur.file_name() {
                tail.push(name.to_os_string());
            }
            match cur.parent() {
                Some(p) if p != cur => cur = p,
                _ => break,
            }
        }
        let mut base = cur.canonicalize().unwrap_or_else(|_| cur.to_path_buf());
        for comp in tail.into_iter().rev() {
            base.push(comp);
        }
        base
    };
    if !allow_outside && !resolved.starts_with(&ws) {
        anyhow::bail!("Path {:?} is outside active workspace {:?}", resolved, ws);
    }
    Ok(resolved)
}
