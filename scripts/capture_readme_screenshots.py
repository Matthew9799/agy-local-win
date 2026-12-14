"""Capture README screenshots of agy-local-win via Playwright against the
Linux dev build of the same codebase (the win app is platform-agnostic Rust +
embedded static UI; only the WebView2 shell and Windows service bits are
win-only). Boots a sandboxed instance with a fresh temp data dir + scripted
mock LLM, completes first-run setup through the real form, seeds a demo
conversation, then walks the README surfaces.

Usage:
    cargo build --release
    python3 scripts/capture_readme_screenshots.py [out_dir]

Screenshots land in docs/screenshots/ as JPG.
"""

import json
import os
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]

import httpx
from playwright.sync_api import sync_playwright

RESULTS: list[tuple[str, str]] = []
PASSWORD = "Readme-Demo-123!"


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class _LLM(BaseHTTPRequestHandler):
    def log_message(self, *a):  # noqa: D102
        pass

    def _send(self, code, body: bytes, ctype="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        p = self.path.rstrip("/")
        if p.endswith("/models"):
            self._send(200, json.dumps({"data": [{"id": "mock-llm", "context_length": 131072}]}).encode())
        elif p.endswith(("/health", "/props")):
            self._send(200, b'{"status":"ok"}')
        else:
            self._send(404, b"{}")

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        raw = self.rfile.read(length)
        if not self.path.rstrip("/").endswith("/chat/completions"):
            self._send(404, b"{}")
            return
        try:
            req = json.loads(raw.decode())
        except Exception:
            req = {}
        if req.get("stream") is False:
            self._send(200, json.dumps({
                "choices": [{"message": {"content": "TITLE: Demo Conversation\nSUMMARY: Playwright README demo session."}}]
            }).encode())
            return
        chunks = [
            "Here is a quick overview of what this console can do:\n\n",
            "- **Built-in llama.cpp engine** with automatic hardware discovery\n",
            "- **Deterministic workflows** with parallel levels and templates\n",
            "- **Subagents** with a live inspector, plus native agent tools\n\n",
            "Everything you see here is the shipped UI, captured with Playwright.",
        ]
        cid = "chatcmpl-readme"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        for i, text in enumerate(chunks):
            delta = {"role": "assistant", "content": text} if i == 0 else {"content": text}
            payload = json.dumps({"id": cid, "object": "chat.completion.chunk",
                                  "choices": [{"delta": delta, "finish_reason": None}]})
            self.wfile.write(f"data: {payload}\n\n".encode())
        final = json.dumps({"id": cid, "object": "chat.completion.chunk",
                            "choices": [{"delta": {}, "finish_reason": "stop"}]})
        self.wfile.write(f"data: {final}\n\ndata: [DONE]\n\n".encode())


DEMO_CONV_ID = uuid.uuid4().hex[:12]


def seed_demo(db_path: Path, workspace: str):
    conn = sqlite3.connect(str(db_path), timeout=30)
    now = time.time()
    cols = [r[1] for r in conn.execute("PRAGMA table_info(conversations)")]
    if "workspace" in cols:
        conn.execute(
            "INSERT INTO conversations (id, title, workspace, summary, created_at, updated_at) "
            "VALUES (?, 'README demo session', ?, 'Playwright-captured demo conversation for the README gallery.', ?, ?)",
            (DEMO_CONV_ID, workspace, now, now),
        )
    else:
        conn.execute(
            "INSERT INTO conversations (id, title, summary, created_at, updated_at) "
            "VALUES (?, 'README demo session', 'Playwright-captured demo conversation for the README gallery.', ?, ?)",
            (DEMO_CONV_ID, now, now),
        )
    mcols = [r[1] for r in conn.execute("PRAGMA table_info(messages)")]
    tools_col = "tools_json" if "tools_json" in mcols else "tools"
    seg_col = "segments_json" if "segments_json" in mcols else "segments"
    usage_col = "usage_json" if "usage_json" in mcols else "usage"
    conn.execute(
        f"INSERT INTO messages (id, conversation_id, role, content, thoughts, {tools_col}, {seg_col}, {usage_col}, status, created_at) "
        "VALUES (?, ?, 'user', ?, '', '[]', '[]', '{}', 'done', ?)",
        (uuid.uuid4().hex[:12], DEMO_CONV_ID, "What can this app do? Show me a plan.", now - 60),
    )
    assistant = (
        "Here is the plan I would run for this workspace audit:\n\n"
        "| # | Step | Status |\n| --- | --- | --- |\n"
        "| 1 | Scan repo for secrets | done |\n"
        "| 2 | Audit dependency pins | running |\n"
        "| 3 | Draft hardening notes | pending |\n\n"
        "I also ran `cargo test` — the suite is green."
    )
    conn.execute(
        f"INSERT INTO messages (id, conversation_id, role, content, thoughts, {tools_col}, {seg_col}, {usage_col}, status, created_at) "
        "VALUES (?, ?, 'assistant', ?, 'Reviewing the request…', '[]', '[]', "
        "'{\"prompt_tokens\":1840,\"completion_tokens\":212}', 'done', ?)",
        (uuid.uuid4().hex[:12], DEMO_CONV_ID, assistant, now - 30),
    )
    conn.commit()
    conn.close()


def shot(page, out: Path, name: str, note: str = ""):
    path = out / f"{name}.png"
    page.screenshot(path=str(path), timeout=15000)
    RESULTS.append((name, note))
    print(f"[ok] {name} {note}", flush=True)


def safe(page, name, fn, note=""):
    try:
        fn()
    except Exception as e:  # noqa: BLE001
        print(f"[skip] {name}: {type(e).__name__}: {str(e)[:140]}", flush=True)


def main():
    out_dir = Path(sys.argv[1]) if len(sys.argv) > 1 else REPO / "docs" / "screenshots"
    out_dir.mkdir(parents=True, exist_ok=True)

    bin_path = REPO / "target" / "release" / "agy-local-win"
    if not bin_path.is_file():
        print("FATAL: build the release binary first (cargo build --release)")
        return 1

    tmp_root = Path(tempfile.mkdtemp(prefix="agy_win_readme_"))
    workspace = tmp_root / "workspace"
    workspace.mkdir(parents=True, exist_ok=True)
    port, llama_port = free_port(), free_port()
    llm = ThreadingHTTPServer(("127.0.0.1", llama_port), _LLM)
    threading.Thread(target=llm.serve_forever, daemon=True).start()

    env = os.environ.copy()
    env.update({
        "AGY_DATA_DIR": str(tmp_root / "data"),
        "AGY_HOST": "127.0.0.1",
        "AGY_PORT": str(port),
        "AGY_WORKSPACE": str(workspace),
        "RUST_LOG": "warn",
    })
    for k in ("LOCALAPPDATA", "USERPROFILE", "STRATA_HOST", "GEMINI_API_KEY",
              "LLM_PROVIDER", "LLM_BASE_URL", "LLM_API_KEY", "LLM_MODEL"):
        env.pop(k, None)
    (tmp_root / "data").mkdir(parents=True, exist_ok=True)

    proc = subprocess.Popen([str(bin_path), "--headless", "--data-dir", str(tmp_root / "data"),
                            "serve", "--port", str(port)],
                            cwd=str(tmp_root), env=env,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    base = f"http://127.0.0.1:{port}"
    deadline = time.time() + 25
    healthy = False
    while time.time() < deadline:
        try:
            if httpx.get(f"{base}/api/health", timeout=1.0).status_code == 200:
                healthy = True
                break
        except Exception:
            time.sleep(0.2)
    if not healthy:
        proc.kill()
        llm.shutdown()
        shutil.rmtree(tmp_root, ignore_errors=True)
        print("FATAL: server never became healthy")
        return 1

    # Locate the DB the app just created under the data dir and point the
    # LLM connection at the scripted mock (llama_host/llama_port default to
    # 127.0.0.1:8081 unless overridden via the llm_connection setting).
    db_path = next(tmp_root.rglob("*.db"), None)
    if db_path is None:
        proc.kill()
        llm.shutdown()
        shutil.rmtree(tmp_root, ignore_errors=True)
        print("FATAL: no sqlite db found under data dir")
        return 1
    conn = sqlite3.connect(str(db_path), timeout=30)
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value_json) VALUES ('llm_connection', ?)",
        (json.dumps({
            "type": "openai_compat",
            "label": "Mock LLM",
            "base_url": f"http://127.0.0.1:{llama_port}/v1",
            "model": "mock-llm",
            "api_key": "",
            "extra_headers": {},
        }),),
    )
    conn.commit()
    conn.close()

    try:
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)

            ctx = browser.new_context(viewport={"width": 1440, "height": 900}, device_scale_factor=2)
            page = ctx.new_page()

            # First-run setup + login view.
            page.goto(base, wait_until="domcontentloaded")
            page.wait_for_selector("#login-view:not(.hidden)", state="visible", timeout=15000)
            page.wait_for_timeout(600)
            safe(page, "01-setup", lambda: shot(page, out_dir, "01-setup", "first-run setup / login view"))

            # Complete first-run setup through the real form (creates admin).
            page.fill("#login-user", "admin")
            page.fill("#login-pass", PASSWORD)
            page.click("#login-form button[type=submit]")
            page.wait_for_selector("#app-view:not(.hidden)", state="visible", timeout=15000)
            page.wait_for_timeout(1200)

            safe(page, "02-chat-main", lambda: shot(page, out_dir, "02-chat-main", "desktop workspace"))

            # Seed a demo conversation after boot (server may cache the list).
            seed_demo(db_path, str(workspace))

            def open_conv():
                page.reload(wait_until="domcontentloaded")
                page.wait_for_selector("#app-view:not(.hidden)", timeout=15000)
                page.wait_for_timeout(1500)
                convs = page.locator("#conv-list > *")
                if convs.count() > 0:
                    convs.nth(0).click()
                    page.wait_for_timeout(1200)
                shot(page, out_dir, "03-conversation", "demo conversation")
            safe(page, "03-conversation", open_conv)

            def open_settings():
                page.evaluate("document.getElementById('btn-security')?.click()")
                page.wait_for_selector("#security-modal:not(.hidden)", timeout=5000)
                page.wait_for_timeout(700)
                shot(page, out_dir, "04-settings", "settings modal")
            safe(page, "04-settings", open_settings)
            page.keyboard.press("Escape")
            page.wait_for_timeout(400)

            def click_tab(tid):
                page.evaluate(f"""() => {{
                  document.getElementById('tools-drawer')?.classList.remove('hidden');
                  document.querySelector('.drawer-tabs [data-tab="{tid}"]')?.click();
                }}""")
                page.wait_for_timeout(1300)

            safe(page, "05-files", lambda: (click_tab("files"), shot(page, out_dir, "05-files", "file browser")))
            safe(page, "06-terminal", lambda: (click_tab("terminal"), page.wait_for_timeout(1200), shot(page, out_dir, "06-terminal", "web terminal")))
            safe(page, "07-logs", lambda: (click_tab("logs"), shot(page, out_dir, "07-logs", "log viewer")))
            safe(page, "08-ops", lambda: (click_tab("ops"), page.wait_for_timeout(1500), shot(page, out_dir, "08-ops", "ops panel")))
            safe(page, "09-subagents", lambda: (click_tab("subagents"), page.wait_for_timeout(1000), shot(page, out_dir, "09-subagents", "subagents panel")))

            def wf_builder():
                page.evaluate("document.getElementById('btn-workflow-new')?.click()")
                page.wait_for_timeout(1100)
                shot(page, out_dir, "10-workflow-builder", "workflow builder modal")
                page.keyboard.press("Escape")
                page.wait_for_timeout(300)
            safe(page, "10-workflow-builder", wf_builder)

            def palette():
                page.evaluate("document.getElementById('btn-cmd-palette')?.click()")
                page.wait_for_timeout(600)
                shot(page, out_dir, "11-command-palette", "command palette")
                page.keyboard.press("Escape")
                page.wait_for_timeout(300)
            safe(page, "11-command-palette", palette)

            # Mobile viewport (responsive layout).
            mctx = browser.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=3,
                                       is_mobile=True, has_touch=True)
            mpage = mctx.new_page()

            def mobile():
                mpage.goto(base, wait_until="domcontentloaded")
                mpage.wait_for_selector("#login-view:not(.hidden), #app-view:not(.hidden)", timeout=15000)
                if mpage.locator("#login-view:not(.hidden)").count() > 0:
                    mpage.fill("#login-user", "admin")
                    mpage.fill("#login-pass", PASSWORD)
                    mpage.click("#login-form button[type=submit]")
                mpage.wait_for_selector("#app-view:not(.hidden)", timeout=15000)
                mpage.wait_for_timeout(1500)
                shot(mpage, out_dir, "12-mobile-chat", "390x844 mobile viewport")
            safe(mpage, "12-mobile-chat", mobile)

            # Mobile sidebar
            def mobile_sidebar():
                mpage.evaluate("document.getElementById('btn-open-sidebar')?.click()")
                mpage.wait_for_timeout(900)
                shot(mpage, out_dir, "13-mobile-sidebar", "mobile conversation list")
            safe(mpage, "13-mobile-sidebar", mobile_sidebar)
            mctx.close()

            browser.close()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        llm.shutdown()
        shutil.rmtree(tmp_root, ignore_errors=True)

    print(f"\nCaptured: {len(RESULTS)}")
    for name, note in RESULTS:
        print(f"  {name}  {note}")
    return 0


if __name__ == "__main__":
    sys.exit(main())