use crate::config::{AppConfig, EngineConfig};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    pub installed: bool,
    pub binary_path: String,
    pub rocm_deps_dir: String,
    pub rocm_deps_present: bool,
    pub running: bool,
    pub healthy: bool,
    pub loading: bool,
    pub backend: String,
    pub device: String,
    pub model_path: String,
    pub model_name: String,
    pub base_url: String,
    pub ctx_size: u32,
    pub pid: Option<u32>,
    pub last_error: Option<String>,
    pub lazy_load: bool,
    pub idle_unload_minutes: u32,
    pub idle_seconds: u64,
    pub config_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseAssetInfo {
    pub tag: String,
    pub asset_name: String,
    pub download_url: String,
    pub size_bytes: u64,
    pub backend: String,
    pub extra_assets: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReasoningCapabilities {
    pub reasoning_levels: Vec<String>,
    pub default_reasoning_level: String,
    pub native_reasoning_effort: bool,
}

/// Convert a model path or OpenAI model ID (POSIX `/` or Windows `\`) into a clean display name.
pub fn clean_model_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    if base.len() > 5
        && base
            .get(base.len() - 5..)
            .map(|s| s.eq_ignore_ascii_case(".gguf"))
            .unwrap_or(false)
    {
        base[..base.len() - 5].to_string()
    } else {
        base.to_string()
    }
}

pub struct EngineManager {
    pub cfg: Arc<Mutex<AppConfig>>,
    child: Arc<Mutex<Option<Child>>>,
    last_error: Arc<Mutex<Option<String>>>,
    load_lock: Arc<Mutex<()>>,
    is_loading: Arc<Mutex<bool>>,
    last_activity_epoch: Arc<AtomicU64>,
    #[cfg(windows)]
    win_job: Arc<std::sync::Mutex<Option<isize>>>,
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(windows)]
fn create_kill_on_close_job() -> Option<isize> {
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job == 0 {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            return None;
        }
        Some(job)
    }
}

#[cfg(windows)]
fn assign_child_to_job(job: isize, raw_handle: isize) {
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    unsafe {
        let _ = AssignProcessToJobObject(job, raw_handle);
    }
}

#[cfg(windows)]
fn taskkill_pid_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

impl EngineManager {
    pub fn new(cfg: Arc<Mutex<AppConfig>>) -> Self {
        Self {
            cfg,
            child: Arc::new(Mutex::new(None)),
            last_error: Arc::new(Mutex::new(None)),
            load_lock: Arc::new(Mutex::new(())),
            is_loading: Arc::new(Mutex::new(false)),
            last_activity_epoch: Arc::new(AtomicU64::new(now_epoch())),
            #[cfg(windows)]
            win_job: Arc::new(std::sync::Mutex::new(create_kill_on_close_job())),
        }
    }

    pub fn touch_activity(&self) {
        self.last_activity_epoch.store(now_epoch(), Ordering::Relaxed);
    }

    pub fn idle_seconds(&self) -> u64 {
        let last = self.last_activity_epoch.load(Ordering::Relaxed);
        now_epoch().saturating_sub(last)
    }

