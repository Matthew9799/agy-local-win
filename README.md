# Antigravity Local — Windows Single-EXE Edition (`agy-local-win`)

A self-contained, closed-source-ready **Rust** Windows service and web workspace that bundles:

- **Embedded Antigravity Obsidian Web UI** (full visual & API parity with `agy-local-web` v4.1.18: staged multi-step checklist card, collapsed activity stream, obsidian sidebar/topbar, Argon2id auth, bundled SQLite).
- **Built-in `llama.cpp` Engine Manager**: auto-discovers hardware (CPU, RAM, **AMD RDNA 3.5 `gfx1150` / `gfx1151` iGPU with 32 GB reserved DDR5 UMA**, Vulkan & ROCm runtimes), downloads the latest official Windows `llama.cpp` release (`win-vulkan-x64.zip` or `win-hip-radeon-x64.zip`), extracts it safely, and supervises `llama-server.exe` as a child process.
- **Built-in Hugging Face GGUF Model Downloader**: curated **RDNA 3.5 32 GB** presets (Qwen3-30B-A3B / Qwen4-35B-A3B MoE `UD-IQ4_XS`, `Q4_K_M`, `Q5_K_M`), Hugging Face Hub search, and HTTP Range resumable downloads.
- **Self-Optimizer**: calculates optimal `llama-server` flags for 32 GB RDNA 3.5 UMA (`-ngl 999`, `--no-mmap`, `-fa on`, `-ctk q8_0 -ctv q8_0`, `ROCBLAS_USE_HIPBLASLT=1` on ROCm, 64K–131K context window) plus a live prefill/decode micro-benchmark (`/api/optimize/benchmark`).
- **Native Windows System Service**: installs and runs as a background Windows Service (`AgyLocalWin`) via native `windows-service` SCM + `sc.exe` — no NSSM or Docker required.

## Quick Start on Windows (RDNA 3.5 / 32 GB Reserved GPU)

```powershell
# 1. Auto-detect RDNA 3.5 GPU & install latest Windows llama.cpp (Vulkan or ROCm)
.\agy-local-win.exe engine install --backend auto

# 2. Download a recommended Qwen MoE GGUF model (resumable)
.\agy-local-win.exe model presets
.\agy-local-win.exe model download --repo unsloth/Qwen3-30B-A3B-GGUF --file Qwen3-30B-A3B-UD-IQ4_XS.gguf

# 3. Auto-optimize llama.cpp config for your 32 GB RDNA 3.5 GPU
.\agy-local-win.exe optimize --model-gib 19.2 --apply

# 4. Install & start as a Windows System Service (run PowerShell as Administrator)
.\agy-local-win.exe service install
.\agy-local-win.exe service start

# Or run interactively on http://localhost:8090
.\agy-local-win.exe serve --port 8090
```

## Why These Flags for RDNA 3.5 (32 GB DDR5 UMA)?

| Setting | Value | Why |
|---|---|---|
| Backend | `vulkan` (plug-and-play) or `rocm` (`ROCBLAS_USE_HIPBLASLT=1`) | Vulkan runs out of the box on standard AMD Adrenalin drivers; ROCm 7.2+ with `hipBLASLt` wins on long-context prefill when installed. |
| `-ngl` | `999` | Offloads all MoE & dense layers to the iGPU command queues for full DDR5 unified memory bandwidth. |
| `--no-mmap` | Enabled | Avoids lazy-page throttling on RDNA 3.5 unified memory. |
| `-fa` + KV Cache | `-fa on -ctk q8_0 -ctv q8_0` | Halves KV memory footprint (fitting 64K–131K context inside 32 GB) without triggering AMD `q4_0` flash-attention penalties. |
| `--parallel` | `1` (or `2` on Strix Halo) | Keeps prefix KV cache 95–99% hot for agentic multi-step loops. |

## Building from Source

```bash
cargo test
cargo build --release
```

On GitHub, pushing to `main` or tagging `v*` automatically builds the stripped, LTO-optimized `agy-local-win-x64.exe` via `.github/workflows/release-windows.yml`.
