<div align="center">

# Antigravity Local — Standalone Windows Desktop App (`agy-local-win` v2.3.0)

**A self-contained standalone Windows desktop application (portable `.exe` + Windows Installer) with embedded Edge WebView2 window, built-in `llama.cpp` + ROCm/Vulkan dependency management, `config.json` configuration, lazy model loading + 30-minute idle unload, and 1:1 Antigravity Local Web v5.4.9 UI/feature parity.**

[![Release](https://img.shields.io/badge/release-v2.3.0-blue?style=flat-square)](../../releases/tag/v2.3.0)
[![Platform](https://img.shields.io/badge/platform-Windows%20x64-0078D6?style=flat-square&logo=windows)](#quick-start-windows)
[![Built in Rust](https://img.shields.io/badge/built%20in-Rust-orange?style=flat-square&logo=rust)](#architecture)
[![GPU](https://img.shields.io/badge/optimized%20for-RDNA%203.5%20%7C%2032%20GB%20UMA-ED1C24?style=flat-square)](#rdna-35-32-gb-ddr5-optimization)
[![License](https://img.shields.io/badge/license-Proprietary-111114?style=flat-square)](LICENSE-PROPRIETARY.txt)

</div>

---

> Screenshots below captured live from the shipped UI with Playwright (1440×900 @2x desktop, 390×844 mobile) via `scripts/capture_readme_screenshots.py`.

## Screenshots

| | |
| --- | --- |
| ![Setup](docs/screenshots/01-setup.jpg) | ![Workspace](docs/screenshots/02-chat-main.jpg) |
| **First-run setup** — create your admin account | **Desktop workspace** — plan card, activity stream, composer |
| ![Conversation](docs/screenshots/03-conversation.jpg) | ![Settings](docs/screenshots/04-settings.jpg) |
| **Conversation** — persisted plan card + live turns | **Settings** — LLM connection, engine, security |
| ![Terminal](docs/screenshots/06-terminal.jpg) | ![Files](docs/screenshots/05-files.jpg) |
| **PTY web terminal** | **File browser** |
| ![Mobile chat](docs/screenshots/12-mobile-chat.jpg) | ![Mobile sidebar](docs/screenshots/13-mobile-sidebar.jpg) |
| **Mobile** — 390×844 phone viewport | **Mobile sidebar** — conversation list |

<details>
<summary><b>Full tour — all 13 screenshots</b></summary>

### First run & chat

| Setup | Workspace |
| --- | --- |
| ![Setup](docs/screenshots/01-setup.jpg) | ![Workspace](docs/screenshots/02-chat-main.jpg) |

First launch asks you to create the admin account (Argon2id-hashed, HttpOnly session cookie), then drops you into the obsidian workspace:

![Conversation](docs/screenshots/03-conversation.jpg)

### Settings & tools drawer

| Settings | Ops |
| --- | --- |
| ![Settings](docs/screenshots/04-settings.jpg) | ![Ops](docs/screenshots/08-ops.jpg) |

| Terminal | Files |
| --- | --- |
| ![Terminal](docs/screenshots/06-terminal.jpg) | ![Files](docs/screenshots/05-files.jpg) |

| Logs | Subagents |
| --- | --- |
| ![Logs](docs/screenshots/07-logs.jpg) | ![Subagents](docs/screenshots/09-subagents.jpg) |

### Workflows & power features

| Workflow builder | Command palette |
| --- | --- |
| ![Workflow builder](docs/screenshots/10-workflow-builder.jpg) | ![Command palette](docs/screenshots/11-command-palette.jpg) |

### Mobile

| Mobile chat | Mobile sidebar |
| --- | --- |
| ![Mobile chat](docs/screenshots/12-mobile-chat.jpg) | ![Mobile sidebar](docs/screenshots/13-mobile-sidebar.jpg) |

</details>

## Key Features

- **Single Closed-Source Windows `.exe`** — Compiled with LTO, stripped symbols, bundled SQLite (`rusqlite`), `rustls` (zero OpenSSL DLLs), and embedded static frontend assets (`rust-embed`). No Python, Docker, Node.js, or NSSM required.
- **Automatic Hardware Discovery** — Probes CPU cores, system RAM, GPU model & BIOS UMA VRAM (`HardwareInformation.qwMemorySize`), AMD **RDNA 3.5** (`gfx1150` Strix Point / `gfx1151` Strix Halo), Vulkan, and ROCm 6.2+/7.x runtimes.
- **Built-in `llama.cpp` Engine Installer & Supervisor** — Downloads the latest official Windows `ggml-org/llama.cpp` release (`win-vulkan-x64.zip` or `win-hip-radeon-x64.zip`), safely extracts it, and supervises `llama-server.exe` with health monitoring and log capture.
- **Built-in Model Manager & Downloader (Hugging Face Hub)** — Curated **32 GB RDNA 3.5** presets (Qwen MoE `UD-IQ4_XS`, `Q4_K_M`, `Q5_K_M`), Hub search, HTTP Range resumable downloads, reserved downloads/models vault, and lazy model loading with 30-minute idle unload.
- **Self-Optimizer & Live Benchmark** — Automatically computes optimal `llama-server` flags for your exact GPU memory budget and runs a live prefill/decode micro-benchmark (`/api/optimize/benchmark`).
- **Native Windows System Service** — Installs and runs both `llama-server.exe` and the Antigravity Web UI as a native Windows Service (`AgyLocalWin`) with auto-start on boot and crash recovery; Win32 Job Object guarantees child-process cleanup.
- **Antigravity Local Web v5.4.9 Parity** — the full web feature set ported natively:
  - **Native Rust agent runtime**: parallel tool calls by default, concurrent tool execution, unlimited steps per turn, persistent shells, background-command auto-wait, anti-looping detection, and leaked `<tool_call>` XML auto-recovery.
  - **Persistent plan-steps task cards** — live, restart- and compaction-surviving plan table with auto-start first step.
  - **Native subagents** with orchestrator-only delegation, parallel runs, and the Live Inspector (steer / retry / cancel / synthesize).
  - **Interactive `ask_user` question cards**, **`share_file` in-chat downloads**, **`update_steps` plan CRUD**, approval-gated file edits with backup-before-write, and workspace-confined file tools.
  - **Deterministic multi-step workflows** (levels in order, same-level steps in parallel, `{{prev}}` interpolation, templates, cron schedules, mid-flight steering).
  - **KV-prefix-stable context**: threshold-only compaction that pins the root request, preserves user messages verbatim, and reuses the warm prefix for turn-summary bookkeeping and LLM sidebar titles/summaries.
  - **Security hardening parity**: Argon2id auth, HttpOnly sessions, strict CSP, path-confinement on log/file APIs, SVG attachment sanitization, upload size caps, bounded caches, cron duplicate-trigger guard, and `panic=unwind`.

---

## Quick Start (Windows)

Download **`agy-local-win-x64.exe`** from the [v2.3.0 Release](../../releases/tag/v2.3.0) (or build from source), then run in PowerShell:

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

# Or double-click the .exe for the native WebView2 desktop window,
# or run headless on http://localhost:8090
.\agy-local-win-x64.exe serve --port 8090
```

Then open **http://localhost:8090** in your browser to create your admin password and start chatting. A `portable.flag` file (or `data/config.json`) next to the `.exe` switches the app to portable mode with all state under `./data`.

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
│   ├── main.rs             # CLI: app | serve | service | engine | model | optimize (--headless, --data-dir, --portable)
│   ├── config.rs           # AppConfig & EngineConfig (%LOCALAPPDATA%\AgyLocal or portable ./data)
│   ├── hardware.rs         # CPU, RAM, RDNA 3.5 (gfx1150/1151), UMA VRAM, Vulkan & ROCm probe
│   ├── engine.rs           # llama.cpp GitHub release downloader, safe zip extractor & supervisor
│   ├── models.rs           # RDNA 3.5 32GB presets, HF Hub search & HTTP Range resumable downloader
│   ├── optimizer.rs        # VRAM/KV budget calculator & live prefill/decode benchmark
│   ├── agent/              # Modular agent runtime (ported from agy-local-web v5.4.9)
│   │   ├── runner.rs       # Tool-calling loop: parallel calls, approvals, subagents, compaction
│   │   ├── llm.rs          # OpenAI-compatible SSE client + Gemini path
│   │   ├── transcript.rs   # Canonical KV-prefix transcript builder
│   │   ├── summaries.rs    # Sidebar titles/summaries + turn push summaries
│   │   ├── subagents.rs    # Orchestrator subagent lifecycle
│   │   ├── prompt.rs       # System prompts (chat visibility, plan hygiene, bookkeeping)
│   │   ├── sanitize.rs     # Leaked tag/tool-call sanitization
│   │   └── loop_detector.rs# Anti-looping detection for streamed output
│   ├── tools/              # Native agent tools: fs, shell (PowerShell), diff, plan_steps,
│   │   │                   # ask_user, share_file, leaked-call recovery, path confinement, policy
│   ├── db/                 # Bundled SQLite (WAL): schema, conversations, messages, auth,
│   │   │                   # workflows, schedules, subagents, library, recovery, backups
│   ├── server/             # Axum HTTP/SSE server + embedded obsidian Web UI (rust-embed):
│   │   │                   # auth, conversations, engine, ops, schedules, settings, subagents,
│   │   │                   # uploads, workflows, workspace, static assets, middleware
│   ├── desktop.rs          # Edge WebView2 native window shell
│   └── win_service.rs      # Native Windows Service SCM dispatcher & sc.exe installer
├── static/                 # Embedded Antigravity obsidian Web UI (modular js/ + css/)
├── scripts/capture_readme_screenshots.py  # Playwright README gallery capture
├── installer/agy-local-win.iss            # Inno Setup Windows Installer
└── tests/                  # integration + parity/security regression suites
```

---

## Building from Source

```bash
cargo test
cargo build --release
```

Pushing a version tag (`git tag -a v2.3.0 -m "v2.3.0" && git push origin v2.3.0`) automatically runs clippy + the full test suite on Linux and Windows MSVC, builds the stripped Windows x64 `.exe`, generates `SHA256SUMS.txt`, and publishes the GitHub Release via [`.github/workflows/release-windows.yml`](.github/workflows/release-windows.yml).

README screenshots can be regenerated on any platform with `scripts/capture_readme_screenshots.py` (builds a sandboxed instance against a scripted mock LLM — no GPU or production credentials needed).