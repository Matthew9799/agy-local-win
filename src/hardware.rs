use serde::{Deserialize, Serialize};
use sysinfo::System;

/// One physical display adapter discovered on the host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    pub vendor: String,
    /// Adapter RAM in GiB (0 when unknown / on unified-memory iGPUs).
    pub vram_gib: f64,
    /// True for integrated GPUs sharing system RAM.
    pub is_integrated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareProfile {
    pub os: String,
    pub arch: String,
    pub cpu_brand: String,
    pub physical_cores: usize,
    pub logical_cores: usize,
    pub total_ram_gib: f64,
    pub gpu_name: String,
    pub gpu_vendor: String,
    pub gpu_vram_gib: f64,
    pub is_rdna35: bool,
    pub is_unified_memory: bool,
    pub rocm_available: bool,
    pub vulkan_available: bool,
    pub recommended_backend: String,
    pub gfx_target: String,
    /// Every display adapter found on the host (iGPU/dGPU aware).
    pub gpus: Vec<GpuInfo>,
}

/// Heuristic: does this GPU name look like an integrated (iGPU) part?
fn name_is_integrated(name: &str, gib: f64) -> bool {
    let low = name.to_lowercase();
    low.contains("integrated")
        || low.contains("ap u")
        || low.contains("uhd graphics")
        || low.contains("hd graphics")
        || low.contains("iris")
        || low.contains("radeon(tm) graphics")
        || low.contains("780m")
        || low.contains("760m")
        || low.contains("890m")
        || low.contains("880m")
        || low.contains("860m")
        || low.contains("840m")
        || low.contains("8060s")
        || low.contains("8050s")
        || low.contains("8040s")
        || (gib > 0.0 && gib <= 2.0)
}

fn vendor_for_name(name: &str) -> String {
    let low = name.to_lowercase();
    if low.contains("amd") || low.contains("radeon") {
        "AMD".to_string()
    } else if low.contains("nvidia") || low.contains("geforce") || low.contains("rtx") || low.contains("gtx") {
        "NVIDIA".to_string()
    } else if low.contains("intel") || low.contains("arc") || low.contains("uhd") || low.contains("iris") {
        "Intel".to_string()
    } else {
        "Unknown".to_string()
    }
}

impl HardwareProfile {
    /// Detect host CPU, RAM, GPU (including AMD RDNA 3.5 Strix Point / Strix Halo
    /// gfx1150 / gfx1151 with 32 GB+ reserved DDR5 UMA), Vulkan, and ROCm runtimes.
    pub fn detect() -> Self {
        let mut sys = System::new_all();
        sys.refresh_all();

        let physical_cores = sys.physical_core_count().unwrap_or(8);
        let logical_cores = sys.cpus().len().max(1);
        let cpu_brand = sys
            .cpus()
            .first()
            .map(|c| c.brand().trim().to_string())
            .unwrap_or_else(|| "Unknown CPU".to_string());
        let total_ram_gib = (sys.total_memory() as f64) / (1024.0 * 1024.0 * 1024.0);

        let (gpu_name, gpu_vram_gib, gpus) = detect_gpu_info(total_ram_gib);
        let gpu_lower = gpu_name.to_lowercase();
        let cpu_lower = cpu_brand.to_lowercase();

        let gpu_vendor = if gpu_lower.contains("amd") || gpu_lower.contains("radeon") {
            "AMD".to_string()
        } else if gpu_lower.contains("nvidia") || gpu_lower.contains("geforce") || gpu_lower.contains("rtx") {
            "NVIDIA".to_string()
        } else if gpu_lower.contains("intel") || gpu_lower.contains("arc") {
            "Intel".to_string()
        } else {
            "Unknown".to_string()
        };

        let is_strix_halo = gpu_lower.contains("8060s")
            || gpu_lower.contains("8050s")
            || gpu_lower.contains("8040s")
            || cpu_lower.contains("ai max");
        let is_strix_point = gpu_lower.contains("890m")
            || gpu_lower.contains("880m")
            || gpu_lower.contains("860m")
            || gpu_lower.contains("840m")
            || cpu_lower.contains("ai 9")
            || cpu_lower.contains("ai 7")
            || cpu_lower.contains("hx 370")
            || cpu_lower.contains("hx 375")
            || cpu_lower.contains("365");

        let is_rdna35 = is_strix_halo || is_strix_point || gpu_lower.contains("rdna 3.5");
        let is_unified_memory = is_rdna35
            || gpu_lower.contains("radeon(tm) graphics")
            || gpu_lower.contains("780m")
            || gpu_lower.contains("760m");

        let gfx_target = if is_strix_halo {
            "gfx1151".to_string()
        } else if is_strix_point {
            "gfx1150".to_string()
        } else if gpu_vendor == "AMD" {
            "gfx1100".to_string()
        } else {
            String::new()
        };

        let rocm_available = detect_rocm_runtime();
        let vulkan_available = detect_vulkan_runtime();

        // On Windows RDNA 3.5: ROCm (with ROCBLAS_USE_HIPBLASLT=1) wins on long-context
        // prefill when ROCm 6.2+/7.x DLLs are installed; otherwise Vulkan is the zero-SDK
        // plug-and-play winner on standard AMD Adrenalin drivers.
        let recommended_backend = if gpu_vendor == "AMD" {
            if rocm_available {
                "rocm".to_string()
            } else {
                "vulkan".to_string()
            }
        } else if gpu_vendor == "NVIDIA" || vulkan_available {
            "vulkan".to_string()
        } else {
            "cpu".to_string()
        };

        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            cpu_brand,
            physical_cores,
            logical_cores,
            total_ram_gib: (total_ram_gib * 10.0).round() / 10.0,
            gpu_name,
            gpu_vendor,
            gpu_vram_gib: (gpu_vram_gib * 10.0).round() / 10.0,
            is_rdna35,
            is_unified_memory,
            rocm_available,
            vulkan_available,
            recommended_backend,
            gfx_target,
            gpus,
        }
    }

    /// Build a synthetic RDNA 3.5 + 32 GB reserved DDR5 GPU profile (useful for presets & tests).
    pub fn rdna35_32gb_preset(rocm_available: bool) -> Self {
        Self {
            os: "windows".to_string(),
            arch: "x86_64".to_string(),
            cpu_brand: "AMD Ryzen AI 9 HX 370 w/ Radeon 890M".to_string(),
            physical_cores: 12,
            logical_cores: 24,
            total_ram_gib: 64.0,
            gpu_name: "AMD Radeon 890M Graphics (RDNA 3.5)".to_string(),
            gpu_vendor: "AMD".to_string(),
            gpu_vram_gib: 32.0,
            is_rdna35: true,
            is_unified_memory: true,
            rocm_available,
            vulkan_available: true,
            recommended_backend: if rocm_available { "rocm" } else { "vulkan" }.to_string(),
            gfx_target: "gfx1150".to_string(),
            gpus: vec![GpuInfo {
                name: "AMD Radeon 890M Graphics (RDNA 3.5)".to_string(),
                vendor: "AMD".to_string(),
                vram_gib: 32.0,
                is_integrated: true,
            }],
        }
    }
}

