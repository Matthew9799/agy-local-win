use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn default_host() -> String {
    "127.0.0.1".to_string()
}
fn default_port() -> u16 {
    8090
}
fn default_llama_host() -> String {
    "127.0.0.1".to_string()
}
fn default_llama_port() -> u16 {
    8081
}
fn default_true() -> bool {
    true
}
fn default_backend() -> String {
    "auto".to_string()
}
fn default_ctx_size() -> u32 {
    65536
}
fn default_ngl() -> i32 {
    999
}
fn default_flash_attn() -> String {
    "on".to_string()
}
fn default_cache_k() -> String {
    "q8_0".to_string()
}
fn default_cache_v() -> String {
    "q8_0".to_string()
}
fn default_batch_size() -> u32 {
    2048
}
fn default_ubatch_size() -> u32 {
    512
}
fn default_parallel() -> u32 {
    1
}
fn default_cache_reuse() -> u32 {
    256
}
fn default_idle_unload_minutes() -> u32 {
    30
}
fn default_cache_ram_mib() -> i64 {
    4096
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub data_dir: PathBuf,
    pub default_workspace: PathBuf,
    #[serde(default = "default_llama_host")]
    pub llama_host: String,
    #[serde(default = "default_llama_port")]
    pub llama_port: u16,
    #[serde(default = "default_true")]
    pub desktop_window: bool,
    #[serde(default = "default_true")]
    pub auto_resume: bool,
    #[serde(default)]
    pub engine: EngineConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self::fresh(Self::default_data_dir())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EngineConfig {
    /// Preferred GPU backend: "auto", "vulkan", "rocm", or "cpu"
    #[serde(default = "default_backend")]
    pub backend: String,
    /// GPU device selection pinned via GGML_VK_VISIBLE_DEVICES /
    /// HIP_VISIBLE_DEVICES env vars (empty = all devices). On iGPU/dGPU
    /// machines set this to only the GPU you need so llama-server never
    /// spreads layers across adapters it should not touch.
    #[serde(default)]
    pub device: String,
    /// Path to llama-server(.exe); auto-discovered inside <data_dir>/engines if empty
    pub binary_path: String,
    /// Path to ROCm / HIP runtime DLL dependency folder inside <data_dir>/engines/rocm-deps
    pub rocm_deps_dir: String,
    /// Path to active GGUF model file
    pub model_path: String,
    /// Context window tokens (e.g. 65536 or 131072 for 32GB RDNA 3.5 UMA)
    #[serde(default = "default_ctx_size")]
    pub ctx_size: u32,
    /// GPU layer offload (-ngl 999 = full GPU offload)
    #[serde(default = "default_ngl")]
    pub n_gpu_layers: i32,
    /// Flash Attention ("on" | "off" | "auto")
    #[serde(default = "default_flash_attn")]
    pub flash_attn: String,
    /// Disable mmap (--no-mmap) — critical on RDNA 3.5 UMA to prevent throttling
    #[serde(default = "default_true")]
    pub no_mmap: bool,
    /// KV cache K quantization (q8_0 recommended on AMD RDNA 3.5)
    #[serde(default = "default_cache_k")]
    pub cache_type_k: String,
    /// KV cache V quantization (q8_0 avoids AMD flash-attn penalty vs q4_0)
    #[serde(default = "default_cache_v")]
    pub cache_type_v: String,
    /// Prompt processing batch size (-b)
    #[serde(default = "default_batch_size")]
    pub batch_size: u32,
    /// Micro-batch size (-ub)
    #[serde(default = "default_ubatch_size")]
    pub ubatch_size: u32,
    /// Parallel inference slots (-np)
    #[serde(default = "default_parallel")]
    pub parallel: u32,
    /// CPU threads for prompt/token prep (-t); 0 = auto
    pub threads: u32,
    /// Enable continuous batching & Jinja chat templates
    #[serde(default = "default_true")]
    pub jinja: bool,
    /// Prefix cache reuse minimum tokens (--cache-reuse)
    #[serde(default = "default_cache_reuse")]
    pub cache_reuse: u32,
    /// Set ROCBLAS_USE_HIPBLASLT=1 on ROCm/HIP backend
    #[serde(default = "default_true")]
    pub hipblaslt: bool,
    /// Start llama-server immediately on app launch (false = lazy load on first chat)
    pub auto_start: bool,
    /// Lazy-load llama-server automatically when the first chat message arrives
    #[serde(default = "default_true")]
    pub lazy_load: bool,
    /// Idle unload timeout in minutes after last activity (default 30, 0 = never)
    #[serde(default = "default_idle_unload_minutes")]
    pub idle_unload_minutes: u32,
    /// v2.6.0: llama.cpp slot-caching / golden-prefill feature toggles and the
    /// host-RAM prompt-cache budget (`--cram`, MiB). These drive the managed
    /// llama-server launch args and the golden-prefill bake/restore loop (see
    /// crate::llama_slots). Defaults preserve the instant-startup experience;
    /// low-spec boxes can disable them to skip all slot save/restore traffic.
    #[serde(default = "default_true")]
    pub slot_caching: bool,
    #[serde(default = "default_true")]
    pub golden_prefill: bool,
    /// v2.7.0: block chat submission until the golden prefill is baked/restored
    /// (default ON). With it OFF the first message pays the full static prefix
    /// prefill again; with it ON the UI shows a progress banner while the
    /// bake/restore runs once per boot (or after a stale-hash re-bake).
    #[serde(default = "default_true")]
    pub golden_blocking: bool,
    #[serde(default = "default_cache_ram_mib")]
    pub cache_ram_mib: i64,
    /// Optional extra CLI flags appended verbatim to llama-server
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Optional environment overrides injected into llama-server process
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            backend: default_backend(),
            device: String::new(),
            binary_path: String::new(),
            rocm_deps_dir: String::new(),
            model_path: String::new(),
            ctx_size: default_ctx_size(),
            n_gpu_layers: default_ngl(),
            flash_attn: default_flash_attn(),
            no_mmap: true,
            cache_type_k: default_cache_k(),
            cache_type_v: default_cache_v(),
            batch_size: default_batch_size(),
            ubatch_size: default_ubatch_size(),
            parallel: default_parallel(),
            threads: 0,
            jinja: true,
            cache_reuse: default_cache_reuse(),
            hipblaslt: true,
            auto_start: false,
            lazy_load: true,
            idle_unload_minutes: default_idle_unload_minutes(),
            slot_caching: true,
            golden_prefill: true,
            golden_blocking: true,
            cache_ram_mib: default_cache_ram_mib(),
            extra_args: Vec::new(),
            env: BTreeMap::new(),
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
        // Portable mode detection: if `<exe_dir>/portable.flag` or `<exe_dir>/data/config.json` exists,
        // keep everything self-contained beside the executable.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                if dir.join("portable.flag").is_file() || dir.join("data").join("config.json").is_file() {
                    return dir.join("data");
                }
            }
        }
        #[cfg(windows)]
        {
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                return PathBuf::from(local).join("AgyLocal");
            }
            PathBuf::from(r"C:\ProgramData\AgyLocal")
        }
        #[cfg(not(windows))]
        {
            if let Ok(home) = std::env::var("HOME") {
                return PathBuf::from(home).join(".local").join("share").join("agy-local-win");
            }
            PathBuf::from("./data")
        }
    }

    pub fn portable_data_dir() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("data")))
            .unwrap_or_else(|| PathBuf::from("./data"))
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
            PathBuf::from(r"C:\")
        }
        #[cfg(not(windows))]
        {
            std::env::var("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("."))
        }
    }

    pub fn ensure_subdirs(dir: &Path) -> Result<()> {
        for sub in [
            "engines",
            "engines/rocm-deps",
            "models",
            "downloads",
            "logs",
            "uploads",
            "shared",
            "artifacts",
            "shared_skills",
            "sdk_sessions",
        ] {
            std::fs::create_dir_all(dir.join(sub))
                .with_context(|| format!("create subdir {}/{}", dir.display(), sub))?;
        }
        Ok(())
    }

    pub fn load_or_create(data_dir: Option<PathBuf>) -> Result<Self> {
        let dir = data_dir.unwrap_or_else(Self::default_data_dir);
        std::fs::create_dir_all(&dir).with_context(|| format!("create data dir {:?}", dir))?;
        Self::ensure_subdirs(&dir)?;

        let cfg_path = dir.join("config.json");
        if cfg_path.exists() {
            let raw = std::fs::read_to_string(&cfg_path)?;
            let clean = raw.trim_start_matches('\u{FEFF}');
            let mut cfg: AppConfig = serde_json::from_str(clean).unwrap_or_else(|_| Self::fresh(dir.clone()));
            cfg.data_dir = dir.clone();
            if cfg.engine.rocm_deps_dir.trim().is_empty() {
                cfg.engine.rocm_deps_dir = dir.join("engines").join("rocm-deps").to_string_lossy().to_string();
            }
            return Ok(cfg);
        }

        let cfg = Self::fresh(dir);
        cfg.save()?;
        Ok(cfg)
    }

    pub fn fresh(data_dir: PathBuf) -> Self {
        let rocm_deps = data_dir.join("engines").join("rocm-deps").to_string_lossy().to_string();
        let engine = EngineConfig {
            rocm_deps_dir: rocm_deps,
            ..EngineConfig::default()
        };
        Self {
            host: std::env::var("AGY_HOST").unwrap_or_else(|_| default_host()),
            port: std::env::var("AGY_PORT")
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|p| (1..=65535).contains(p))
                .unwrap_or(default_port()),
            data_dir,
            default_workspace: Self::default_workspace_dir(),
            llama_host: default_llama_host(),
            llama_port: default_llama_port(),
            desktop_window: true,
            auto_resume: true,
            engine,
        }
    }

    /// Re-read `config.json` from disk if modified externally, keeping `data_dir`.
    pub fn reload_from_disk(&mut self) -> Result<bool> {
        let cfg_path = self.data_dir.join("config.json");
        if !cfg_path.exists() {
            return Ok(false);
        }
        let raw = std::fs::read_to_string(&cfg_path)?;
        let clean = raw.trim_start_matches('\u{FEFF}');
        let mut next: AppConfig = serde_json::from_str(clean)?;
        next.data_dir = self.data_dir.clone();
        if next.engine.rocm_deps_dir.trim().is_empty() {
            next.engine.rocm_deps_dir = self.rocm_deps_dir().to_string_lossy().to_string();
        }
        let changed = next.engine != self.engine || next.llama_host != self.llama_host || next.llama_port != self.llama_port;
        *self = next;
        Ok(changed)
    }

    pub fn save(&self) -> Result<()> {
        Self::ensure_subdirs(&self.data_dir)?;
        let cfg_path = self.data_dir.join("config.json");
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&cfg_path, json)?;
        Ok(())
    }

    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join("config.json")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("agy_local.db")
    }

    pub fn engines_dir(&self) -> PathBuf {
        self.data_dir.join("engines")
    }

    pub fn rocm_deps_dir(&self) -> PathBuf {
        if !self.engine.rocm_deps_dir.trim().is_empty() {
            return PathBuf::from(&self.engine.rocm_deps_dir);
        }
        self.engines_dir().join("rocm-deps")
    }

    pub fn models_dir(&self) -> PathBuf {
        self.data_dir.join("models")
    }

    pub fn downloads_dir(&self) -> PathBuf {
        self.data_dir.join("downloads")
    }

    pub fn uploads_dir(&self) -> PathBuf {
        self.data_dir.join("uploads")
    }

    pub fn shared_dir(&self) -> PathBuf {
        for key in ["AGY_SHARED_DIR", "AGY_WEB_SHARED_DIR"] {
            if let Ok(raw) = std::env::var(key) {
                let t = raw.trim();
                if !t.is_empty() {
                    let p = PathBuf::from(t);
                    let _ = std::fs::create_dir_all(&p);
                    return p;
                }
            }
        }
        let p = self.data_dir.join("shared");
        let _ = std::fs::create_dir_all(&p);
        p
    }

    pub fn share_max_bytes() -> usize {
        std::env::var("AGY_SHARE_MAX_BYTES")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(32 * 1024 * 1024)
            .clamp(1024, 100 * 1024 * 1024)
    }

    pub fn shared_max_age_secs() -> u64 {
        let days = std::env::var("AGY_SHARED_MAX_AGE_DAYS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(30)
            .clamp(1, 365);
        days * 24 * 3600
    }

    pub fn artifacts_dir(&self) -> PathBuf {
        self.data_dir.join("artifacts")
    }

    pub fn shared_skills_dir(&self) -> PathBuf {
        self.data_dir.join("shared_skills")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn llama_base_url(&self) -> String {
        format!("http://{}:{}/v1", self.llama_host, self.llama_port)
    }
}

pub fn ensure_within_workspace(path: &Path, workspace: &Path, allow_outside: bool) -> Result<PathBuf> {
    let ws = crate::tools::canonicalize_partial_strict(workspace)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        ws.join(path)
    };
    let resolved = crate::tools::canonicalize_partial_strict(&full)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if !allow_outside && !crate::tools::path_starts_with_root(&resolved, &ws) {
        anyhow::bail!("Path {:?} is outside active workspace {:?}", resolved, ws);
    }
    Ok(resolved)
}
