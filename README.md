<div align="center">

# Antigravity Local — Standalone Windows Desktop App (`agy-local-win` v2.1.0)

**A self-contained standalone Windows desktop application (portable `.exe` + Windows Installer) with embedded Edge WebView2 window, built-in `llama.cpp` + ROCm/Vulkan dependency management, `config.json` configuration, lazy model loading + 30-minute idle unload, and 1:1 Antigravity Local v4.2 UI parity.**

[![Release](https://img.shields.io/badge/release-v2.1.0-blue?style=flat-square)](../../releases/tag/v2.1.0)
[![Platform](https://img.shields.io/badge/platform-Windows%20x64-0078D6?style=flat-square&logo=windows)](#quick-start-windows)
[![Built in Rust](https://img.shields.io/badge/built%20in-Rust-orange?style=flat-square&logo=rust)](#architecture)
[![GPU](https://img.shields.io/badge/optimized%20for-RDNA%203.5%20%7C%2032%20GB%20UMA-ED1C24?style=flat-square)](#rdna-35-32-gb-ddr5-optimization)
[![License](https://img.shields.io/badge/license-Proprietary-111114?style=flat-square)](LICENSE-PROPRIETARY.txt)

</div>

---

## Interface Preview

### Desktop Workspace
Full obsidian Antigravity UI embedded directly inside the single binary (`rust-embed`) — featuring the live multi-step plan checklist, collapsed activity stream, minimal top bar, and sleek floating composer.

![Antigravity Local Desktop Workspace](docs/screenshots/desktop-workspace.png)

### Mobile Chat & Obsidian Sidebar
Responsive mobile layout with borderless conversation list, live running indicator dots, compact timestamps, and staged checklist cards.

| Mobile Chat & Staged Checklist | Obsidian Sidebar & Engine Pill |
| :---: | :---: |
| ![Mobile Chat View](docs/screenshots/mobile-chat.png) | ![Mobile Sidebar View](docs/screenshots/mobile-sidebar.png) |

---

## Key Features

- **Single Closed-Source Windows `.exe`** — Compiled with LTO, stripped symbols, bundled SQLite (`rusqlite`), `rustls` (zero OpenSSL DLLs), and embedded static frontend assets. No Python, Docker, Node.js, or NSSM required.
- **Automatic Hardware Discovery** — Probes CPU cores, system RAM, GPU model & BIOS UMA VRAM (`HardwareInformation.qwMemorySize`), AMD **RDNA 3.5** (`gfx1150` Strix Point / `gfx1151` Strix Halo), Vulkan, and ROCm 6.2+/7.x runtimes.
- **Built-in `llama.cpp` Engine Installer & Supervisor** — Downloads the latest official Windows `ggml-org/llama.cpp` release (`win-vulkan-x64.zip` or `win-hip-radeon-x64.zip`), safely extracts it, and supervises `llama-server.exe` with health monitoring and log capture.
- **Built-in Model Downloader (Hugging Face Hub)** — Curated **32 GB RDNA 3.5** presets (Qwen3-30B-A3B & Qwen4-35B-A3B MoE `UD-IQ4_XS`, `Q4_K_M`, `Q5_K_M`), Hub search, and HTTP Range resumable downloads.
- **Self-Optimizer & Live Benchmark** — Automatically computes optimal `llama-server` flags for your exact GPU memory budget and runs a live prefill/decode micro-benchmark (`/api/optimize/benchmark`).
- **Native Windows System Service** — Installs and runs both `llama-server.exe` and the Antigravity Web UI as a native Windows Service (`AgyLocalWin`) with auto-start on boot and crash recovery.
- **Full `agy-local-web` Parity** — Argon2id authentication, HttpOnly sessions, strict CSP/security headers, native Rust agent tools (`view_file`, `read_file`, `edit_file`, `create_file`, `list_directory`, `search_directory`, `run_command` via PowerShell, `update_steps`), single-active-step enforcement, and leaked `<tool_call>` XML auto-recovery.

---

## Quick Start (Windows)

Download **`agy-local-win-x64.exe`** from the [v1.0.0 Release](../../releases/tag/v1.0.0) (or build from source), then run in PowerShell:

```powershell
# 1. Auto-detect RDNA 3.5 GPU & install latest Windows llama.cpp (Vulkan or ROCm)
.\agy-local-win-x64.exe engine install --backend auto

# 2. Browse curated 32 GB RDNA 3.5 presets & download a Qwen MoE GGUF (resumable)
.\agy-local-win-x64.exe model presets
.\agy-local-win-x64.exe model download `
  --repo unsloth/Qwen3-30B-A3B-GGUF `
  --file Qwen3-30B-A3B-UD-IQ4_XS.gguf

# 3. Auto-optimize llama-server flags for your 32 GB RDNA 3.5 GPU
.\agy-local-win-x64.exe optimize --model-gib 19.2 --apply

# 4. Install & start as a Windows System Service (run PowerShell as Administrator)
.\agy-local-win-x64.exe service install
.\agy-local-win-x64.exe service start

# Or run interactively on http://localhost:8090
.\agy-local-win-x64.exe serve --port 8090
```

Then open **http://localhost:8090** in your browser to create your admin password and start chatting.

---

## RDNA 3.5 (32 GB DDR5) Optimization

| Setting | Recommended Value | Rationale |
|---|---|---|
| **Backend** | `vulkan` (default) or `rocm` (`ROCBLAS_USE_HIPBLASLT=1`) | Vulkan runs out of the box on standard AMD Adrenalin drivers with fast decode; ROCm 7.2+ with `hipBLASLt` wins on long-context prefill when installed. |
| **GPU Offload** | `-ngl 999` | Offloads all MoE & dense layers to iGPU command queues for full DDR5 unified memory bandwidth. |
| **Memory Mapping** | `--no-mmap` | Prevents lazy-page throttling on RDNA 3.5 unified memory architectures. |
| **Flash Attention & KV** | `-fa on -ctk q8_0 -ctv q8_0` | Cuts KV footprint ~50% (fitting 64K–131K context alongside a ~19 GiB Qwen 35B-A3B `UD-IQ4_XS` GGUF) without triggering AMD `q4_0` flash-attention penalties. |
| **Parallel Slots** | `--parallel 1` (or `2` on Strix Halo) | Preserves 95–99% KV prefix cache hit rates across multi-step agentic loops. |

---

## Architecture

```text
agy-local-win/
├── src/
│   ├── main.rs         # CLI: serve | service | engine | model | optimize
│   ├── config.rs       # AppConfig & EngineConfig (%LOCALAPPDATA%\AgyLocal)
│   ├── hardware.rs     # CPU, RAM, RDNA 3.5 (gfx1150/1151), UMA VRAM, Vulkan & ROCm probe
│   ├── engine.rs       # llama.cpp GitHub release downloader, safe zip extractor & supervisor
│   ├── models.rs       # RDNA 3.5 32GB presets, HF Hub search & HTTP Range resumable downloader
│   ├── optimizer.rs    # VRAM/KV budget calculator & live prefill/decode benchmark
│   ├── db.rs           # Bundled SQLite (WAL mode) for conversations, messages, sessions
│   ├── auth.rs         # Argon2id password hashing, HttpOnly sessions & CSP middleware
│   ├── tools.rs        # Native Rust agent tools + workspace sandbox + leaked XML detection
│   ├── agent.rs        # Streaming OpenAI SSE agent loop + update_steps + auto-recovery
│   ├── server.rs       # Axum HTTP/SSE server + embedded obsidian Web UI (rust-embed)
│   └── win_service.rs  # Native Windows Service SCM dispatcher & sc.exe installer
├── static/             # Embedded Antigravity Obsidian Web UI
├── docs/screenshots/   # Desktop & mobile UI previews
└── tests/integration.rs
```

---

## Building from Source

```bash
cargo test
cargo build --release
```

Pushing a version tag (`git tag -a v1.0.0 -m "v1.0.0" && git push origin v1.0.0`) automatically builds the stripped Windows x64 `.exe`, generates `SHA256SUMS.txt`, and publishes the GitHub Release via [`.github/workflows/release-windows.yml`](.github/workflows/release-windows.yml).