/// Enumerate ALL display adapters (iGPU + dGPU). First element is the
/// primary/best GPU for inference (discrete preferred over integrated).
fn detect_gpu_info(total_ram_gib: f64) -> (String, f64, Vec<GpuInfo>) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        // 1. Hidden PowerShell WMI probe — the only source that lists EVERY adapter
        // (registry enumeration cannot reliably distinguish iGPU vs dGPU).
        let ps = r#"Get-CimInstance Win32_VideoController | Select-Object Name,AdapterRAM | ConvertTo-Json -Compress"#;
        if let Ok(out) = std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", ps])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if out.status.success() {
                let txt = String::from_utf8_lossy(&out.stdout);
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                    let list = if val.is_array() {
                        val.as_array().cloned().unwrap_or_default()
                    } else {
                        vec![val]
                    };
                    let mut gpus: Vec<GpuInfo> = Vec::new();
                    for item in list {
                        let name = item["Name"].as_str().unwrap_or("").trim().to_string();
                        if name.is_empty() || name.to_lowercase().contains("basic display") {
                            continue;
                        }
                        let raw_bytes = item["AdapterRAM"].as_f64().unwrap_or(0.0);
                        // WMI AdapterRAM is a u32 — saturates at 4 GiB, so trust the
                        // registry qwMemorySize whenever the adapter reports real VRAM.
                        let mut gib = raw_bytes / (1024.0 * 1024.0 * 1024.0);
                        if gib >= 3.9 {
                            if let Some(reg_gib) = query_windows_qw_memory_gib() {
                                gib = reg_gib;
                            }
                        }
                        let is_int = name_is_integrated(&name, gib);
                        let vendor = vendor_for_name(&name);
                        gpus.push(GpuInfo {
                            name,
                            vendor,
                            vram_gib: gib,
                            is_integrated: is_int,
                        });
                    }
                    if !gpus.is_empty() {
                        // Prefer discrete GPU with real VRAM; fall back to first found.
                        gpus.sort_by(|a, b| {
                            b.is_integrated
                                .cmp(&a.is_integrated)
                                .then(b.vram_gib.partial_cmp(&a.vram_gib).unwrap_or(std::cmp::Ordering::Equal))
                        });
                        let eff_default = (total_ram_gib * 0.5).min(32.0);
                        for g in gpus.iter_mut() {
                            if g.vram_gib <= 0.1 && g.is_integrated {
                                g.vram_gib = eff_default;
                            }
                        }
                        let primary = gpus.first().cloned().unwrap();
                        return (primary.name, primary.vram_gib, gpus);
                    }
                }
            }
        }

        // 2. Fast Registry fallback (single-name; multi-adapter machines rely on step 1).
        if let Some((reg_name, reg_gib)) = query_windows_registry_gpu() {
            if !reg_name.is_empty() && !reg_name.to_lowercase().contains("basic display") {
                let eff_gib = if reg_gib > 0.1 { reg_gib } else { (total_ram_gib * 0.5).min(32.0) };
                let g = GpuInfo {
                    name: reg_name.clone(),
                    vendor: vendor_for_name(&reg_name),
                    vram_gib: eff_gib,
                    is_integrated: name_is_integrated(&reg_name, eff_gib),
                };
                return (reg_name, eff_gib, vec![g]);
            }
        }
    }

    #[cfg(not(windows))]
    {
        let mut gpus: Vec<GpuInfo> = Vec::new();
        if let Ok(out) = std::process::Command::new("lspci").output() {
            let txt = String::from_utf8_lossy(&out.stdout);
            for line in txt.lines() {
                if line.contains("VGA") || line.contains("Display") || line.contains("3D") {
                    if let Some((_, name)) = line.split_once(": ") {
                        let name = name.trim().to_string();
                        let gib = (total_ram_gib * 0.5).min(32.0);
                        let is_int = name_is_integrated(&name, gib);
                        let vendor = vendor_for_name(&name);
                        gpus.push(GpuInfo { name, vendor, vram_gib: gib, is_integrated: is_int });
                    }
                }
            }
        }
        if !gpus.is_empty() {
            gpus.sort_by_key(|g| std::cmp::Reverse(g.is_integrated));
            let primary = gpus.first().cloned().unwrap();
            return (primary.name, primary.vram_gib, gpus);
        }
    }

    let name = "Generic GPU".to_string();
    (
        name.clone(),
        (total_ram_gib * 0.5).min(16.0),
        vec![GpuInfo { name, vendor: "Unknown".to_string(), vram_gib: 0.0, is_integrated: false }],
    )
}