    /// Locate an installed `llama-server` binary (configured path, `<data_dir>/engines`, or PATH).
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
            for entry in walkdir::WalkDir::new(&eng_dir).max_depth(5).into_iter().flatten() {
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

    /// Query the installed `llama-server --list-devices` output and parse the real,
    /// backend-valid `--device` identifiers (Vulkan: "0,AMD Radeon ..." entries;
    /// ROCm/HIP: "HIP0,AMD Radeon ..." entries). Windows positional adapter indexes
    /// are NOT valid device names — this is the only source the UI should offer.
    pub async fn list_devices(&self) -> Result<Vec<String>> {
        let cfg = self.cfg.lock().await.clone();
        let bin = Self::discover_binary(&cfg)
            .context("llama-server is not installed; run Engine Install first")?;

        let mut cmd = Command::new(&bin);
        cmd.arg("--list-devices").kill_on_drop(true);

        // Same environment the supervised server runs with: dependency DLL dirs + backend env.
        let dep_dirs = Self::collect_dependency_dirs(&cfg, &bin);
        if !dep_dirs.is_empty() {
            let sep = if cfg!(windows) { ";" } else { ":" };
            let prefix: Vec<String> = dep_dirs.iter().map(|p| p.to_string_lossy().to_string()).collect();
            let cur_path = std::env::var("PATH").unwrap_or_default();
            let new_path = if cur_path.is_empty() {
                prefix.join(sep)
            } else {
                format!("{}{}{}", prefix.join(sep), sep, cur_path)
            };
            cmd.env("PATH", new_path);
        }
        if cfg.engine.backend == "rocm" && cfg.engine.hipblaslt {
            cmd.env("ROCBLAS_USE_HIPBLASLT", "1");
        }
        for (k, v) in &cfg.engine.env {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let out = tokio::time::timeout(Duration::from_secs(20), cmd.output())
            .await
            .context("llama-server --list-devices timed out")?
            .context("failed to run llama-server --list-devices")?;
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let mut devices: Vec<String> = Vec::new();
        for line in text.lines() {
            let t = line.trim();
            if t.is_empty()
                || t.to_ascii_lowercase().starts_with("available devices")
                || t.starts_with('-')
            {
                continue;
            }
            // Entries look like "0,AMD Radeon RX 7900 XTX (gfx1100) Vulkan" or "HIP0,...".
            let dev_id = t.split(',').next().unwrap_or("").trim().to_string();
            if dev_id.is_empty() {
                continue;
            }
            if !devices.contains(&dev_id) {
                devices.push(t.to_string());
            }
        }
        if devices.is_empty() {
            anyhow::bail!("llama-server --list-devices returned no devices");
        }
        Ok(devices)
    }

    /// Collect dependency DLL/shared library directories (ROCm/HIP, bin dir, Windows ROCm SDK).
    pub fn collect_dependency_dirs(cfg: &AppConfig, bin_path: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(p) = bin_path.parent() {
            dirs.push(p.to_path_buf());
        }
        let rocm_deps = cfg.rocm_deps_dir();
        if rocm_deps.is_dir() {
            dirs.push(rocm_deps);
        }
        if cfg!(windows) {
            if let Ok(hip_path) = std::env::var("HIP_PATH") {
                let b = PathBuf::from(hip_path).join("bin");
                if b.is_dir() {
                    dirs.push(b);
                }
            }
            let amd_rocm = Path::new(r"C:\Program Files\AMD\ROCm");
            if let Ok(rd) = std::fs::read_dir(amd_rocm) {
                for entry in rd.flatten() {
                    let b = entry.path().join("bin");
                    if b.is_dir() {
                        dirs.push(b);
                    }
                }
            }
        }
        dirs
    }

    pub fn has_rocm_deps(cfg: &AppConfig) -> bool {
        let dir = cfg.rocm_deps_dir();
        if !dir.is_dir() {
            return false;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return false;
        };
        rd.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            name.contains("amdhip") || name.contains("rocblas") || name.contains("hipblas") || name.ends_with(".dll") || name.ends_with(".so")
        })
    }

    /// Build exact CLI arguments for `llama-server` tuned for RDNA 3.5 / Vulkan / ROCm.
    pub fn build_server_args(ec: &EngineConfig, host: &str, port: u16) -> Vec<String> {
        let (args, _envs) = Self::build_server_args_with_env(ec, host, port);
        args
    }

    /// Like [`Self::build_server_args`] but also returns the environment
    /// variables the server must be launched with (GPU device pinning via
    /// GGML_VK_VISIBLE_DEVICES / HIP_VISIBLE_DEVICES).
    pub fn build_server_args_with_env(ec: &EngineConfig, host: &str, port: u16) -> (Vec<String>, Vec<(String, String)>) {
        Self::build_server_args_with_env_full(ec, host, port, None, None)
    }