#[cfg(windows)]
fn query_windows_registry_gpu() -> Option<(String, f64)> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg.exe")
        .args([
            "query",
            r"HKLM\SYSTEM\ControlSet001\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}",
            "/s",
            "/v",
            "DriverDesc",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let txt = String::from_utf8_lossy(&out.stdout);
    let mut name = String::new();
    for line in txt.lines() {
        if let Some((_, rest)) = line.split_once("REG_SZ") {
            let cand = rest.trim().to_string();
            if !cand.is_empty()
                && !cand.to_lowercase().contains("basic display")
                && (cand.to_lowercase().contains("radeon")
                    || cand.to_lowercase().contains("nvidia")
                    || cand.to_lowercase().contains("amd")
                    || name.is_empty())
            {
                name = cand;
            }
        }
    }
    if name.is_empty() {
        return None;
    }
    let mem = query_windows_qw_memory_gib().unwrap_or(0.0);
    Some((name, mem))
}

#[cfg(windows)]
fn query_windows_qw_memory_gib() -> Option<f64> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let ps = r#"(Get-ItemProperty -Path 'HKLM:\SYSTEM\ControlSet001\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0*' -Name 'HardwareInformation.qwMemorySize' -ErrorAction SilentlyContinue | Measure-Object -Property 'HardwareInformation.qwMemorySize' -Maximum).Maximum"#;
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", ps])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let bytes: f64 = s.parse().ok()?;
    if bytes > 0.0 {
        Some(bytes / (1024.0 * 1024.0 * 1024.0))
    } else {
        None
    }
}

fn detect_rocm_runtime() -> bool {
    #[cfg(windows)]
    {
        let candidates = [
            r"C:\Program Files\AMD\ROCm\7.2\bin\amdhip64_7.dll",
            r"C:\Program Files\AMD\ROCm\7.1\bin\amdhip64_7.dll",
            r"C:\Program Files\AMD\ROCm\6.4\bin\amdhip64_6.dll",
            r"C:\Program Files\AMD\ROCm\6.2\bin\amdhip64_6.dll",
        ];
        if candidates.iter().any(|p| std::path::Path::new(p).exists()) {
            return true;
        }
        if std::env::var("HIP_PATH").map(|p| std::path::Path::new(&p).exists()).unwrap_or(false) {
            return true;
        }
        false
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new("/opt/rocm/lib/libamdhip64.so").exists()
    }
}

fn detect_vulkan_runtime() -> bool {
    #[cfg(windows)]
    {
        std::path::Path::new(r"C:\Windows\System32\vulkan-1.dll").exists()
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new("/usr/lib/x86_64-linux-gnu/libvulkan.so.1").exists()
            || std::path::Path::new("/usr/lib/libvulkan.so.1").exists()
    }
}