    /// Full argument builder. `slot_save_path` enables the slot-persistence
    /// surface (`--slot-save-path`, required for `/slots/{id}?action=save|restore`
    /// golden prefill + conversation snapshots); `cram_mib` sets the host-RAM
    /// prompt cache (`--cram`, upstream PR #16391) that keeps evicted slot KV
    /// in RAM so switching chats hot-swaps instead of re-prefilling. Both are
    /// optional so existing callers keep their exact argv.
    pub fn build_server_args_with_env_full(
        ec: &EngineConfig,
        host: &str,
        port: u16,
        slot_save_path: Option<&Path>,
        cram_mib: Option<i64>,
    ) -> (Vec<String>, Vec<(String, String)>) {
        let mut envs: Vec<(String, String)> = Vec::new();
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
        // GPU selection on iGPU/dGPU machines is done via environment visibility
        // (GGML_VK_VISIBLE_DEVICES / HIP_VISIBLE_DEVICES), NOT --device: --device
        // expects backend device names that vary by build and rejects Windows
        // positional indexes. An empty selection means "all devices" (legacy).
        let dev = ec.device.trim();
        if !dev.is_empty() {
            let first = dev.split(',').map(str::trim).find(|p| !p.is_empty());
            if let Some(id) = first {
                envs.push(("GGML_VK_VISIBLE_DEVICES".to_string(), id.to_string()));
                envs.push(("HIP_VISIBLE_DEVICES".to_string(), id.to_string()));
            }
        }
        let has_alias = ec.extra_args.iter().any(|a| a == "--alias" || a == "-a");
        if !has_alias {
            let clean_alias = clean_model_display_name(&ec.model_path);
            if !clean_alias.is_empty() {
                args.push("--alias".to_string());
                args.push(clean_alias);
            }
        }
        let has_load_mode = ec.extra_args.iter().any(|a| a == "--load-mode" || a == "-lm");
        if ec.no_mmap && !has_load_mode {
            args.push("--load-mode".to_string());
            args.push("none".to_string());
        }
        if ec.jinja {
            args.push("--jinja".to_string());
        }
        if ec.threads > 0 {
            args.push("--threads".to_string());
            args.push(ec.threads.to_string());
        }
        for extra in &ec.extra_args {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                args.push(trimmed.to_string());
            }
        }
        // v2.6.0: slot persistence + host-RAM prompt cache, appended AFTER
        // extra_args (llama-server takes the last occurrence of a flag, so an
        // explicit user value in extra_args wins — the intended escape hatch).
        if let Some(p) = slot_save_path {
            if !p.as_os_str().is_empty() {
                args.push("--slot-save-path".to_string());
                args.push(p.to_string_lossy().to_string());
            }
        }
        if let Some(mib) = cram_mib {
            // 0 disables the RAM cache; i64::MIN is the sentinel for "omit".
            // Use the canonical `--cache-ram` spelling: `--cram` is listed as an
            // alias in --help but the arg parser REJECTS it ("invalid argument:
            // --cram") on current builds, which kills the server on launch.
            if mib != i64::MIN {
                args.push("--cache-ram".to_string());
                args.push(mib.to_string());
            }
        }
        (args, envs)
    }

    /// Select the best release asset from a single GitHub release object cleanly.
    pub fn select_best_release_asset(
        release: &serde_json::Value,
        backend: &str,
        is_windows: bool,
        is_arm64: bool,
    ) -> Option<ReleaseAssetInfo> {
        let tag = release["tag_name"].as_str().unwrap_or("latest").to_string();
        let assets = release["assets"].as_array()?;
        if assets.is_empty() {
            return None;
        }
        let arch = if is_arm64 { "arm64" } else { "x64" };
        let b_low = backend.trim().to_lowercase();

        let preferred_patterns: Vec<String> = if is_windows {
            match b_low.as_str() {
                "rocm" | "hip" => vec![
                    format!("bin-win-rocm-10.0-{}", arch),
                    "bin-win-rocm".to_string(),
                    format!("bin-win-hip-radeon-{}", arch),
                    "bin-win-hip".to_string(),
                    format!("bin-win-vulkan-{}", arch),
                    format!("bin-win-cpu-{}", arch),
                ],
                "cuda" | "nvidia" => vec![
                    format!("bin-win-cuda-12.4-{}", arch),
                    format!("bin-win-cuda-13.5-{}", arch),
                    "bin-win-cuda".to_string(),
                    format!("bin-win-vulkan-{}", arch),
                ],
                "cpu" => vec![
                    format!("bin-win-cpu-{}", arch),
                    "bin-win-cpu".to_string(),
                    format!("bin-win-avx2-{}", arch),
                    format!("bin-win-noavx-{}", arch),
                    format!("bin-win-avx-{}", arch),
                    format!("bin-win-vulkan-{}", arch),
                ],
                _ => vec![
                    format!("bin-win-vulkan-{}", arch),
                    "bin-win-rocm".to_string(),
                    format!("bin-win-hip-radeon-{}", arch),
                    format!("bin-win-cpu-{}", arch),
                ],
            }
        } else {
            match b_low.as_str() {
                "rocm" | "hip" => vec![
                    "bin-ubuntu-rocm".to_string(),
                    format!("bin-ubuntu-vulkan-{}", arch),
                    format!("bin-ubuntu-{}", arch),
                ],
                "vulkan" => vec![
                    format!("bin-ubuntu-vulkan-{}", arch),
                    format!("bin-ubuntu-{}", arch),
                    "ubuntu-vulkan".to_string(),
                ],
                _ => vec![
                    format!("bin-ubuntu-vulkan-{}", arch),
                    format!("bin-ubuntu-{}", arch),
                    "ubuntu-cpu".to_string(),
                ],
            }
        };

        let is_archive = |name: &str| name.ends_with(".zip") || name.ends_with(".tar.gz");
        let is_runtime_helper = |low: &str| low.starts_with("cudart-");

        let mut extra_assets = Vec::new();
        for a in assets {
            let low = a["name"].as_str().unwrap_or("").to_lowercase();
            let wants_cuda_rt = b_low == "cuda" || b_low == "nvidia";
            let wants_rocm_rt = b_low == "rocm" || b_low == "hip";
            if is_windows
                && is_archive(&low)
                && ((wants_cuda_rt && low.starts_with("cudart-") && low.contains(arch))
                    || (wants_rocm_rt
                        && (low.contains("hip") || low.contains("rocm") || low.contains("runtime"))
                        && low.contains("win")
                        && low.contains(arch)))
            {
                if let Some(u) = a["browser_download_url"].as_str() {
                    extra_assets.push(u.to_string());
                }
            }
        }

        // 1. Exact ordered backend patterns
        for pat in &preferred_patterns {
            if let Some(a) = assets.iter().find(|a| {
                let low = a["name"].as_str().unwrap_or("").to_lowercase();
                low.contains(pat.as_str()) && is_archive(&low) && !is_runtime_helper(&low)
            }) {
                let primary_url = a["browser_download_url"].as_str().unwrap_or("").to_string();
                extra_assets.retain(|u| u != &primary_url);
                return Some(ReleaseAssetInfo {
                    tag,
                    asset_name: a["name"].as_str().unwrap_or("").to_string(),
                    download_url: primary_url,
                    size_bytes: a["size"].as_u64().unwrap_or(0),
                    backend: backend.to_string(),
                    extra_assets,
                });
            }
        }

        // 2. Universal fallback: any binary archive for the host OS & arch
        let os_marker = if is_windows { "bin-win-" } else { "bin-ubuntu-" };
        if let Some(a) = assets.iter().find(|a| {
            let low = a["name"].as_str().unwrap_or("").to_lowercase();
            low.contains(os_marker) && low.contains(arch) && is_archive(&low) && !is_runtime_helper(&low)
        }) {
            let primary_url = a["browser_download_url"].as_str().unwrap_or("").to_string();
            extra_assets.retain(|u| u != &primary_url);
            return Some(ReleaseAssetInfo {
                tag,
                asset_name: a["name"].as_str().unwrap_or("").to_string(),
                download_url: primary_url,
                size_bytes: a["size"].as_u64().unwrap_or(0),
                backend: backend.to_string(),
                extra_assets,
            });
        }
        None
    }

    /// Query GitHub Releases for `ggml-org/llama.cpp` across the newest releases
    /// and select the best archive(s) for the host OS/arch + requested backend.
    pub async fn fetch_latest_release(backend: &str) -> Result<ReleaseAssetInfo> {
        let client = reqwest::Client::builder()
            .user_agent("agy-local-win/2.0")
            .timeout(Duration::from_secs(20))
            .build()?;

        let is_windows = cfg!(windows);
        let is_arm64 = cfg!(target_arch = "aarch64");

        // Query multiple recent releases so a newly tagged release still uploading assets never breaks installs
        if let Ok(resp) = client
            .get("https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=10")
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(serde_json::Value::Array(releases)) = resp.json::<serde_json::Value>().await {
                    for rel in &releases {
                        if let Some(info) = Self::select_best_release_asset(rel, backend, is_windows, is_arm64) {
                            return Ok(info);
                        }
                    }
                }
            }
        }

        // Fallback to /releases/latest
        let resp: serde_json::Value = client
            .get("https://api.github.com/repos/ggml-org/llama.cpp/releases/latest")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        Self::select_best_release_asset(&resp, backend, is_windows, is_arm64)
            .with_context(|| format!("No matching llama.cpp release asset found for backend '{}'", backend))
    }

    async fn download_and_extract_zip(
        client: &reqwest::Client,
        url: &str,
        downloads_dir: &Path,
        dest: &Path,
        archive_name: &str,
    ) -> Result<()> {
        std::fs::create_dir_all(downloads_dir)?;
        std::fs::create_dir_all(dest)?;
        let zip_path = downloads_dir.join(archive_name);
        let mut stream = client
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .bytes_stream();

        let mut file = tokio::fs::File::create(&zip_path).await?;
        // Stall guard: a wedged connection can stall bytes_stream() forever while
        // keeping the request task alive. Bound any no-progress gap so a stalled
        // download fails fast (and the .part staging file can be cleaned up) instead
        // of hanging the install indefinitely.
        const DL_STALL_TIMEOUT: Duration = Duration::from_secs(120);
        while let Some(chunk) = tokio::time::timeout(DL_STALL_TIMEOUT, stream.next()).await.ok().flatten() {
            let data = chunk?;
            tokio::io::AsyncWriteExt::write_all(&mut file, &data).await?;
        }
        drop(file);

        let zip_file = std::fs::File::open(&zip_path)?;
        let mut archive = zip::ZipArchive::new(zip_file)?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            let Some(enclosed) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
                continue;
            };
            let out_path = dest.join(enclosed);
            if entry.is_dir() {
                std::fs::create_dir_all(&out_path)?;
            } else {
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut out_f = std::fs::File::create(&out_path)?;
                std::io::copy(&mut entry, &mut out_f)?;
                #[cfg(unix)]
                if let Some(mode) = entry.unix_mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(mode));
                }
            }
        }
        let _ = std::fs::remove_file(&zip_path);
        Ok(())
    }

    /// Download and extract the latest `llama.cpp` binary bundle + ROCm/Vulkan deps into `<data_dir>/engines/`,
    /// staging archives safely in `<data_dir>/downloads/`.
    pub async fn install_latest(&self, backend: &str) -> Result<PathBuf> {
        let info = Self::fetch_latest_release(backend).await?;
        let (dest_root, rocm_deps_dir, downloads_dir) = {
            let cfg = self.cfg.lock().await;
            (
                cfg.engines_dir().join(format!("{}-{}", info.tag, backend)),
                cfg.rocm_deps_dir(),
                cfg.downloads_dir(),
            )
        };

        let client = reqwest::Client::builder()
            .user_agent("agy-local-win/2.0")
            .build()?;

        Self::download_and_extract_zip(&client, &info.download_url, &downloads_dir, &dest_root, &info.asset_name).await?;

        // Extract companion runtime dependency archives (e.g. ROCm HIP/rocBLAS DLL bundles on Windows)
        if !info.extra_assets.is_empty() {
            std::fs::create_dir_all(&rocm_deps_dir)?;
            for (idx, dep_url) in info.extra_assets.iter().enumerate() {
                if let Err(e) = Self::download_and_extract_zip(&client, dep_url, &downloads_dir, &rocm_deps_dir, &format!("deps-{}.zip", idx)).await {
                    // Companion dep archives are best-effort (the main bundle is what
                    // install_latest must succeed on), but a silent failure here
                    // leaves the engine un-runnable with no signal — log it.
                    tracing::warn!("install_latest: companion dependency archive {idx} ({dep_url}) failed: {e}");
                }
            }
        }

        // Copy any HIP/ROCm DLLs found inside the extracted engine folder into rocm_deps_dir too
        // so both engine upgrades and PATH discovery keep runtime libraries cleanly organized.
        let _ = std::fs::create_dir_all(&rocm_deps_dir);
        for entry in walkdir::WalkDir::new(&dest_root).into_iter().flatten() {
            if entry.file_type().is_file() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if (name.contains("hip") || name.contains("rocm") || name.contains("amd") || name.contains("vulkan"))
                    && name.ends_with(".dll")
                {
                    let target = rocm_deps_dir.join(entry.file_name());
                    if !target.exists() {
                        let _ = std::fs::copy(entry.path(), &target);
                    }
                }
            }
        }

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
            cfg.engine.rocm_deps_dir = rocm_deps_dir.to_string_lossy().to_string();
            if let Err(e) = cfg.save() {
                tracing::warn!("install_latest: engine installed but config.json save failed: {e}");
            }
        }
        Ok(found)
    }

    /// Start the managed `llama-server` child process.
    pub async fn start(&self) -> Result<()> {
        let mut guard = self.child.lock().await;
        if let Some(ref mut ch) = *guard {
            if ch.try_wait()?.is_none() {
                self.touch_activity();
                return Ok(());
            }
        }

        let mut cfg = self.cfg.lock().await.clone();
        let _ = cfg.reload_from_disk();
        let bin = Self::discover_binary(&cfg)
            .context("llama-server is not installed. Run Engine Install first.")?;
        if cfg.engine.model_path.trim().is_empty() || !Path::new(&cfg.engine.model_path).is_file() {
            anyhow::bail!("No valid GGUF model selected. Download or configure a model first.");
        }

        let (args, envs) = {
            // v2.6.0: enable the slot-persistence surface + host-RAM prompt
            // cache on the managed server so the golden prefill (bake/restore
            // of the static system prompt) and per-conversation KV snapshots
            // work. `--cache-ram` (NOT `--cram`, which the parser rejects) is
            // best-effort: a build that rejects it is tolerated because the
            // golden-prefill path only needs --slot-save-path, never --cache-ram.
            let slot_dir = crate::llama_slots::slot_cache_dir(&cfg);
            let _ = std::fs::create_dir_all(&slot_dir);
            let cram = crate::llama_slots::cram_mib(&cfg.engine);
            Self::build_server_args_with_env_full(
                &cfg.engine,
                &cfg.llama_host,
                cfg.llama_port,
                Some(slot_dir.as_path()),
                Some(cram),
            )
        };
        let log_path = cfg.logs_dir().join("llama-server.log");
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

        // Prepend engine binary directory & ROCm dependency DLL folder to PATH
        let dep_dirs = Self::collect_dependency_dirs(&cfg, &bin);
        if !dep_dirs.is_empty() {
            let sep = if cfg!(windows) { ";" } else { ":" };
            let prefix: Vec<String> = dep_dirs.iter().map(|p| p.to_string_lossy().to_string()).collect();
            let cur_path = std::env::var("PATH").unwrap_or_default();
            let new_path = if cur_path.is_empty() {
                prefix.join(sep)
            } else {
                format!("{}{}{}", prefix.join(sep), sep, cur_path)
            };
            cmd.env("PATH", new_path);
        }

        if cfg.engine.backend == "rocm" && cfg.engine.hipblaslt {
            cmd.env("ROCBLAS_USE_HIPBLASLT", "1");
        }
        for (k, v) in &cfg.engine.env {
            cmd.env(k, v);
        }
        for (k, v) in &envs {
            cmd.env(k, v);
        }

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        match cmd.spawn() {
            Ok(child) => {
                if let Some(pid) = child.id() {
                    let pid_path = cfg.data_dir.join("llama-server.pid");
                    if let Err(e) = std::fs::write(&pid_path, pid.to_string()) {
                        tracing::warn!("engine start: failed to write pid file: {e}");
                    }
                }
                #[cfg(windows)]
                {
                    if let Some(job) = *self.win_job.lock().unwrap() {
                        if let Some(h) = child.raw_handle() {
                            assign_child_to_job(job, h as isize);
                        }
                    }
                }
                *guard = Some(child);
                *self.last_error.lock().await = None;
                self.touch_activity();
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
            let pid_opt = ch.id();
            let _ = ch.kill().await;
            #[cfg(windows)]
            if let Some(pid) = pid_opt {
                taskkill_pid_tree(pid);
            }
            let _ = ch.wait().await;
            let _ = pid_opt;
        }
        let pid_path = { self.cfg.lock().await.data_dir.join("llama-server.pid") };
        if let Ok(raw) = std::fs::read_to_string(&pid_path) {
            if let Ok(old_pid) = raw.trim().parse::<u32>() {
                #[cfg(windows)]
                taskkill_pid_tree(old_pid);
                #[cfg(not(windows))]
                let _ = old_pid;
            }
            let _ = std::fs::remove_file(&pid_path);
        }
        *self.is_loading.lock().await = false;
        Ok(())
    }

    /// Reload config.json from disk and cleanly restart `llama-server`.
    pub async fn restart(&self) -> Result<()> {
        {
            let mut cfg = self.cfg.lock().await;
            if let Err(e) = cfg.reload_from_disk() {
                tracing::warn!("engine restart: config reload from disk failed: {e}");
            }
        }
        self.stop().await?;
        self.start().await?;
        Ok(())
    }

    /// Ensure `llama-server` is running and healthy (lazy-loads on first inference request).
    pub async fn ensure_loaded(&self) -> Result<()> {
        self.touch_activity();
        let st = self.status().await;
        if st.healthy {
            return Ok(());
        }
        let _lock = self.load_lock.lock().await;
        let st2 = self.status().await;
        if st2.healthy {
            return Ok(());
        }
        if !st2.installed || st2.model_path.trim().is_empty() {
            anyhow::bail!("Local llama.cpp engine is not installed or no model is selected.");
        }

        *self.is_loading.lock().await = true;
        if let Err(e) = self.start().await {
            *self.is_loading.lock().await = false;
            return Err(e);
        }

        let health_url = {
            let cfg = self.cfg.lock().await;
            format!("http://{}:{}/health", cfg.llama_host, cfg.llama_port)
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(1200))
            .build()?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let mut ready = false;
        while tokio::time::Instant::now() < deadline {
            if let Ok(resp) = client.get(&health_url).send().await {
                if resp.status().is_success() {
                    ready = true;
                    break;
                }
            }
            // Check if child exited early
            {
                let mut guard = self.child.lock().await;
                if let Some(ref mut ch) = *guard {
                    if let Ok(Some(exit)) = ch.try_wait() {
                        *self.is_loading.lock().await = false;
                        anyhow::bail!("llama-server exited prematurely ({})", exit);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        *self.is_loading.lock().await = false;
        if !ready {
            anyhow::bail!("Timed out waiting for llama-server /health to become ready");
        }
        self.touch_activity();
        Ok(())
    }

    /// Check whether `llama-server` has been idle past `idle_unload_minutes` and stop it to free VRAM.
    pub async fn check_idle_unload(&self, db_override_minutes: Option<u32>) -> bool {
        let cfg_minutes = { self.cfg.lock().await.engine.idle_unload_minutes };
        let limit_min = db_override_minutes.unwrap_or(cfg_minutes);
        if limit_min == 0 {
            return false;
        }
        let idle = self.idle_seconds();
        if idle < (limit_min as u64) * 60 {
            return false;
        }
        let running = {
            let mut guard = self.child.lock().await;
            guard.as_mut().map(|ch| ch.try_wait().ok().flatten().is_none()).unwrap_or(false)
        };
        if running {
            tracing::info!("Idle for {}s (>= {}m) — unloading llama-server to reclaim VRAM", idle, limit_min);
            let _ = self.stop().await;
            return true;
        }
        false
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
        let healthy = if let Ok(c) = reqwest::Client::builder().timeout(Duration::from_millis(800)).build() {
            matches!(c.get(&health_url).send().await, Ok(r) if r.status().is_success())
        } else {
            false
        };

        let model_name = clean_model_display_name(&cfg.engine.model_path);

        EngineStatus {
            installed: bin.is_some(),
            binary_path: bin.map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
            rocm_deps_dir: cfg.rocm_deps_dir().to_string_lossy().to_string(),
            rocm_deps_present: Self::has_rocm_deps(&cfg),
            running: running || healthy,
            healthy,
            loading: *self.is_loading.lock().await,
            backend: cfg.engine.backend.clone(),
            device: cfg.engine.device.clone(),
            model_path: cfg.engine.model_path.clone(),
            model_name,
            base_url: cfg.llama_base_url(),
            ctx_size: cfg.engine.ctx_size,
            pid,
            last_error: self.last_error.lock().await.clone(),
            lazy_load: cfg.engine.lazy_load,
            idle_unload_minutes: cfg.engine.idle_unload_minutes,
            idle_seconds: self.idle_seconds(),
            config_path: cfg.config_path().to_string_lossy().to_string(),
        }
    }

    /// Probe `/slots` on the local managed llama-server to detect live `--parallel` slot count.
    pub async fn probe_live_slot_count(&self) -> Option<usize> {
        let (host, port) = {
            let cfg = self.cfg.lock().await;
            (cfg.llama_host.clone(), cfg.llama_port)
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(1200))
            .build()
            .ok()?;
        let resp = client
            .get(format!("http://{}:{}/slots", host, port))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let arr = resp.json::<serde_json::Value>().await.ok()?;
        arr.as_array().map(|a| a.len().max(1))
    }

    /// Query live context window & KV slots from running llama.cpp server (`/slots`, `/props`).
    pub async fn probe_live_context(&self, base_url_override: Option<&str>, api_key: Option<&str>) -> Option<(u64, u64)> {
        let base = if let Some(u) = base_url_override {
            u.trim_end_matches('/').trim_end_matches("/v1").to_string()
        } else {
            let cfg = self.cfg.lock().await;
            format!("http://{}:{}", cfg.llama_host, cfg.llama_port)
        };
        let client = reqwest::Client::builder().timeout(Duration::from_millis(1200)).build().ok()?;
        let mut req_slots = client.get(format!("{}/slots", base));
        if let Some(k) = api_key.filter(|s| !s.is_empty()) {
            req_slots = req_slots.bearer_auth(k);
        }
        if let Ok(resp) = req_slots.send().await {
            if resp.status().is_success() {
                if let Ok(serde_json::Value::Array(arr)) = resp.json::<serde_json::Value>().await {
                    if let Some(first) = arr.first() {
                        let n_ctx = first["n_ctx"].as_u64().unwrap_or(0);
                        let n_past = first["next_token"]["n_past"]
                            .as_u64()
                            .or_else(|| first["n_past"].as_u64())
                            .or_else(|| first["prompt_tokens"].as_u64())
                            .unwrap_or(0);
                        if n_ctx > 0 {
                            return Some((n_past, n_ctx));
                        }
                    }
                }
            }
        }
        None
    }

    /// Probe `/props` to dynamically detect supported `reasoning_effort` levels & default.
    pub async fn probe_reasoning_capabilities(&self, base_url_override: Option<&str>, api_key: Option<&str>) -> ReasoningCapabilities {
        let base = if let Some(u) = base_url_override {
            u.trim_end_matches('/').trim_end_matches("/v1").to_string()
        } else {
            let cfg = self.cfg.lock().await;
            format!("http://{}:{}", cfg.llama_host, cfg.llama_port)
        };
        if base.is_empty() {
            return ReasoningCapabilities::default();
        }
        let Ok(client) = reqwest::Client::builder().timeout(Duration::from_millis(1800)).build() else {
            return ReasoningCapabilities::default();
        };
        let mut req = client.get(format!("{}/props", base));
        if let Some(k) = api_key.filter(|s| !s.is_empty()) {
            req = req.bearer_auth(k);
        }
        let Ok(resp) = req.send().await else {
            return ReasoningCapabilities::default();
        };
        if !resp.status().is_success() {
            return ReasoningCapabilities::default();
        }
        let Ok(props) = resp.json::<serde_json::Value>().await else {
            return ReasoningCapabilities::default();
        };
        if let Some(arr) = props.get("reasoning_levels").or_else(|| props.get("reasoning_efforts")).and_then(|v| v.as_array()) {
            let mut levels: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if !levels.is_empty() {
                sort_reasoning_levels(&mut levels);
                let def = props
                    .get("default_reasoning_level")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| levels.contains(s))
                    .unwrap_or_else(|| pick_default_level(&levels));
                return ReasoningCapabilities {
                    native_reasoning_effort: true,
                    reasoning_levels: levels,
                    default_reasoning_level: def,
                };
            }
        }
        let tmpl = props.get("chat_template").and_then(|v| v.as_str()).unwrap_or("");
        let (levels, def) = parse_reasoning_levels_from_template(tmpl);
        ReasoningCapabilities {
            native_reasoning_effort: !levels.is_empty(),
            reasoning_levels: levels,
            default_reasoning_level: def,
        }
    }
}

const REASONING_ORDER: &[&str] = &["off", "none", "minimal", "low", "medium", "high", "xhigh", "max"];

fn sort_reasoning_levels(levels: &mut [String]) {
    levels.sort_by_key(|lvl| {
        REASONING_ORDER
            .iter()
            .position(|&k| k == lvl.as_str())
            .unwrap_or(999)
    });
}

fn pick_default_level(levels: &[String]) -> String {
    if levels.iter().any(|l| l == "medium") {
        "medium".to_string()
    } else if levels.iter().any(|l| l == "high") {
        "high".to_string()
    } else {
        levels.first().cloned().unwrap_or_default()
    }
}

/// Extract supported `reasoning_effort` values & default from a Jinja `chat_template`.
pub fn parse_reasoning_levels_from_template(chat_template: &str) -> (Vec<String>, String) {
    if chat_template.trim().is_empty() {
        return (Vec::new(), String::new());
    }
    let mut found: Vec<String> = Vec::new();
    let re_in = Regex::new(r"(?i)reasoning_effort\s+(?:not\s+)?in\s*[\(\[]\s*([^\)\]]+)[\)\]]").unwrap();
    let re_tok = Regex::new(r#"['"]([a-zA-Z0-9_-]+)['"]"#).unwrap();
    for cap in re_in.captures_iter(chat_template) {
        if let Some(inner) = cap.get(1) {
            for t in re_tok.captures_iter(inner.as_str()) {
                let low = t[1].trim().to_lowercase();
                if !low.is_empty() && !found.contains(&low) {
                    found.push(low);
                }
            }
        }
    }
    if found.is_empty() {
        let re_sup = Regex::new(r#"(?i)supported\s+efforts?\s+(?:are|include)\s+([a-zA-Z0-9_,\s/-]+?)(?:\.|'|")"#).unwrap();
        if let Some(cap) = re_sup.captures(chat_template) {
            let seg = &cap[1];
            let re_word = Regex::new(r"[a-zA-Z0-9_-]+").unwrap();
            for m in re_word.find_iter(seg) {
                let low = m.as_str().trim().to_lowercase();
                if REASONING_ORDER.contains(&low.as_str()) && !found.contains(&low) {
                    found.push(low);
                }
            }
        }
    }
    sort_reasoning_levels(&mut found);

    let re_def1 = Regex::new(r#"(?i)reasoning_effort\s+if\s+reasoning_effort\s+is\s+not\s+none\s+else\s+['"]([a-zA-Z0-9_-]+)['"]"#).unwrap();
    let re_def2 = Regex::new(r#"(?i)reasoning_effort\s*\|\s*default\(\s*['"]([a-zA-Z0-9_-]+)['"]"#).unwrap();
    let mut default_lvl = re_def1
        .captures(chat_template)
        .or_else(|| re_def2.captures(chat_template))
        .map(|c| c[1].trim().to_lowercase())
        .filter(|c| found.is_empty() || found.contains(c))
        .unwrap_or_default();
    if default_lvl.is_empty() && !found.is_empty() {
        default_lvl = pick_default_level(&found);
    }
    (found, default_lvl)
}
