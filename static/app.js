/* Antigravity Local Web UI v4 */
(() => {
  const state = {
    user: null,
    totpEnabled: false,
    geminiConfigured: false,
    conversations: [],
    activeConvId: null,
    messages: [],
    workspaces: ["/workspace"],
    defaultWorkspace: "/workspace",
    connection: null,
    profiles: [],
    providerPresets: {},
    hasMoreMessages: false,
    oldestMsgId: null,
    totalMessages: 0,
    promptHistoryIdx: -1,
    ptyRetries: 0,
    mcpCatalog: [],
    mcpScanDirs: [],
    selectedMcp: [],
    personas: [],
    templates: [],
    artifacts: [],
    attachments: [],
    queue: [],
    turnGen: 0,
    streaming: false,
    abortController: null,
    filesPath: "/workspace",
    previewPath: "",
    activeArtifact: null,
    logAbort: null,
    notifyEnabled: localStorage.getItem("agy_notify") === "1",
    groupByWorkspace: localStorage.getItem("agy_group_ws") === "1",
    previewText: "",
    previewBinary: false,
    autoScroll: true,
    progressTimer: null,
    searchTimer: null,
    ptyTerm: null,
    ptyFit: null,
    ptyWs: null,
    paletteItems: [],
    paletteIdx: 0,
    slashMatches: [],
    slashIdx: 0,
  };

  const SLASH_COMMANDS = [
    { cmd: "/help", args: "", desc: "List available slash commands and shortcuts" },
    { cmd: "/status", args: "", desc: "Show Strata engine, GPU VRAM/temp, and proxy status" },
    { cmd: "/context", args: "", desc: "Show current context window usage & KV cache stats" },
    { cmd: "/goal", args: "<task>", desc: "Run in thorough goal mode until fully verified" },
    { cmd: "/plan", args: "<task>", desc: "Explore and draft a step-by-step plan before editing" },
    { cmd: "/compact", args: "[note]", desc: "Summarize conversation into a fresh compacted session" },
    { cmd: "/diff", args: "", desc: "Show git status and diff for the active workspace" },
    { cmd: "/config", args: "", desc: "Show active session configuration" },
    { cmd: "/model", args: "[strata|gemini]", desc: "Inspect or switch active backend/model" },
    { cmd: "/agents", args: "", desc: "Open the Subagent Live Inspector drawer" },
    { cmd: "/clear", args: "", desc: "Start a fresh conversation (alias: /new)" },
    { cmd: "/new", args: "", desc: "Start a fresh conversation" },
    { cmd: "/wake", args: "", desc: "Send Wake-on-LAN magic packet to desktop" },
    { cmd: "/load", args: "", desc: "Load Strata model into GPU VRAM" },
    { cmd: "/unload", args: "", desc: "Unload Strata model from GPU VRAM" },
  ];

  const $ = (id) => document.getElementById(id);

  if ("serviceWorker" in navigator) {
    navigator.serviceWorker.register("/sw.js").catch(() => {});
  }
  if (window.mermaid) {
    window.mermaid.initialize({ startOnLoad: false, theme: "dark", securityLevel: "strict" });
  }

  // ------------------------------------------------------------------ Helpers
  function showToast(msg, ms = 3200) {
    const el = $("toast");
    el.textContent = msg;
    el.classList.remove("hidden");
    clearTimeout(showToast._t);
    showToast._t = setTimeout(() => el.classList.add("hidden"), ms);
  }

  let _sharedAudioCtx = null;
  function playChime() {
    try {
      const AudioCtor = window.AudioContext || window.webkitAudioContext;
      if (!AudioCtor) return;
      if (!_sharedAudioCtx || _sharedAudioCtx.state === "closed") {
        _sharedAudioCtx = new AudioCtor();
      }
      const ctx = _sharedAudioCtx;
      if (ctx.state === "suspended" && typeof ctx.resume === "function") ctx.resume().catch(() => {});
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.type = "sine";
      osc.frequency.setValueAtTime(660, ctx.currentTime);
      osc.frequency.exponentialRampToValueAtTime(880, ctx.currentTime + 0.12);
      gain.gain.setValueAtTime(0.08, ctx.currentTime);
      gain.gain.exponentialRampToValueAtTime(0.001, ctx.currentTime + 0.25);
      osc.connect(gain);
      gain.connect(ctx.destination);
      osc.start();
      osc.stop(ctx.currentTime + 0.26);
    } catch {}
  }

  function notifyTurnDone(preview) {
    if (!state.notifyEnabled) return;
    playChime();
    if (document.hidden && "Notification" in window && Notification.permission === "granted") {
      new Notification("Antigravity Local", { body: (preview || "Turn completed").slice(0, 140), icon: "/static/icon-192.svg" });
    }
  }

  async function api(path, opts = {}) {
    const isForm = opts.body instanceof FormData;
    const headers = isForm ? { ...(opts.headers || {}) } : { "Content-Type": "application/json", ...(opts.headers || {}) };
    const res = await fetch(path, { credentials: "same-origin", ...opts, headers });
    if (res.status === 401 && !path.startsWith("/api/auth/")) {
      showLogin();
      throw new Error("Session expired");
    }
    const text = await res.text();
    let data = null;
    try { data = text ? JSON.parse(text) : null; } catch { data = { raw: text }; }
    if (!res.ok) {
      const err = new Error((data && (data.detail || data.message)) || `HTTP ${res.status}`);
      err.data = data;
      err.status = res.status;
      throw err;
    }
    return data;
  }

  function escapeHtml(s) {
    return String(s ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function formatInline(s) {
    let t = escapeHtml(s);
    const inlineCodes = [];
    t = t.replace(/`([^`\n]+)`/g, (_, code) => {
      const idx = inlineCodes.length;
      inlineCodes.push(`<code>${code}</code>`);
      return `\u0000ICODE${idx}\u0000`;
    });
    t = t.replace(/\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/g, '<a href="$2" target="_blank" rel="noopener noreferrer">$1</a>');
    t = t.replace(/\*\*([^*\n]+)\*\*/g, "<strong>$1</strong>");
    t = t.replace(/~~([^~\n]+)~~/g, "<del>$1</del>");
    t = t.replace(/(^|[^*])\*([^*\n]+)\*/g, "$1<em>$2</em>");
    t = t.replace(/(^|[^a-zA-Z0-9_])_([^_\n]+)_(?=[^a-zA-Z0-9_]|$)/g, "$1<em>$2</em>");
    t = t.replace(/\u0000ICODE(\d+)\u0000/g, (_, idx) => inlineCodes[Number(idx)]);
    return t;
  }

  function stripMarkdownPreview(s, maxLen = 140) {
    return String(s || "")
      .replace(/```[\s\S]*?```/g, " ")
      .replace(/\*\*|__|[`#>~*]+/g, "")
      .replace(/\s+/g, " ")
      .trim()
      .slice(0, maxLen);
  }

  function splitTableRow(line) {
    let trimmed = line.trim();
    if (trimmed.startsWith("|")) trimmed = trimmed.slice(1);
    if (trimmed.endsWith("|")) trimmed = trimmed.slice(0, -1);
    return trimmed.split("|").map((c) => c.trim());
  }

  function isTableSeparator(line) {
    const t = line.trim();
    if (!t.includes("|") && !t.includes("-")) return false;
    const cells = splitTableRow(t);
    return cells.length >= 1 && cells.every((c) => /^:?-{3,}:?$/.test(c));
  }

  function parseTableAlignments(sepLine) {
    return splitTableRow(sepLine).map((c) => {
      const left = c.startsWith(":");
      const right = c.endsWith(":");
      if (left && right) return "center";
      if (right) return "right";
      return "left";
    });
  }

  function renderMarkdown(md, streaming = false) {
    if (!md) return "";
    const codeBlocks = [];
    const leakedToolBlocks = [];
    let raw = String(md).replace(/\r\n/g, "\n");
    if (streaming) {
      // Auto-close trailing unclosed fenced code block so streaming code doesn't flicker as headings/lists
      const fenceCount = (raw.match(/^```/gm) || []).length;
      if (fenceCount % 2 === 1) raw += "\n```";
    }
    let text = raw.replace(/```([a-zA-Z0-9_+-]*)[^\n]*\n([\s\S]*?)```/g, (_, lang, code) => {
      const idx = codeBlocks.length;
      codeBlocks.push({ lang: (lang || "text").toLowerCase(), code });
      return `\n\u0000CODE${idx}\u0000\n`;
    });
    // Contain any raw unparsed/truncated <tool_call> XML leaked into text
    text = text.replace(/<tool_call>[\s\S]*?(?:<\/tool_call>|$)/g, (match) => {
      const idx = leakedToolBlocks.length;
      const fnMatch = match.match(/<function=([^>\s]+)/);
      leakedToolBlocks.push({ fn: fnMatch ? fnMatch[1] : "tool", raw: match });
      return `\n\u0000LTOOL${idx}\u0000\n`;
    });

    const lines = text.split("\n");
    const out = [];
    let inUl = false;
    let inOl = false;

    const closeLists = () => {
      if (inUl) { out.push("</ul>"); inUl = false; }
      if (inOl) { out.push("</ol>"); inOl = false; }
    };

    for (let i = 0; i < lines.length; i++) {
      const line = lines[i];
      const trimmed = line.trim();
      if (/^\u0000(CODE|LTOOL)\d+\u0000$/.test(trimmed)) { closeLists(); out.push(trimmed); continue; }
      if (line.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
        closeLists();
        const headers = splitTableRow(line);
        const aligns = parseTableAlignments(lines[i + 1]);
        i += 2;
        const rows = [];
        while (i < lines.length && lines[i].trim() && lines[i].includes("|") && !/^\u0000CODE\d+\u0000$/.test(lines[i].trim())) {
          rows.push(splitTableRow(lines[i]));
          i++;
        }
        i--;
        const ths = headers.map((h, idx) => `<th style="text-align:${aligns[idx] || "left"}">${formatInline(h)}</th>`).join("");
        const trs = rows.map((r) => `<tr>${headers.map((_, idx) => `<td style="text-align:${aligns[idx] || "left"}">${formatInline(r[idx] ?? "")}</td>`).join("")}</tr>`).join("");
        out.push(`<div class="md-table-wrap"><table class="md-table"><thead><tr>${ths}</tr></thead><tbody>${trs}</tbody></table></div>`);
        continue;
      }
      if (/^([-*_])\1{2,}$/.test(trimmed)) { closeLists(); out.push("<hr />"); }
      else if (/^#{1,6}\s+(.+)/.test(line)) { closeLists(); const m = line.match(/^(#{1,6})\s+(.+)/); out.push(`<h${m[1].length}>${formatInline(m[2])}</h${m[1].length}>`); }
      else if (/^>\s?(.*)/.test(line)) {
        closeLists();
        const q = [];
        while (i < lines.length && /^>\s?(.*)/.test(lines[i])) { q.push(formatInline(lines[i].replace(/^>\s?/, ""))); i++; }
        i--;
        out.push(`<blockquote>${q.join("<br />")}</blockquote>`);
      }
      else if (/^\s*[-*+]\s+(.+)/.test(line)) { if (inOl) { out.push("</ol>"); inOl = false; } if (!inUl) { out.push("<ul>"); inUl = true; } out.push(`<li>${formatInline(line.replace(/^\s*[-*+]\s+/, ""))}</li>`); }
      else if (/^\s*\d+\.\s+(.+)/.test(line)) { if (inUl) { out.push("</ul>"); inUl = false; } if (!inOl) { out.push("<ol>"); inOl = true; } out.push(`<li>${formatInline(line.replace(/^\s*\d+\.\s+/, ""))}</li>`); }
      else if (!trimmed) { closeLists(); }
      else { closeLists(); out.push(`<p>${formatInline(line)}</p>`); }
    }
    closeLists();

    let html = out.join("\n");
    html = html.replace(/\u0000LTOOL(\d+)\u0000/g, (_, idxStr) => {
      const b = leakedToolBlocks[Number(idxStr)];
      if (!b) return "";
      return `<details class="leaked-tool-card"><summary><span>⚠ Truncated / unparsed tool call: <code class="mono">${escapeHtml(b.fn)}</code></span><span class="muted tiny">unparsed tool call</span></summary><pre class="tool-pre">${escapeHtml(b.raw)}</pre></details>`;
    });
    html = html.replace(/\u0000CODE(\d+)\u0000/g, (_, idxStr) => {
      const blk = codeBlocks[Number(idxStr)];
      if (blk.lang === "mermaid") {
        return `<div class="mermaid-wrap"><div class="mermaid">${escapeHtml(blk.code)}</div></div>`;
      }
      const cls = blk.lang && blk.lang !== "text" ? `language-${escapeHtml(blk.lang)}` : "";
      return `<div class="code-block"><div class="code-header"><span>${escapeHtml(blk.lang)}</span><button type="button" class="code-copy">Copy</button></div><pre><code class="${cls}">${escapeHtml(blk.code)}</code></pre></div>`;
    });
    return html;
  }

  const _loadedAssets = new Map();
  function loadScriptOnce(src) {
    if (_loadedAssets.has(src)) return _loadedAssets.get(src);
    const p = new Promise((resolve, reject) => {
      const s = document.createElement("script");
      s.src = src;
      s.async = true;
      s.onload = () => resolve();
      s.onerror = () => { _loadedAssets.delete(src); reject(new Error(`Failed to load ${src}`)); };
      document.head.appendChild(s);
    });
    _loadedAssets.set(src, p);
    return p;
  }
  function loadCssOnce(href) {
    if (_loadedAssets.has(href)) return _loadedAssets.get(href);
    const link = document.createElement("link");
    link.rel = "stylesheet";
    link.href = href;
    document.head.appendChild(link);
    const p = Promise.resolve();
    _loadedAssets.set(href, p);
    return p;
  }
  const scheduleIdle = window.requestIdleCallback || ((fn) => setTimeout(fn, 16));

  function enhanceRenderedMarkdown(container) {
    container.querySelectorAll(".code-copy").forEach((btn) => {
      if (btn.dataset.wired) return;
      btn.dataset.wired = "1";
      btn.addEventListener("click", async () => {
        const pre = btn.closest(".code-block")?.querySelector("pre");
        if (!pre) return;
        try { await navigator.clipboard.writeText(pre.innerText); btn.textContent = "Copied!"; setTimeout(() => (btn.textContent = "Copy"), 1500); }
        catch { showToast("Clipboard unavailable"); }
      });
    });
    const codeNodes = [...container.querySelectorAll("pre code:not([data-highlighted])")];
    if (codeNodes.length) {
      scheduleIdle(() => {
        const runHl = () => {
          if (!window.hljs) return;
          codeNodes.forEach((el) => {
            if (!el.isConnected || el.dataset.highlighted) return;
            try { window.hljs.highlightElement(el); el.dataset.highlighted = "1"; } catch {}
          });
        };
        if (window.hljs) runHl();
        else loadScriptOnce("/static/vendor/highlight.min.js").then(runHl).catch(() => {});
      });
    }
    const mermaidNodes = [...container.querySelectorAll(".mermaid:not([data-processed])")];
    if (mermaidNodes.length) {
      const runMermaid = () => {
        if (!window.mermaid) return;
        if (!window.__mermaidInit) {
          window.mermaid.initialize({ startOnLoad: false, theme: "dark", securityLevel: "strict" });
          window.__mermaidInit = true;
        }
        window.mermaid.run({ nodes: mermaidNodes }).catch(() => {});
      };
      if (window.mermaid) runMermaid();
      else loadScriptOnce("/static/vendor/mermaid.min.js").then(runMermaid).catch(() => {});
    }
  }

  function formatUsage(u) {
    if (!u || (!u.prompt_tokens && !u.completion_tokens)) return "";
    const parts = [];
    if (u.prompt_tokens != null) parts.push(`${u.prompt_tokens.toLocaleString()} in`);
    if (u.completion_tokens != null) parts.push(`${u.completion_tokens.toLocaleString()} out`);
    if (u.cache_n && u.prompt_tokens) parts.push(`${Math.round((u.cache_n / u.prompt_tokens) * 100)}% cache`);
    if (u.predicted_per_second) parts.push(`${Number(u.predicted_per_second).toFixed(1)} tok/s`);
    return parts.join(" · ");
  }

  function b64uToBuf(b64u) {
    const pad = "=".repeat((4 - (b64u.length % 4)) % 4);
    const bin = atob(b64u.replace(/-/g, "+").replace(/_/g, "/") + pad);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out.buffer;
  }

  function bufToB64u(buf) {
    const bytes = new Uint8Array(buf);
    let bin = "";
    for (const b of bytes) bin += String.fromCharCode(b);
    return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }

  async function registerPasskey() {
    if (!window.PublicKeyCredential) { showToast("Passkeys not supported on this browser"); return; }
    const devName = prompt("Name this passkey device (e.g. Matt's iPhone Face ID):", navigator.platform || "Face ID / Passkey");
    if (!devName) return;
    try {
      const opts = await api("/api/auth/passkey/register/options", { method: "POST" });
      opts.challenge = b64uToBuf(opts.challenge);
      opts.user.id = b64uToBuf(opts.user.id);
      if (opts.excludeCredentials) {
        opts.excludeCredentials = opts.excludeCredentials.map((c) => ({ ...c, id: b64uToBuf(c.id) }));
      }
      const cred = await navigator.credentials.create({ publicKey: opts });
      const payload = {
        id: cred.id,
        rawId: bufToB64u(cred.rawId),
        type: cred.type,
        response: {
          attestationObject: bufToB64u(cred.response.attestationObject),
          clientDataJSON: bufToB64u(cred.response.clientDataJSON),
          transports: cred.response.getTransports ? cred.response.getTransports() : [],
        },
      };
      await api("/api/auth/passkey/register/verify", {
        method: "POST",
        body: JSON.stringify({ name: devName, credential: payload }),
      });
      showToast("Passkey registered! You can now sign in with Face ID / Touch ID.");
      loadPasskeys();
    } catch (e) {
      if (e.name !== "NotAllowedError") showToast(`Passkey error: ${e.message}`, 4500);
    }
  }

  async function loginWithPasskey() {
    if (!window.PublicKeyCredential) { showToast("Passkeys not supported on this browser"); return; }
    $("login-error").classList.add("hidden");
    const username = $("login-user").value.trim() || "matt";
    try {
      const opts = await api("/api/auth/passkey/login/options", {
        method: "POST",
        body: JSON.stringify({ username }),
      });
      const challengeId = opts.challenge_id;
      delete opts.challenge_id;
      opts.challenge = b64uToBuf(opts.challenge);
      if (opts.allowCredentials) {
        opts.allowCredentials = opts.allowCredentials.map((c) => ({ ...c, id: b64uToBuf(c.id) }));
      }
      const cred = await navigator.credentials.get({ publicKey: opts });
      const payload = {
        id: cred.id,
        rawId: bufToB64u(cred.rawId),
        type: cred.type,
        response: {
          authenticatorData: bufToB64u(cred.response.authenticatorData),
          clientDataJSON: bufToB64u(cred.response.clientDataJSON),
          signature: bufToB64u(cred.response.signature),
          userHandle: cred.response.userHandle ? bufToB64u(cred.response.userHandle) : null,
        },
      };
      const res = await api("/api/auth/passkey/login/verify", {
        method: "POST",
        body: JSON.stringify({ username, challenge_id: challengeId, credential: payload }),
      });
      state.user = res.username;
      await bootApp();
    } catch (e) {
      if (e.name !== "NotAllowedError") {
        $("login-error").textContent = e.message;
        $("login-error").classList.remove("hidden");
      }
    }
  }

  async function loadPasskeys() {
    const list = $("passkeys-list");
    if (!list) return;
    const data = await api("/api/security/passkeys");
    list.innerHTML = "";
    const pks = data.passkeys || [];
    if (!pks.length) {
      list.innerHTML = '<div class="muted small">No passkeys registered yet. Click "+ Register this device" on your iPhone/Mac.</div>';
      return;
    }
    for (const p of pks) {
      const row = document.createElement("div");
      row.className = "session-row";
      row.innerHTML = `
        <div style="min-width:0">
          <div><strong>🔐 ${escapeHtml(p.name)}</strong></div>
          <div class="muted small">Added ${new Date(p.created_at * 1000).toLocaleDateString()}${p.last_used_at ? ` · Last used ${new Date(p.last_used_at * 1000).toLocaleDateString()}` : ""}</div>
        </div>
        <button class="btn btn-danger btn-xs btn-del-pk">Remove</button>
      `;
      row.querySelector(".btn-del-pk").addEventListener("click", async () => {
        await api(`/api/security/passkeys/${encodeURIComponent(p.id)}`, { method: "DELETE" });
        showToast("Passkey removed");
        loadPasskeys();
      });
      list.appendChild(row);
    }
  }

  // ------------------------------------------------------------------ Views & Lifecycle
  let _statusPollTimer = null;
  let _syncPollTimer = null;
  let _sessionEpoch = 0;

  function teardownApp() {
    _sessionEpoch += 1;
    if (_statusPollTimer) { clearInterval(_statusPollTimer); _statusPollTimer = null; }
    if (_syncPollTimer) { clearInterval(_syncPollTimer); _syncPollTimer = null; }
    if (typeof stopContextPolling === "function") stopContextPolling();
    if (typeof stopOrchPoll === "function") stopOrchPoll();
    if (typeof stopOrchTick === "function") stopOrchTick();
    if (typeof stopSubagentInspectorStream === "function") stopSubagentInspectorStream();
    if (typeof stopApprovalHeartbeat === "function") stopApprovalHeartbeat();
    if (typeof stopStartupProgress === "function") stopStartupProgress();
    if (typeof stopCompactionProgress === "function") stopCompactionProgress(false);
    if (typeof stopLogStream === "function") stopLogStream();
    if (state.abortController) { try { state.abortController.abort(); } catch {} state.abortController = null; }
    if (state.ptyWs) { try { state.ptyWs.close(); } catch {} state.ptyWs = null; }
  }

  function showLogin() {
    teardownApp();
    $("login-view").classList.remove("hidden");
    $("app-view").classList.add("hidden");
    if (window.PublicKeyCredential) $("btn-passkey-login").classList.remove("hidden");
    $("login-pass").focus();
  }
  function showApp() { $("login-view").classList.add("hidden"); $("app-view").classList.remove("hidden"); }
  function openSidebar() { $("sidebar").classList.add("open"); $("drawer-backdrop").classList.remove("hidden"); }
  function closeSidebar() { $("sidebar").classList.remove("open"); $("drawer-backdrop").classList.add("hidden"); }

  function urlBase64ToUint8Array(base64String) {
    const padding = "=".repeat((4 - (base64String.length % 4)) % 4);
    const base64 = (base64String + padding).replace(/-/g, "+").replace(/_/g, "/");
    const rawData = atob(base64);
    return Uint8Array.from([...rawData].map((c) => c.charCodeAt(0)));
  }

  async function syncPushUiState() {
    let subscribed = false;
    try {
      if ("serviceWorker" in navigator && "PushManager" in window) {
        const reg = await navigator.serviceWorker.ready;
        const sub = await reg.pushManager.getSubscription();
        subscribed = Boolean(sub);
      }
    } catch {}
    const badge = $("push-status-badge");
    const toggleBtn = $("btn-push-toggle");
    if (badge) {
      badge.textContent = subscribed ? "Active" : (state.notifyEnabled ? "Local only" : "Off");
      badge.className = "badge " + (subscribed ? "badge-green" : "");
    }
    if (toggleBtn) {
      toggleBtn.textContent = subscribed ? "🔕 Disable Push" : "🔔 Enable Push";
    }
    if (subscribed && !state.notifyEnabled) {
      state.notifyEnabled = true;
      localStorage.setItem("agy_notify", "1");
      updateNotifyButton();
    }
    return subscribed;
  }

  async function enableWebPush() {
    if (!("Notification" in window)) {
      showToast("Notifications not supported in this browser", 4000);
      return false;
    }
    const perm = Notification.permission === "granted" ? "granted" : await Notification.requestPermission();
    if (perm !== "granted") {
      showToast("Notification permission denied by browser", 4000);
      return false;
    }
    if ("serviceWorker" in navigator && "PushManager" in window) {
      try {
        const reg = await navigator.serviceWorker.ready;
        let sub = await reg.pushManager.getSubscription();
        if (!sub) {
          const { public_key } = await api("/api/push/vapid-public-key");
          sub = await reg.pushManager.subscribe({
            userVisibleOnly: true,
            applicationServerKey: urlBase64ToUint8Array(public_key),
          });
        }
        const subJson = sub.toJSON();
        await api("/api/push/subscribe", {
          method: "POST",
          body: JSON.stringify({ endpoint: subJson.endpoint, keys: subJson.keys }),
        });
        state.notifyEnabled = true;
        localStorage.setItem("agy_notify", "1");
        updateNotifyButton();
        await syncPushUiState();
        playChime();
        showToast("Push notifications enabled!");
        return true;
      } catch (e) {
        showToast(`Push subscribe fallback (${e.message})`, 4000);
      }
    }
    state.notifyEnabled = true;
    localStorage.setItem("agy_notify", "1");
    updateNotifyButton();
    await syncPushUiState();
    playChime();
    showToast("Browser notifications enabled");
    return true;
  }

  async function disableWebPush() {
    try {
      if ("serviceWorker" in navigator && "PushManager" in window) {
        const reg = await navigator.serviceWorker.ready;
        const sub = await reg.pushManager.getSubscription();
        if (sub) {
          await api("/api/push/unsubscribe", { method: "POST", body: JSON.stringify({ endpoint: sub.endpoint }) }).catch(() => {});
          await sub.unsubscribe().catch(() => {});
        }
      }
    } catch {}
    state.notifyEnabled = false;
    localStorage.setItem("agy_notify", "0");
    updateNotifyButton();
    await syncPushUiState();
    showToast("Push notifications disabled");
  }

  function updateNotifyButton() {
    const btn = $("btn-notify");
    btn.textContent = state.notifyEnabled ? "🔔" : "🔕";
    btn.classList.toggle("active", state.notifyEnabled);
  }

  function renderQueueBanner() {
    const banner = $("queue-banner");
    if (!state.queue.length) { banner.classList.add("hidden"); return; }
    $("queue-banner-text").textContent = `Steering queued (${state.queue.length}) — redirecting after current step: "${state.queue[0].slice(0, 60)}"`;
    banner.classList.remove("hidden");
  }

  // ------------------------------------------------------------------ Status & Provider Chrome
  function applyProviderChrome(ptype, label) {
    const isStrata = ptype === "strata";
    const shortLabels = {
      llama_cpp: "llama.cpp",
      ollama: "Ollama",
      lm_studio: "LM Studio",
      openai_compat: "OpenAI-API",
      strata: "Strata",
      gemini: "Gemini",
    };
    const badge = $("provider-badge");
    if (badge) badge.textContent = shortLabels[ptype] || label || "LLM";
    const primaryOpt = $("backend-select")?.querySelector('option[value="primary"]');
    if (primaryOpt) primaryOpt.textContent = `${shortLabels[ptype] || "Primary"} (Active)`;
    $("strata-controls-row")?.classList.toggle("hidden", !isStrata);
    $("btn-wake")?.classList.toggle("hidden", !isStrata);
    $("btn-load")?.classList.toggle("hidden", !isStrata);
    $("btn-unload")?.classList.toggle("hidden", !isStrata);
  }

  async function refreshStatus() {
    try {
      const st = await api("/api/status");
      state.geminiConfigured = Boolean(st.gemini_configured);
      const ptype = st.provider_type || "strata";
      const plabel = st.provider_label || st.engine || "LLM";
      applyProviderChrome(ptype, plabel);

      const dot = $("status-dot");
      const dotCls = "status-dot " + (st.desktop_reachable ? (st.loaded ? "online" : "standby") : "offline");
      dot.className = dotCls;
      const sideDot = $("sidebar-status-dot");
      if (sideDot) sideDot.className = dotCls;
      if (st.desktop_reachable) {
        if (ptype === "strata") {
          $("status-primary").textContent = `${st.model || "Strata"} · ${st.loaded ? "Loaded" : "Standby"}`;
          const gpu = st.gpu ? `${st.gpu.name} (${Math.round(st.gpu.used_mib)}/${Math.round(st.gpu.total_mib)} MiB · ${Math.round(st.gpu.temp_c)}°C)` : `${st.host}:${st.port}`;
          $("status-secondary").textContent = `Strata ${st.engine || ""} · ${gpu}`;
        } else {
          const ctxTxt = st.context_native ? ` · ${Math.round(st.context_native / 1024)}k ctx` : "";
          $("status-primary").textContent = `${st.model || plabel} · Ready`;
          $("status-secondary").textContent = `${plabel} · ${st.host || st.base_url || ""}${ctxTxt}`;
        }
      } else {
        $("status-primary").textContent = st.auth_error ? `${plabel} Auth Error` : `${plabel} Offline`;
        $("status-secondary").textContent = ptype === "strata"
          ? `${st.host}:${st.port} · Click Wake or open Settings (⚙️)`
          : `${st.base_url || st.host || "Unconfigured"} · Open Settings (⚙️) to configure`;
      }
      return st;
    } catch (e) {
      $("status-dot").className = "status-dot offline";
      const sideDotErr = $("sidebar-status-dot");
      if (sideDotErr) sideDotErr.className = "status-dot offline";
      $("status-primary").textContent = "Status unavailable";
      $("status-secondary").textContent = e.message;
      return null;
    }
  }

  // ------------------------------------------------------------------ Workspaces, Personas, Templates, MCP & Conversations
  function populateWorkspaces() {
    const sel = $("workspace-select");
    sel.innerHTML = "";
    for (const w of state.workspaces) {
      const opt = document.createElement("option");
      opt.value = w; opt.textContent = w; sel.appendChild(opt);
    }
    const customOpt = document.createElement("option");
    customOpt.value = "__custom__"; customOpt.textContent = "Custom path…"; sel.appendChild(customOpt);
  }

  function populatePersonas() {
    const sel = $("persona-select");
    const cur = sel.value || "default";
    sel.innerHTML = "";
    for (const p of state.personas) {
      const opt = document.createElement("option");
      opt.value = p.id; opt.textContent = p.name; sel.appendChild(opt);
    }
    if ([...sel.options].some((o) => o.value === cur)) sel.value = cur;
  }

  function renderTemplates() {
    const list = $("templates-list");
    list.innerHTML = "";
    for (const t of state.templates) {
      const row = document.createElement("div");
      row.className = "tpl-row";
      row.innerHTML = `<span class="truncate">${escapeHtml(t.name)}</span>${t.is_builtin ? "" : '<button class="conv-act-btn del" title="Delete">✕</button>'}`;
      row.addEventListener("click", (ev) => {
        if (ev.target.closest(".del")) return;
        $("prompt-input").value = t.prompt;
        $("templates-popover").classList.add("hidden");
        $("prompt-input").focus();
      });
      const del = row.querySelector(".del");
      if (del) {
        del.addEventListener("click", async (ev) => {
          ev.stopPropagation();
          await api(`/api/templates/${t.id}`, { method: "DELETE" });
          state.templates = state.templates.filter((x) => x.id !== t.id);
          renderTemplates();
        });
      }
      list.appendChild(row);
    }
  }

  function renderMcpList() {
    const badge = $("mcp-enabled-badge");
    if (!badge) return;
    const enabledCount = (state.mcpCatalog || []).filter((s) => s.enabled).length;
    badge.textContent = `${enabledCount} enabled`;
    badge.className = "badge " + (enabledCount > 0 ? "badge-green" : "");
  }

  function renderMcpTable() {
    const tbody = $("mcp-table-body");
    if (!tbody) return;
    const q = ($("mcp-search")?.value || "").trim().toLowerCase();
    const filter = $("mcp-filter")?.value || "all";
    const list = (state.mcpCatalog || []).filter((s) => {
      if (filter === "enabled" && !s.enabled) return false;
      if (filter === "disabled" && s.enabled) return false;
      if (!q) return true;
      const hay = `${s.id} ${s.name} ${s.description || ""} ${s.command || ""} ${(s.args || []).join(" ")} ${s.url || ""} ${s.source_path || ""}`.toLowerCase();
      return hay.includes(q);
    });
    tbody.innerHTML = "";
    if (!list.length) {
      tbody.innerHTML = `<tr><td colspan="6" class="muted small" style="text-align:center; padding:14px;">No MCP servers match. Click <strong>🔍 Scan Now</strong> or <strong>+ Add / Import</strong>.</td></tr>`;
      return;
    }
    for (const s of list) {
      const tr = document.createElement("tr");
      const endpoint = s.transport === "http" ? (s.url || "") : `${s.command || ""} ${(s.args || []).join(" ")}`.trim();
      tr.innerHTML = `
        <td><input type="checkbox" class="mcp-enable-chk" ${s.enabled ? "checked" : ""} /></td>
        <td>
          <div><strong>${escapeHtml(s.name || s.id)}</strong> <span class="muted tiny mono">${escapeHtml(s.id)}</span></div>
          ${s.description ? `<div class="muted tiny truncate" style="max-width:220px">${escapeHtml(s.description)}</div>` : ""}
        </td>
        <td><span class="badge">${escapeHtml(s.transport || "stdio")}</span></td>
        <td><code class="mcp-cmd mono tiny" title="${escapeHtml(endpoint)}">${escapeHtml(endpoint || "—")}</code></td>
        <td><span class="muted tiny">${escapeHtml(s.source || "manual")}</span></td>
        <td><button type="button" class="icon-btn btn-mcp-del" title="Remove">✕</button></td>
      `;
      tr.querySelector(".mcp-enable-chk").addEventListener("change", async (ev) => {
        try {
          const res = await api(`/api/mcp/servers/${encodeURIComponent(s.id)}`, {
            method: "PATCH",
            body: JSON.stringify({ enabled: ev.target.checked }),
          });
          state.mcpCatalog = res.servers || state.mcpCatalog;
          renderMcpList();
          showToast(`${s.name || s.id} ${ev.target.checked ? "enabled" : "disabled"}`);
        } catch (e) {
          ev.target.checked = !ev.target.checked;
          showToast(e.message, 4000);
        }
      });
      tr.querySelector(".btn-mcp-del").addEventListener("click", async () => {
        if (!confirm(`Remove MCP server "${s.name || s.id}"?`)) return;
        const res = await api(`/api/mcp/servers/${encodeURIComponent(s.id)}`, { method: "DELETE" });
        state.mcpCatalog = res.servers || [];
        renderMcpList();
        renderMcpTable();
        showToast("MCP server removed");
      });
      tbody.appendChild(tr);
    }
  }

  function renderMcpScanDirs() {
    const box = $("mcp-scan-dirs-list");
    if (!box) return;
    box.innerHTML = "";
    for (const d of state.mcpScanDirs || []) {
      const chip = document.createElement("span");
      chip.className = "mcp-dir-chip";
      chip.innerHTML = `<span>${escapeHtml(d)}</span><button type="button" title="Remove directory">✕</button>`;
      chip.querySelector("button").addEventListener("click", async () => {
        const next = (state.mcpScanDirs || []).filter((x) => x !== d);
        const res = await api("/api/mcp/scan-dirs", { method: "PUT", body: JSON.stringify({ dirs: next }) });
        state.mcpScanDirs = res.scan_dirs || [];
        renderMcpScanDirs();
      });
      box.appendChild(chip);
    }
  }

  async function loadMcpSettings(runScan = false) {
    try {
      const data = await api("/api/mcp/servers");
      state.mcpCatalog = data.servers || [];
      state.mcpScanDirs = data.scan_dirs || [];
      if (runScan) {
        const sc = await api("/api/mcp/scan", { method: "POST" });
        state.mcpCatalog = sc.servers || state.mcpCatalog;
        if ($("mcp-scan-status")) {
          $("mcp-scan-status").textContent = sc.added_count > 0
            ? `Imported ${sc.added_count} new MCP${sc.added_count > 1 ? "s" : ""}`
            : `Scanned ${sc.scanned_dirs?.length || 0} dirs (${sc.found_count || 0} found)`;
        }
        if (sc.added_count > 0) showToast(`Imported ${sc.added_count} new MCP server(s)!`);
      }
      renderMcpList();
      renderMcpTable();
      renderMcpScanDirs();
    } catch (e) {
      showToast(e.message, 4000);
    }
  }

  function getSelectedWorkspace() {
    const fallback = state.defaultWorkspace || state.workspaces[0] || "/workspace";
    const val = $("workspace-select").value;
    return val === "__custom__" ? ($("workspace-custom").value.trim() || fallback) : (val || fallback);
  }

  function setSelectedWorkspace(ws) {
    const sel = $("workspace-select");
    if (state.workspaces.includes(ws)) { sel.value = ws; $("workspace-custom").classList.add("hidden"); }
    else { sel.value = "__custom__"; $("workspace-custom").value = ws; $("workspace-custom").classList.remove("hidden"); }
    $("active-workspace-pill").textContent = ws;
    state.filesPath = ws;
  }

  function formatCompactAge(ts) {
    if (!ts) return "";
    const diffSec = Math.max(0, Math.floor(Date.now() / 1000 - Number(ts)));
    if (diffSec < 60) return "now";
    if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m`;
    if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}h`;
    return `${Math.floor(diffSec / 86400)}d`;
  }

  function syncTopbarTitle() {
    const el = $("topbar-conv-title");
    if (!el) return;
    const active = state.conversations.find((c) => c.id === state.activeConvId);
    el.textContent = (active && active.title) ? active.title : "New conversation";
  }

  function renderConvRow(c) {
    const item = document.createElement("div");
    const isActive = c.id === state.activeConvId;
    item.className = "conv-item" + (isActive ? " active" : "") + (c.running ? " is-running" : "");
    const age = formatCompactAge(c.updated_at || c.created_at);
    const rightMeta = c.running
      ? `<span class="conv-blue-dot" title="Running"></span>`
      : `<span class="conv-age">${escapeHtml(age)}</span>`;
    item.innerHTML = `
      <div class="conv-info">
        <div class="conv-title">${c.pinned ? `<span class="conv-pin-ico">📌</span>` : ""}${escapeHtml(c.title)}</div>
      </div>
      <div class="conv-right">${rightMeta}</div>
      <div class="conv-actions">
        <button class="conv-act-btn pin" title="${c.pinned ? "Unpin" : "Pin"}">📌</button>
        <button class="conv-act-btn ren" title="Rename">✎</button>
        <button class="conv-act-btn exp" title="Export Markdown">⤓</button>
        <button class="conv-act-btn del" title="Delete">✕</button>
      </div>
    `;
    item.addEventListener("click", (ev) => {
      if (ev.target.closest(".conv-actions")) return;
      selectConversation(c.id);
      closeSidebar();
    });
    item.querySelector(".pin").addEventListener("click", async (ev) => {
      ev.stopPropagation();
      const next = !c.pinned;
      await api(`/api/conversations/${c.id}`, { method: "PATCH", body: JSON.stringify({ pinned: next }) });
      c.pinned = next;
      await loadConversations($("conv-search").value);
    });
    item.querySelector(".ren").addEventListener("click", async (ev) => {
      ev.stopPropagation();
      const name = prompt("Rename conversation:", c.title);
      if (name && name.trim()) {
        await api(`/api/conversations/${c.id}`, { method: "PATCH", body: JSON.stringify({ title: name.trim() }) });
        c.title = name.trim();
        renderConversations();
      }
    });
    item.querySelector(".exp").addEventListener("click", (ev) => { ev.stopPropagation(); window.location.href = `/api/conversations/${c.id}/export`; });
    item.querySelector(".del").addEventListener("click", async (ev) => {
      ev.stopPropagation();
      await api(`/api/conversations/${c.id}`, { method: "DELETE" });
      state.conversations = state.conversations.filter((x) => x.id !== c.id);
      if (state.activeConvId === c.id) {
        state.activeConvId = state.conversations[0]?.id || null;
        if (state.activeConvId) await selectConversation(state.activeConvId);
        else { state.messages = []; renderMessages(); }
      }
      renderConversations();
    });
    return item;
  }

  function renderConversations() {
    syncTopbarTitle();
    const list = $("conv-list");
    list.innerHTML = "";
    if (!state.groupByWorkspace) {
      for (const c of state.conversations) list.appendChild(renderConvRow(c));
      return;
    }
    const pinned = state.conversations.filter((c) => c.pinned);
    const unpinned = state.conversations.filter((c) => !c.pinned);
    if (pinned.length) {
      const h = document.createElement("div");
      h.className = "ws-group-header";
      h.textContent = "📌 Pinned";
      list.appendChild(h);
      pinned.forEach((c) => list.appendChild(renderConvRow(c)));
    }
    const groups = new Map();
    for (const c of unpinned) {
      const ws = c.workspace || state.defaultWorkspace || "/workspace";
      if (!groups.has(ws)) groups.set(ws, []);
      groups.get(ws).push(c);
    }
    for (const [ws, items] of groups.entries()) {
      const h = document.createElement("div");
      h.className = "ws-group-header truncate";
      h.textContent = `📁 ${ws}`;
      list.appendChild(h);
      items.forEach((c) => list.appendChild(renderConvRow(c)));
    }
  }

  async function loadConversations(q = "") {
    const data = await api(q ? `/api/conversations?q=${encodeURIComponent(q)}` : "/api/conversations");
    state.conversations = data.conversations || [];
    renderConversations();
    if (!q && !state.activeConvId && state.conversations.length > 0) {
      await selectConversation(state.conversations[0].id);
    }
  }

  async function createNewConversation() {
    const data = await api("/api/conversations", {
      method: "POST",
      body: JSON.stringify({
        workspace: getSelectedWorkspace(),
        backend: $("backend-select").value,
        proxy_mode: $("proxy-select").value,
        persona_id: $("persona-select").value || "default",
        lightweight: $("toggle-lightweight").checked,
        allow_all_tools: $("toggle-allow-all").checked,
        allow_outside_reads: $("toggle-outside-reads").checked,
        review_file_edits: $("toggle-review-edits").checked,
        mcp_servers: state.selectedMcp,
      }),
    });
    const conv = data.conversation;
    state.conversations.unshift(conv);
    state.activeConvId = conv.id;
    state.messages = [];
    state.queue = [];
    state.artifacts = [];
    renderConversations();
    renderMessages();
    renderQueueBanner();
    $("active-workspace-pill").textContent = conv.workspace;
    updateContextPillFromMessages();
    closeSidebar();
    $("prompt-input").focus();
    return conv;
  }

  function renderProfilesUi() {
    const sel = $("profile-switcher");
    const list = $("conn-profiles-list");
    const block = $("conn-profiles-block");
    const profiles = state.profiles || [];
    if (sel) {
      if (profiles.length >= 2) {
        sel.innerHTML = `<option value="">Switch profile…</option>` + profiles.map((p) => `<option value="${escapeHtml(p.id)}">${escapeHtml(p.name)} (${escapeHtml(p.type)})</option>`).join("");
        sel.classList.remove("hidden");
      } else {
        sel.classList.add("hidden");
      }
    }
    if (list && block) {
      block.classList.toggle("hidden", !profiles.length);
      list.innerHTML = "";
      for (const p of profiles) {
        const row = document.createElement("div");
        row.className = "session-row";
        row.innerHTML = `
          <div style="min-width:0">
            <div><strong>${escapeHtml(p.name)}</strong> <span class="badge">${escapeHtml(p.type)}</span></div>
            <div class="muted tiny mono truncate">${escapeHtml(p.base_url || p.strata_host || p.model || "")}</div>
          </div>
          <div class="inline-row" style="gap:4px">
            <button type="button" class="btn btn-primary btn-xs btn-prof-use">Use</button>
            <button type="button" class="btn btn-danger btn-xs btn-prof-del">✕</button>
          </div>
        `;
        row.querySelector(".btn-prof-use").addEventListener("click", () => activateProfile(p.id));
        row.querySelector(".btn-prof-del").addEventListener("click", async () => {
          const res = await api(`/api/settings/profiles/${encodeURIComponent(p.id)}`, { method: "DELETE" });
          state.profiles = res.profiles || [];
          renderProfilesUi();
          showToast(`Deleted profile "${p.name}"`);
        });
        list.appendChild(row);
      }
    }
  }

  async function activateProfile(pid) {
    if (!pid) return;
    try {
      const res = await api(`/api/settings/profiles/${encodeURIComponent(pid)}/activate`, { method: "POST" });
      state.connection = res.connection;
      populateConnectionForm(res.connection);
      applyProviderChrome(res.connection.type, res.connection.label);
      refreshStatus();
      showToast(`Switched to "${res.profile_name}"`);
    } catch (e) {
      showToast(e.message, 4500);
    }
  }

  function saveBootCache() {
    try {
      if (!state.activeConvId || !state.conversations.length) return;
      const snap = {
        ts: Date.now(),
        conversations: state.conversations.slice(0, 30),
        activeConvId: state.activeConvId,
        messages: state.messages.slice(-20),
      };
      localStorage.setItem("agy_boot_cache_v1", JSON.stringify(snap));
    } catch {}
  }

  function restoreBootCache() {
    try {
      const raw = localStorage.getItem("agy_boot_cache_v1");
      if (!raw) return false;
      const snap = JSON.parse(raw);
      if (!snap || !snap.conversations?.length || Date.now() - (snap.ts || 0) > 86400000) return false;
      state.conversations = snap.conversations;
      state.activeConvId = snap.activeConvId;
      state.messages = snap.messages || [];
      renderConversations();
      renderMessages();
      updateContextPillFromMessages();
      return true;
    } catch { return false; }
  }

  function saveDraft(cid, text) {
    if (!cid) return;
    try {
      if (text) localStorage.setItem(`agy_draft_${cid}`, text);
      else localStorage.removeItem(`agy_draft_${cid}`);
    } catch {}
  }

  function restoreDraft(cid) {
    const inp = $("prompt-input");
    if (!inp || !cid) return;
    try {
      const d = localStorage.getItem(`agy_draft_${cid}`) || "";
      inp.value = d;
      inp.style.height = "auto";
      if (d) inp.style.height = Math.min(inp.scrollHeight, 180) + "px";
    } catch {}
  }

  let _selectConvSeq = 0;
  let _activeParentConvId = null;

  async function selectConversation(cid, prefetchedData = null, parentHint = null) {
    const mySeq = ++_selectConvSeq;
    if (state.abortController) { state.abortController.abort(); state.abortController = null; }
    setStreamingUi(false);
    const dock = $("approval-dock");
    if (dock) { dock.innerHTML = ""; dock.classList.add("hidden"); }
    $("orch-batch-pop")?.classList.add("hidden");
    const data = prefetchedData || await api(`/api/conversations/${cid}?limit=25`);
    if (mySeq !== _selectConvSeq) return; // stale response from superseded click
    const conv = data.conversation;
    state.activeConvId = conv.id;
    _activeParentConvId = parentHint || null;
    const cpBanner = $("child-parent-banner");
    if (cpBanner) {
      cpBanner.classList.toggle("hidden", !_activeParentConvId);
      if (_activeParentConvId) {
        $("child-parent-label").textContent = `⚡ Viewing subagent: ${conv.title || conv.id}`;
      }
    }
    try { localStorage.setItem("agy_last_cid", conv.id); } catch {}
    state.messages = data.messages || [];
    state.hasMoreMessages = Boolean(data.has_more);
    state.oldestMsgId = data.oldest_id || (state.messages[0]?.id || null);
    state.totalMessages = Number(data.total_messages || state.messages.length);
    state.promptHistoryIdx = -1;
    state.queue = data.queue || [];
    state.turnGen = Number(data.gen || 0);
    state.artifacts = data.artifacts || [];
    state.selectedMcp = [...(conv.mcp_servers || [])];
    setSelectedWorkspace(conv.workspace);
    $("backend-select").value = conv.backend === "gemini" ? "gemini" : "primary";
    $("proxy-select").value = conv.proxy_mode || "lms2-proxy";
    $("persona-select").value = conv.persona_id || "default";
    $("toggle-lightweight").checked = Boolean(conv.lightweight);
    $("toggle-allow-all").checked = Boolean(conv.allow_all_tools);
    $("toggle-outside-reads").checked = conv.allow_outside_reads == null ? true : Boolean(conv.allow_outside_reads);
    $("toggle-review-edits").checked = conv.review_file_edits == null ? true : Boolean(conv.review_file_edits);
    renderMcpList();
    renderConversations();
    renderMessages();
    renderQueueBanner();
    updateContextPillFromMessages();
    startContextPolling();
    refreshOrchBoard();
    restoreDraft(conv.id);
    saveBootCache();

    if (data.pending_approvals?.length) {
      data.pending_approvals.forEach((p) => showPendingApprovalInDock(p));
    }
    if (data.running) {
      reconnectLiveTurn(cid);
    }
  }

  async function syncActiveConvSettings() {
    if (!state.activeConvId) return;
    const ws = getSelectedWorkspace();
    $("active-workspace-pill").textContent = ws;
    try {
      const data = await api(`/api/conversations/${state.activeConvId}`, {
        method: "PATCH",
        body: JSON.stringify({
          workspace: ws,
          backend: $("backend-select").value,
          proxy_mode: $("proxy-select").value,
          persona_id: $("persona-select").value || "default",
          lightweight: $("toggle-lightweight").checked,
          allow_all_tools: $("toggle-allow-all").checked,
          allow_outside_reads: $("toggle-outside-reads").checked,
          review_file_edits: $("toggle-review-edits").checked,
          mcp_servers: state.selectedMcp,
        }),
      });
      const idx = state.conversations.findIndex((c) => c.id === state.activeConvId);
      if (idx >= 0) state.conversations[idx] = { ...state.conversations[idx], ...data.conversation };
      renderConversations();
    } catch (e) { showToast(e.message); }
  }

  function renderContextPill(usage) {
    const fill = $("context-bar-fill");
    const label = $("context-label");
    const meter = $("context-meter");
    if (!fill || !label || !meter || !usage) return;
    const used = Number(usage.prompt_tokens || 0);
    const ctx = Number(usage.context_native) || 262144;
    const pctRaw = ctx > 0 ? (used / ctx) * 100 : 0;
    const pctClamped = Math.max(0, Math.min(100, pctRaw));
    const widthPct = used > 0 ? Math.max(2, pctClamped) : 0;

    fill.style.width = `${widthPct.toFixed(1)}%`;
    fill.classList.remove("ctx-green", "ctx-yellow", "ctx-red");
    if (pctRaw >= 80) fill.classList.add("ctx-red");
    else if (pctRaw >= 55) fill.classList.add("ctx-yellow");
    else fill.classList.add("ctx-green");

    const usedStr = used >= 1000 ? `${(used / 1000).toFixed(1)}k` : String(used);
    const ctxStr = `${Math.round(ctx / 1024)}k`;
    const pctStr = pctRaw < 10 && used > 0 ? pctRaw.toFixed(1) : Math.round(pctRaw);
    const estPrefix = usage.estimated ? "~" : "";
    label.textContent = `${estPrefix}${usedStr} / ${ctxStr} (${pctStr}%)`;
    const cacheInfo = usage.cache_n && used ? ` · ${Math.round((usage.cache_n / used) * 100)}% KV cache` : "";
    const srcNote = usage.source && usage.source !== "message" ? ` · live: ${usage.source}` : "";
    meter.title = `Context: ${used.toLocaleString()} / ${ctx.toLocaleString()} tokens (${pctRaw.toFixed(1)}%)${cacheInfo}${srcNote}`;
  }

  function updateContextPillFromMessages() {
    const last = [...state.messages].reverse().find((m) => m.usage && m.usage.prompt_tokens);
    if (last) renderContextPill(last.usage);
  }

  // Live context tracking: poll the backend for real token counts (SDK session
  // -> usage log -> Strata native context) so the pill never freezes on stale
  // message usage. Runs on a shared interval and on demand after turns.
  let _ctxPollTimer = null;
  let _ctxLastFetch = 0;
  async function refreshLiveContext(force = false) {
    const cid = state.activeConvId;
    if (!cid) return;
    const now = Date.now();
    if (!force && now - _ctxLastFetch < 2500) return;
    _ctxLastFetch = now;
    try {
      const u = await api(`/api/conversations/${cid}/context`);
      if (state.activeConvId !== cid) return;
      renderContextPill(u);
    } catch {}
  }

  function startContextPolling() {
    stopContextPolling();
    refreshLiveContext(true);
    _ctxPollTimer = setInterval(() => {
      if (document.visibilityState !== "visible") return;
      refreshLiveContext();
    }, 5000);
  }

  function stopContextPolling() {
    if (_ctxPollTimer) { clearInterval(_ctxPollTimer); _ctxPollTimer = null; }
  }

  // ------------------------------------------------------------------ Attachments
  function renderAttachments() {
    const box = $("attach-chips");
    box.innerHTML = "";
    if (!state.attachments.length) { box.classList.add("hidden"); return; }
    box.classList.remove("hidden");
    state.attachments.forEach((a, idx) => {
      const chip = document.createElement("span");
      chip.className = "attach-chip";
      const thumb = a.is_image && a.preview_url ? `<img class="attach-thumb" src="${escapeHtml(a.preview_url)}" alt="" /> ` : "📎 ";
      chip.innerHTML = `<span>${thumb}${escapeHtml(a.name)} (${Math.ceil(a.size / 1024)} KB)</span><button type="button" title="Remove">✕</button>`;
      chip.querySelector("button").addEventListener("click", () => {
        state.attachments.splice(idx, 1);
        renderAttachments();
      });
      box.appendChild(chip);
    });
  }

  async function uploadAttachments(files) {
    for (const file of files) {
      const fd = new FormData();
      fd.append("file", file);
      try {
        const res = await api("/api/uploads", { method: "POST", body: fd });
        state.attachments.push(res);
      } catch (e) { showToast(`Upload failed (${file.name}): ${e.message}`); }
    }
    renderAttachments();
  }

  // ------------------------------------------------------------------ Messages Rendering
  function summarizeToolArgs(name, args) {
    if (!args || typeof args !== "object") return "";
    return (args.CommandLine || args.command || args.Path || args.path || args.query || args.url || Object.values(args).find((v) => typeof v === "string") || "").toString().slice(0, 90);
  }

  function isSubagentTool(t) {
    const n = String(t?.name || "").toLowerCase();
    return n === "invoke_subagent" || n === "run_workflow";
  }

  function roleClass(role) {
    const r = String(role || "").toLowerCase();
    if (r.includes("research")) return "role-researcher";
    if (r.includes("implement") || r.includes("code") || r.includes("edit")) return "role-implementer";
    if (r.includes("review") || r.includes("audit") || r.includes("verify")) return "role-reviewer";
    if (r.includes("plan") || r.includes("architect")) return "role-planner";
    return "role-worker";
  }

  function formatCompactToks(n) {
    const num = Number(n || 0);
    if (!num) return "";
    return num >= 1000 ? `${(num / 1000).toFixed(1)}k tok` : `${num} tok`;
  }

  function buildSubagentCardHtml(t, msgId = "", standalone = true) {
    const a = t.args || {};
    const typeName = String(a.TypeName || a.role || "agent").toLowerCase();
    const roleTitle = a.Role || a.title || (typeName.charAt(0).toUpperCase() + typeName.slice(1));
    const status = t.status || "done";
    const statusIcon = status === "done" ? "✓" : status === "error" ? "!" : status === "cancelled" ? "–" : "";
    const liveSub = status === "running"
      ? (t.stage || stripMarkdownPreview(a.Prompt || "Working…", 90))
      : stripMarkdownPreview(a.Prompt || t.result || "", 90);
    const metaItems = [];
    if (t.duration_s) metaItems.push(`${Math.max(1, Math.round(t.duration_s))}s`);
    if (t.tokens) metaItems.push(formatCompactToks(t.tokens));
    const metaHtml = metaItems.length ? `<span class="agent-card-meta">${escapeHtml(metaItems.join(" · "))}</span>` : "";
    const promptHtml = a.Prompt
      ? `<div class="agent-task-callout"><div class="agent-task-label">Delegated Task</div>${escapeHtml(a.Prompt)}</div>`
      : "";
    const reportHtml = t.result
      ? `<div class="agent-card-report md-body">${renderMarkdown(t.result, false)}</div>`
      : (t.error
        ? `<pre class="tool-pre" style="color:var(--red)">${escapeHtml(t.error)}</pre>`
        : (status === "running"
          ? `<div class="sub-insp-waiting"><span class="agent-state-dot running"></span><span>${escapeHtml(t.stage || "Subagent is working…")}</span></div>`
          : ""));
    const copyBtn = t.result
      ? `<button type="button" class="btn btn-ghost btn-xs" data-sub-copy="${escapeHtml(t.id)}">Copy report</button>`
      : "";
    const cls = `tool-card agent-card${standalone ? " standalone" : ""}${status === "running" ? " is-running" : ""}`;
    return `
      <details class="${cls}" data-tool-id="${escapeHtml(t.id)}" data-msg-id="${escapeHtml(msgId)}" ${t.truncated ? 'data-truncated="1"' : ""}>
        <summary>
          <span class="agent-state-dot ${escapeHtml(status)}">${statusIcon}</span>
          <span class="agent-role-pill ${roleClass(typeName)}">${escapeHtml(typeName)}</span>
          <span class="agent-card-main">
            <span class="agent-card-name">${escapeHtml(roleTitle)}</span>
            <span class="agent-card-sub${status === "running" ? " live" : ""}">${escapeHtml(liveSub)}</span>
          </span>
          <span class="agent-card-right">
            ${metaHtml}
            <button type="button" class="agent-inspect-btn" data-sub-inspect="${escapeHtml(t.id)}" title="Open in Agent Inspector">Inspect</button>
            <span class="agent-chevron">›</span>
          </span>
        </summary>
        <div class="agent-card-body">
          ${promptHtml}
          ${reportHtml}
          <div class="agent-card-footer">
            ${copyBtn}
            <button type="button" class="btn btn-ghost btn-xs" data-sub-inspect="${escapeHtml(t.id)}">Open in Inspector ↗</button>
          </div>
        </div>
      </details>
    `;
  }

  function buildSubagentGroupHtml(subTools, msgId = "") {
    if (subTools.length === 1) return buildSubagentCardHtml(subTools[0], msgId, true);
    const total = subTools.length;
    const running = subTools.filter((t) => t.status === "running").length;
    const done = subTools.filter((t) => t.status === "done").length;
    const totalToks = subTools.reduce((acc, t) => acc + Number(t.tokens || 0), 0);
    const maxDur = subTools.reduce((acc, t) => Math.max(acc, Number(t.duration_s || 0)), 0);
    const pct = total ? Math.round(((total - running) / total) * 100) : 100;
    const headTitle = running
      ? `Running ${running} of ${total} subagents`
      : `${total} parallel subagents`;
    const metaParts = [`${done}/${total} done`];
    if (totalToks) metaParts.push(formatCompactToks(totalToks));
    if (maxDur) metaParts.push(`${Math.max(1, Math.round(maxDur))}s`);
    const branchSvg = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="18" cy="18" r="3"/><circle cx="6" cy="6" r="3"/><path d="M6 21V9a9 9 0 0 0 9 9"/></svg>`;
    return `
      <div class="agent-group${running ? " is-running" : ""}">
        <div class="agent-group-head">
          <span class="agent-group-title"><span class="agent-group-icon">${branchSvg}</span>${escapeHtml(headTitle)}</span>
          <span class="agent-group-meta">${escapeHtml(metaParts.join(" · "))}</span>
          ${running ? `<div class="agent-group-progress"><div class="agent-group-progress-fill" style="width:${Math.max(12, pct)}%"></div></div>` : ""}
        </div>
        ${subTools.map((t) => buildSubagentCardHtml(t, msgId, false)).join("")}
      </div>
    `;
  }

  function fileIconForPath(p) {
    const s = String(p || "").toLowerCase();
    if (s.endsWith(".py")) return "🐍";
    if (s.endsWith(".js") || s.endsWith(".mjs") || s.endsWith(".ts") || s.endsWith(".tsx")) return "📜";
    if (s.endsWith(".css") || s.endsWith(".scss")) return "🎨";
    if (s.endsWith(".html") || s.endsWith(".htm")) return "🌐";
    if (s.endsWith(".md")) return "📝";
    if (s.endsWith(".json") || s.endsWith(".yml") || s.endsWith(".yaml")) return "⚙️";
    if (s.endsWith(".sh")) return "💻";
    return "📄";
  }

  function buildStepsCardHtml(steps, opts = {}) {
    if (!Array.isArray(steps) || !steps.length) return "";
    const isLive = opts.isLive !== false;
    const finalStatus = String(opts.finalStatus || "done").toLowerCase();
    const rows = steps.map((s) => {
      let st = String(s.status || "pending").toLowerCase();
      if (!isLive && st === "in_progress") {
        st = (finalStatus === "error" || finalStatus === "cancelled") ? "failed" : "done";
      }
      const title = escapeHtml(String(s.title || ""));
      let icon = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/></svg>`;
      if (st === "in_progress") {
        icon = `<span class="agy-step-dots" aria-label="In progress"><span></span><span></span><span></span><span></span></span>`;
      } else if (st === "done") {
        icon = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/><path d="M5.2 8.2L7.1 10.1L10.9 6.2" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>`;
      } else if (st === "failed") {
        icon = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/><path d="M5.8 5.8L10.2 10.2M10.2 5.8L5.8 10.2" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>`;
      } else if (st === "skipped") {
        icon = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/><path d="M5.5 8H10.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>`;
      }
      return `<div class="agy-steps-row is-${escapeHtml(st)}"><span class="agy-steps-icon">${icon}</span><span class="agy-steps-title" title="${title}">${title}</span></div>`;
    }).join("");
    return `<div class="agy-steps-card" role="list" aria-label="Plan progress">${rows}</div>`;
  }

  function formatActivityToolRowHtml(t, msgId = "") {
    if (isSubagentTool(t)) return buildSubagentCardHtml(t, msgId, true);
    const n = String(t.name || "").toLowerCase();
    const a = t.args || {};
    const status = t.status || "done";
    const rawPath = String(a.Path || a.path || a.file_path || a.AbsolutePath || a.TargetFile || "");
    const baseName = rawPath ? rawPath.split("/").pop() : "";
    const sl = a.StartLine ?? a.start_line;
    const el = a.EndLine ?? a.end_line;
    const lineRange = (sl != null && el != null) ? `#L${sl}-${el}` : (sl != null ? `#L${sl}` : "");
    let verb = t.name;
    let icon = "";
    let target = summarizeToolArgs(t.name, a);
    if (n === "view_file" || n === "read_file") {
      verb = "Analyzed";
      icon = fileIconForPath(rawPath);
      target = baseName || rawPath;
    } else if (n === "edit_file" || n === "replace_file_content") {
      verb = "Edited";
      icon = fileIconForPath(rawPath);
      target = baseName || rawPath;
    } else if (n === "create_file" || n === "write_file") {
      verb = "Created";
      icon = fileIconForPath(rawPath);
      target = baseName || rawPath;
    } else if (n === "run_command") {
      verb = "Ran";
      target = String(a.toolSummary || a.CommandLine || a.command || "").slice(0, 68);
    } else if (n === "search_dir" || n === "grep_search") {
      verb = "Searched";
      target = String(a.Query || a.query || a.pattern || baseName || "");
    } else if (n === "list_dir" || n === "find_file") {
      verb = "Listed";
      target = baseName || rawPath || String(a.pattern || "");
    }
    const argsJson = JSON.stringify(a, null, 2);
    const truncNote = t.truncated ? ` <span class="muted tiny">(preview of ${Math.round((t.full_size || 0) / 1024)} KB)</span>` : "";
    const resHtml = t.result ? `<div class="muted tiny" style="margin-top:6px;">Output${truncNote}</div><pre class="tool-pre tool-result-pre">${escapeHtml(t.result)}</pre>` : "";
    const errHtml = t.error ? `<div class="muted tiny" style="margin-top:6px;">Error</div><pre class="tool-pre" style="color:var(--red)">${escapeHtml(t.error)}</pre>` : "";
    const spinDot = status === "running" ? `<span class="agent-state-dot running" style="width:12px;height:12px;"></span>` : "";
    return `
      <details class="tool-card agy-act-row" data-tool-id="${escapeHtml(t.id)}" data-msg-id="${escapeHtml(msgId)}" ${t.truncated ? 'data-truncated="1"' : ""}>
        <summary>
          ${spinDot}
          <span class="agy-act-verb">${escapeHtml(verb)}</span>
          ${icon ? `<span class="agy-act-file-icon">${icon}</span>` : ""}
          <span class="agy-act-target">${escapeHtml(target)}</span>
          ${lineRange ? `<span class="agy-act-lines">${escapeHtml(lineRange)}</span>` : ""}
          <span class="agy-act-chev">›</span>
        </summary>
        <div class="agy-act-detail">
          <div class="muted tiny">Arguments</div>
          <pre class="tool-pre">${escapeHtml(argsJson)}</pre>
          ${resHtml}${errHtml}
        </div>
      </details>
    `;
  }

  function buildToolCardHtml(t, msgId = "") {
    return formatActivityToolRowHtml(t, msgId);
  }

  function renderMessageNode(m, index) {
    const row = document.createElement("div");
    row.className = `msg-row ${m.role}`;
    row.dataset.msgId = m.id || "";

    if (m.role === "user") {
      row.innerHTML = `<div class="msg-bubble user">${escapeHtml(m.content)}</div><div class="msg-actions"><button type="button" class="btn btn-ghost btn-xs act-fork">⑂ Edit &amp; Fork</button></div>`;
      row.querySelector(".act-fork").addEventListener("click", async () => {
        if (state.streaming || !state.activeConvId) return;
        const data = await api(`/api/conversations/${state.activeConvId}/fork`, { method: "POST", body: JSON.stringify({ up_to_message_id: m.id }) });
        state.conversations.unshift(data.conversation);
        await selectConversation(data.conversation.id);
        $("prompt-input").value = m.content;
        $("prompt-input").focus();
        showToast("Forked conversation — edit and send!");
      });
      return row;
    }

    const wrap = document.createElement("div");
    wrap.className = "msg-assistant";

    const actList = document.createElement("div");
    actList.className = "agy-act-list";
    let anyActive = m.status === "streaming";
    let subCount = 0;
    let toolCount = 0;
    let lastActionLabel = "";

    if (m.thoughts) {
      const det = document.createElement("details");
      det.className = "thought-card agy-act-row";
      det.innerHTML = `<summary><span class="agy-act-verb">Thought</span><span class="agy-act-target muted">${m.thoughts.length} chars</span><span class="agy-act-chev">›</span></summary><div class="agy-act-detail"><div class="thought-body" style="white-space:pre-wrap;color:#9ca3af;">${escapeHtml(m.thoughts)}</div></div>`;
      actList.appendChild(det);
    }

    const timeline = document.createElement("div");
    timeline.className = "msg-timeline";
    const toolMap = new Map((m.tools || []).map((t) => [t.id, t]));
    let latestSteps = null;

    if (m.segments && m.segments.length) {
      let pendingSubs = [];
      const flushSubGroup = () => {
        if (!pendingSubs.length) return;
        subCount += pendingSubs.length;
        if (pendingSubs.some((x) => x.status === "running")) anyActive = true;
        const tmp = document.createElement("div");
        tmp.innerHTML = buildSubagentGroupHtml(pendingSubs, m.id || "").trim();
        if (tmp.firstElementChild) actList.appendChild(tmp.firstElementChild);
        pendingSubs = [];
      };
      for (const seg of m.segments) {
        if (seg.type === "steps" && Array.isArray(seg.steps) && seg.steps.length) {
          latestSteps = seg.steps;
          continue;
        }
        if (seg.type === "tool") {
          const t = toolMap.get(seg.tool_id);
          if (t && String(t.name || "").toLowerCase() === "update_steps") continue;
          if (t && isSubagentTool(t)) {
            pendingSubs.push(t);
            continue;
          }
          flushSubGroup();
          if (t) {
            toolCount += 1;
            if (t.status === "running") anyActive = true;
            const rawP = String((t.args && (t.args.Path || t.args.path || t.args.file_path)) || "");
            if (rawP) lastActionLabel = `Reading ${rawP.split("/").pop()}`;
            else if (String(t.name || "").toLowerCase() === "run_command") {
              const cmdHint = String((t.args && (t.args.toolSummary || t.args.CommandLine || t.args.command)) || "command").slice(0, 36);
              lastActionLabel = `Ran ${cmdHint}`;
            } else if (t.name) lastActionLabel = `Ran ${t.name}`;
            const tmp = document.createElement("div");
            tmp.innerHTML = buildToolCardHtml(t, m.id || "").trim();
            if (tmp.firstElementChild) actList.appendChild(tmp.firstElementChild);
          }
        } else if (seg.type === "approval") {
          flushSubGroup();
          const det = document.createElement("details");
          const ok = Boolean(seg.approved);
          det.className = `approval-record ${ok ? "approved" : "denied"}`;
          const isEdit = seg.kind === "file_edit";
          const targetPath = (seg.args && (seg.args.path || seg.args.Path || seg.args.TargetFile || seg.args.file_path)) || "";
          const statusTxt = seg.timeout ? "Timed out" : (ok ? "✓ Approved" : "✕ Denied");
          const label = isEdit
            ? `📝 File Save: <code class="mono">${escapeHtml(seg.name || "edit")}</code>${targetPath ? ` · <code class="mono">${escapeHtml(targetPath)}</code>` : ""}`
            : `🔐 Tool Approval: <code class="mono">${escapeHtml(seg.name || "tool")}</code>`;
          det.innerHTML = `
            <summary><span>${label}</span><span class="badge ${ok ? "badge-green" : ""}">${statusTxt}</span></summary>
            <pre class="tool-pre" style="margin-top:6px">${escapeHtml(JSON.stringify(seg.args || {}, null, 2))}</pre>
          `;
          actList.appendChild(det);
        } else if (seg.type === "text" && seg.text) {
          flushSubGroup();
          const mdDiv = document.createElement("div");
          mdDiv.className = "md-body";
          mdDiv.innerHTML = renderMarkdown(seg.text);
          enhanceRenderedMarkdown(mdDiv);
          timeline.appendChild(mdDiv);
        }
      }
      flushSubGroup();
    } else {
      if (m.tools && m.tools.length) {
        for (const t of m.tools) {
          toolCount += 1;
          if (t.status === "running") anyActive = true;
          const tmp = document.createElement("div");
          tmp.innerHTML = buildToolCardHtml(t, m.id || "").trim();
          if (tmp.firstElementChild) actList.appendChild(tmp.firstElementChild);
        }
      }
      if (m.content || m.status !== "streaming") {
        const mdDiv = document.createElement("div");
        mdDiv.className = "md-body";
        mdDiv.innerHTML = renderMarkdown(m.content || (m.status === "streaming" ? "" : "_(empty response)_"));
        enhanceRenderedMarkdown(mdDiv);
        timeline.appendChild(mdDiv);
      }
    }

    if (latestSteps && latestSteps.length) {
      const stTmp = document.createElement("div");
      stTmp.innerHTML = buildStepsCardHtml(latestSteps, {
        isLive: m.status === "streaming",
        finalStatus: m.status || "done",
      }).trim();
      if (stTmp.firstElementChild) wrap.appendChild(stTmp.firstElementChild);
    }

    if (actList.children.length) {
      if (anyActive) {
        const w = document.createElement("div");
        w.className = "agy-working-line";
        w.innerHTML = `<span class="agy-thought-shimmer">Working</span>`;
        actList.appendChild(w);
      }
      const actDet = document.createElement("details");
      actDet.className = `agy-activity${anyActive ? " is-live" : ""}`;
      const summaryLabel = anyActive
        ? (lastActionLabel || (subCount ? `Running ${subCount} subagents` : "Working"))
        : (subCount
          ? `Delegated to ${subCount} subagent${subCount > 1 ? "s" : ""}${toolCount ? ` · ${toolCount} step${toolCount > 1 ? "s" : ""}` : ""}`
          : (lastActionLabel || (toolCount ? `Completed ${toolCount} step${toolCount > 1 ? "s" : ""}` : "Thought process")));
      const secs = (m.usage && m.usage.secs) ? `${Math.round(m.usage.secs)}s` : "";
      actDet.innerHTML = `<summary><span class="agy-activity-title">${escapeHtml(summaryLabel)}</span>${secs ? `<span class="agy-activity-time">${escapeHtml(secs)}</span>` : ""}<span class="agy-activity-chev">›</span></summary>`;
      actDet.appendChild(actList);
      wrap.appendChild(actDet);
    }
    wrap.appendChild(timeline);

    if (m.status !== "streaming") {
      wrap.appendChild(buildAssistantFooter(m, index));
    }

    row.appendChild(wrap);
    return row;
  }

  function buildAssistantFooter(m, index) {
    const footer = document.createElement("div");
    footer.className = "msg-footer";
    const usageTxt = formatUsage(m.usage);
    const isLast = index === state.messages.length - 1;
    const isErr = m.status === "error";
    footer.innerHTML = `
      <div class="msg-actions">
        <button type="button" class="btn btn-ghost btn-xs act-copy">Copy MD</button>
        <button type="button" class="btn btn-ghost btn-xs act-artifact">★ Save Artifact</button>
        ${isLast ? `<button type="button" class="btn btn-ghost btn-xs act-regen">${isErr ? "↻ Retry" : "↻ Regenerate"}</button>` : ""}
      </div>
      ${usageTxt ? `<span class="usage-pill">${escapeHtml(usageTxt)}</span>` : ""}
    `;
    footer.querySelector(".act-copy").addEventListener("click", async () => {
      await navigator.clipboard.writeText(m.content || "").catch(() => {});
      showToast("Copied Markdown");
    });
    footer.querySelector(".act-artifact").addEventListener("click", async () => {
      if (!state.activeConvId) return;
      const firstLine = (m.content || "").split("\n").find((l) => l.trim())?.replace(/^#+\s*/, "").slice(0, 60) || "Saved Output";
      const title = prompt("Artifact title:", firstLine);
      if (!title) return;
      await api("/api/artifacts", { method: "POST", body: JSON.stringify({ conversation_id: state.activeConvId, title, content: m.content || "" }) });
      showToast("Saved to Artifacts!");
      loadArtifacts();
    });
    const regenBtn = footer.querySelector(".act-regen");
    if (regenBtn) {
      regenBtn.addEventListener("click", async () => {
        if (state.streaming || !state.activeConvId) return;
        const res = await api(`/api/conversations/${state.activeConvId}/regenerate`, { method: "POST" });
        state.messages = res.messages || [];
        renderMessages();
        await sendPrompt(res.prompt);
      });
    }
    return footer;
  }

  function finalizeAssistantRow(row, m, index) {
    if (!row || !row.isConnected) return;
    row.dataset.msgId = m.id || "";
    const wrap = row.querySelector(".msg-assistant");
    if (!wrap) return;

    const thoughtSummary = wrap.querySelector(".thought-card > summary span:first-child");
    if (thoughtSummary) thoughtSummary.textContent = "Thinking";

    // Run syntax highlighting & mermaid once cleanly at turn end
    wrap.querySelectorAll(".md-body").forEach((el) => {
      if (!el.dataset.enhanced) {
        enhanceRenderedMarkdown(el);
        el.dataset.enhanced = "1";
      }
    });

    // Ensure at least an empty indicator if nothing was produced
    const tl = wrap.querySelector(".msg-timeline");
    if (tl && !tl.children.length && !m.content && (!m.tools || !m.tools.length)) {
      const mdDiv = document.createElement("div");
      mdDiv.className = "md-body";
      mdDiv.innerHTML = renderMarkdown("_(empty response)_");
      tl.appendChild(mdDiv);
    }

    // Remove Regenerate from previous assistant messages so only the latest has it
    const box = $("messages");
    box?.querySelectorAll(".msg-row.assistant .act-regen").forEach((b) => {
      if (!row.contains(b)) b.remove();
    });

    wrap.querySelector(".msg-footer")?.remove();
    wrap.appendChild(buildAssistantFooter(m, index));
  }

  const INITIAL_RENDER_WINDOW = 20;

  function renderMessages(showAll = false) {
    const box = $("messages");
    const empty = $("empty-state");
    box.querySelectorAll(".msg-row, .load-earlier-btn").forEach((n) => n.remove());
    if (!state.messages.length) { empty.classList.remove("hidden"); return; }
    empty.classList.add("hidden");
    const total = state.messages.length;
    const startIdx = (!showAll && total > INITIAL_RENDER_WINDOW) ? (total - INITIAL_RENDER_WINDOW) : 0;
    const frag = document.createDocumentFragment();
    const serverRemaining = state.hasMoreMessages ? Math.max(1, state.totalMessages - total) : 0;
    const hiddenCount = startIdx + serverRemaining;
    if (hiddenCount > 0) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "btn btn-ghost btn-sm load-earlier-btn";
      btn.style.cssText = "align-self:center; margin:4px auto 8px;";
      btn.textContent = `▲ Load earlier messages (${hiddenCount} older)`;
      let localStartIdx = startIdx;
      btn.addEventListener("click", async () => {
        const prevHeight = box.scrollHeight;
        const prevTop = box.scrollTop;
        if (localStartIdx > 0) {
          const olderFrag = document.createDocumentFragment();
          for (let i = 0; i < localStartIdx; i++) olderFrag.appendChild(renderMessageNode(state.messages[i], i));
          btn.after(olderFrag);
          localStartIdx = 0;
          box.scrollTop = prevTop + (box.scrollHeight - prevHeight);
          const serverRem = Math.max(0, state.totalMessages - state.messages.length);
          if (state.hasMoreMessages && serverRem > 0) {
            btn.textContent = `▲ Load earlier messages (${serverRem} older)`;
          } else {
            btn.remove();
          }
          return;
        }
        if (state.hasMoreMessages && state.activeConvId && state.oldestMsgId) {
          btn.disabled = true;
          btn.textContent = "Loading earlier messages…";
          try {
            const page = await api(`/api/conversations/${state.activeConvId}?limit=25&before=${encodeURIComponent(state.oldestMsgId)}`);
            const older = page.messages || [];
            if (older.length) {
              state.messages = [...older, ...state.messages];
              state.hasMoreMessages = Boolean(page.has_more);
              state.oldestMsgId = page.oldest_id || state.messages[0]?.id;
              const olderFrag = document.createDocumentFragment();
              older.forEach((om, idx) => olderFrag.appendChild(renderMessageNode(om, idx)));
              btn.after(olderFrag);
              const rem = Math.max(0, state.totalMessages - state.messages.length);
              if (state.hasMoreMessages && rem > 0) {
                btn.disabled = false;
                btn.textContent = `▲ Load earlier messages (${rem} older)`;
              } else {
                btn.remove();
              }
              box.scrollTop = prevTop + (box.scrollHeight - prevHeight);
            } else {
              state.hasMoreMessages = false;
              btn.remove();
            }
          } catch (e) {
            btn.disabled = false;
            btn.textContent = "Retry loading earlier messages";
            showToast(e.message);
          }
        }
      });
      frag.appendChild(btn);
    }
    for (let i = startIdx; i < total; i++) {
      frag.appendChild(renderMessageNode(state.messages[i], i));
    }
    box.appendChild(frag);
    scrollToBottom(true);
  }

  function isNearBottom(el, threshold = 90) {
    return el.scrollHeight - el.scrollTop - el.clientHeight <= threshold;
  }

  function updateJumpButton() {
    const box = $("messages");
    const btn = $("btn-jump-bottom");
    if (!box || !btn) return;
    btn.classList.toggle("hidden", state.autoScroll || isNearBottom(box, 120));
  }

  let _scrollRaf = null;
  function scrollToBottom(force = false) {
    const box = $("messages");
    if (!box) return;
    if (force) state.autoScroll = true;
    if (!state.autoScroll) {
      updateJumpButton();
      return;
    }
    if (_scrollRaf) return;
    _scrollRaf = requestAnimationFrame(() => {
      _scrollRaf = null;
      if (state.autoScroll && box) {
        box.scrollTop = box.scrollHeight;
      }
      updateJumpButton();
    });
  }

  // ------------------------------------------------------------------ Streaming + Reconnection + Queue
  function stopStartupProgress() {
    if (state.progressTimer) { clearInterval(state.progressTimer); state.progressTimer = null; }
    $("stream-progress-track")?.classList.add("hidden");
    $("stream-eta")?.classList.add("hidden");
  }

  function setStartupProgress(basePct, etaSecs) {
    const track = $("stream-progress-track");
    const fill = $("stream-progress-fill");
    const etaEl = $("stream-eta");
    if (!track || !fill || !etaEl) return;
    if (state.progressTimer) { clearInterval(state.progressTimer); state.progressTimer = null; }
    const startPct = Math.max(5, Math.min(95, Number(basePct || 10)));
    const targetPct = Math.min(96, startPct + Math.max(18, (96 - startPct) * 0.85));
    const eta = Math.max(1, Number(etaSecs || 5));
    const startedAt = Date.now();
    track.classList.remove("hidden");
    etaEl.classList.remove("hidden");
    fill.style.width = `${startPct.toFixed(0)}%`;
    etaEl.textContent = `0s / ~${eta}s`;

    state.progressTimer = setInterval(() => {
      const elapsed = (Date.now() - startedAt) / 1000;
      // Smooth ease-out curve that approaches targetPct without stalling
      const frac = 1 - Math.exp(-elapsed / Math.max(1.5, eta * 0.65));
      const pct = startPct + (targetPct - startPct) * frac;
      fill.style.width = `${Math.min(96, pct).toFixed(1)}%`;
      const rem = Math.max(0, Math.ceil(eta - elapsed));
      etaEl.textContent = rem > 0 ? `${Math.floor(elapsed)}s · ~${rem}s left` : `${Math.floor(elapsed)}s elapsed`;
    }, 250);
  }

  function setLiveActivity(phaseText, staticHint = "") {
    if (!phaseText) return;
    const cleanHint = (staticHint || "").replace(/\s+/g, " ").trim();
    $("stream-banner-text").textContent = cleanHint ? `${phaseText} — ${cleanHint.slice(0, 80)}` : phaseText;
  }

  let _lastThoughtPeekUpdate = 0;
  function updateLiveThoughtPeek(thoughts) {
    const btn = $("btn-toggle-live-thought");
    const peek = $("stream-thought-peek");
    if (!btn || !peek) return;
    if (!thoughts) {
      btn.classList.add("hidden");
      btn.textContent = "Thoughts";
      peek.classList.add("hidden");
      peek.textContent = "";
      delete peek.dataset.latest;
      return;
    }
    btn.classList.remove("hidden");
    const tail = thoughts.slice(-2400);
    peek.dataset.latest = tail;
    if (!peek.classList.contains("hidden")) {
      const now = Date.now();
      if (now - _lastThoughtPeekUpdate < 400) return;
      _lastThoughtPeekUpdate = now;
      const wasAtBottom = peek.scrollHeight - peek.scrollTop - peek.clientHeight < 30;
      peek.textContent = tail;
      if (wasAtBottom) peek.scrollTop = peek.scrollHeight;
    }
  }

  let _approvalPollTimer = null;
  function clearApprovalDock() {
    const dock = $("approval-dock");
    if (!dock) return;
    dock.innerHTML = "";
    dock.classList.add("hidden");
  }

  function stopApprovalHeartbeat() {
    if (_approvalPollTimer) { clearInterval(_approvalPollTimer); _approvalPollTimer = null; }
  }

  async function syncPendingApprovals(cid) {
    if (!cid || state.activeConvId !== cid) return;
    try {
      const data = await api(`/api/conversations/${cid}/approvals`);
      const pendingList = data.pending || [];
      const pendingIds = new Set(pendingList.map((p) => p.approval_id));
      const dock = $("approval-dock");
      if (dock) {
        // Remove any cards that are no longer pending on server
        dock.querySelectorAll(".approval-card").forEach((el) => {
          if (!pendingIds.has(el.dataset.approvalId)) el.remove();
        });
        for (const p of pendingList) {
          if (!dock.querySelector(`[data-approval-id="${CSS.escape(p.approval_id)}"]`)) {
            showPendingApprovalInDock(p);
            showToast(`📝 Approval needed: ${p.name}`, 4500);
          }
        }
        dock.classList.toggle("hidden", !dock.children.length);
      }
    } catch {}
  }

  function startApprovalHeartbeat(cid) {
    stopApprovalHeartbeat();
    if (!cid) return;
    syncPendingApprovals(cid);
    _approvalPollTimer = setInterval(() => {
      if (state.streaming && state.activeConvId === cid) syncPendingApprovals(cid);
    }, 3000);
  }

  let _compactionTimer = null;
  let _compactionMode = null;
  function stopCompactionProgress(completed = false, summaryLabel = "") {
    if (_compactionTimer) { clearInterval(_compactionTimer); _compactionTimer = null; }
    _compactionMode = null;
    const banner = $("compaction-banner");
    const streamBanner = $("stream-banner");
    const fill = $("compaction-progress-fill");
    const etaEl = $("compaction-eta");
    const txt = $("compaction-banner-text");
    if (!banner) return;
    if (completed && !banner.classList.contains("hidden")) {
      if (fill) fill.style.width = "100%";
      if (etaEl) etaEl.textContent = "Done";
      if (summaryLabel && txt) txt.textContent = summaryLabel;
      setTimeout(() => {
        banner.classList.add("hidden");
        if (state.streaming && streamBanner) streamBanner.classList.remove("hidden");
      }, 1500);
    } else {
      banner.classList.add("hidden");
      if (state.streaming && streamBanner) streamBanner.classList.remove("hidden");
    }
  }

  function startCompactionProgress(detail, etaSecs = 20, mode = "auto") {
    if (_compactionTimer) { clearInterval(_compactionTimer); _compactionTimer = null; }
    _compactionMode = mode;
    const banner = $("compaction-banner");
    const streamBanner = $("stream-banner");
    const txt = $("compaction-banner-text");
    const fill = $("compaction-progress-fill");
    const etaEl = $("compaction-eta");
    if (!banner) return;
    // Never stack both banners at once — compaction banner replaces stream banner while active
    if (streamBanner) streamBanner.classList.add("hidden");
    stopStartupProgress();
    if (txt) txt.textContent = detail || "Compacting conversation context…";
    banner.classList.remove("hidden");
    const eta = Math.max(4, Number(etaSecs || 20));
    const startedAt = Date.now();
    if (fill) fill.style.width = "8%";
    if (etaEl) etaEl.textContent = `0s / ~${eta}s`;
    _compactionTimer = setInterval(() => {
      const elapsed = (Date.now() - startedAt) / 1000;
      const frac = 1 - Math.exp(-elapsed / Math.max(2.0, eta * 0.65));
      const pct = 8 + 88 * frac;
      if (fill) fill.style.width = `${Math.min(96, pct).toFixed(1)}%`;
      const rem = Math.max(0, Math.ceil(eta - elapsed));
      if (etaEl) etaEl.textContent = rem > 0 ? `${Math.floor(elapsed)}s · ~${rem}s left` : `${Math.floor(elapsed)}s elapsed`;
    }, 250);
  }

  function setStreamingUi(active, bannerText = "") {
    state.streaming = active;
    $("btn-stop").classList.toggle("hidden", !active);
    const sendBtn = $("btn-send");
    sendBtn.textContent = active ? "Steer ↵" : "Send ↑";
    sendBtn.title = active ? "Queue steering message (runs as soon as current step finishes)" : "Send message";
    $("stream-banner").classList.toggle("hidden", !active);
    if (active) {
      startApprovalHeartbeat(state.activeConvId);
    } else {
      stopApprovalHeartbeat();
      clearApprovalDock();
      stopCompactionProgress(false);
      stopStartupProgress();
      setLiveActivity("", "");
      updateLiveThoughtPeek("");
    }
    if (bannerText) $("stream-banner-text").textContent = bannerText;
  }

  function formatUnifiedDiffHtml(diffText) {
    return diffText.split("\n").map((ln) => {
      const esc = escapeHtml(ln);
      if (ln.startsWith("+++") || ln.startsWith("---")) return `<span class="diff-line-hunk">${esc}</span>`;
      if (ln.startsWith("@@")) return `<span class="diff-line-hunk">${esc}</span>`;
      if (ln.startsWith("+")) return `<span class="diff-line-add">${esc}</span>`;
      if (ln.startsWith("-")) return `<span class="diff-line-del">${esc}</span>`;
      return `<span class="diff-line-ctx">${esc}</span>`;
    }).join("");
  }

  function buildApprovalCardEl(payload) {
    const card = document.createElement("div");
    card.className = "approval-card";
    card.dataset.approvalId = payload.approval_id;
    const isEdit = payload.kind === "file_edit";
    const targetPath = (payload.args && (payload.args.path || payload.args.Path || payload.args.TargetFile || payload.args.file_path)) || "";
    const shortTarget = targetPath ? targetPath.split("/").slice(-2).join("/") : "";
    const titleLabel = isEdit
      ? `Review save: <code class="mono">${escapeHtml(shortTarget || payload.name)}</code>`
      : `Approve <code class="mono">${escapeHtml(payload.name)}</code>`;
    const hasDiff = Boolean(payload.diff && payload.diff.trim());
    const detailBody = hasDiff
      ? `<pre class="diff-pre">${formatUnifiedDiffHtml(payload.diff)}</pre>`
      : `<pre class="tool-pre">${escapeHtml(JSON.stringify(payload.args || {}, null, 2))}</pre>`;
    card.innerHTML = `
      <div class="approval-row-top">
        <span class="approval-title" title="${escapeHtml(targetPath || payload.name)}">${titleLabel}</span>
        <div class="approval-btns" style="margin:0">
          <button type="button" class="btn btn-success btn-xs btn-allow">✓ ${isEdit ? "Approve" : "Allow"}</button>
          <button type="button" class="btn btn-danger btn-xs btn-deny">✕ Deny</button>
        </div>
      </div>
      <details class="approval-args-details">
        <summary>${hasDiff ? "View unified diff" : `View details (${escapeHtml(payload.name)})`}</summary>
        ${detailBody}
      </details>
    `;
    const decide = async (allow) => {
      card.querySelectorAll("button").forEach((b) => (b.disabled = true));
      await api(`/api/approvals/${payload.approval_id}`, { method: "POST", body: JSON.stringify({ allow }) }).catch(() => {});
      markApprovalResolved(payload.approval_id, allow, false);
    };
    card.querySelector(".btn-allow").addEventListener("click", () => decide(true));
    card.querySelector(".btn-deny").addEventListener("click", () => decide(false));
    return card;
  }

  function showPendingApprovalInDock(payload) {
    const dock = $("approval-dock");
    if (!dock) return;
    if (dock.querySelector(`[data-approval-id="${CSS.escape(payload.approval_id)}"]`)) return;
    dock.appendChild(buildApprovalCardEl(payload));
    dock.classList.remove("hidden");
  }

  function markApprovalResolved(approvalId, approved, timeout = false) {
    if (!approvalId) return;
    const dock = $("approval-dock");
    if (dock) {
      dock.querySelector(`[data-approval-id="${CSS.escape(approvalId)}"]`)?.remove();
      dock.classList.toggle("hidden", !dock.children.length);
    }
  }

  function appendApprovalCard(_wrap, payload) {
    // Render pending approvals ONLY in the compact pinned dock (never duplicate in chat stream)
    showPendingApprovalInDock(payload);
  }

  async function consumeSseResponse(res, cid, asstMsg, userMsg, asstRow = null) {
    if (!Array.isArray(asstMsg.segments)) asstMsg.segments = [];
    const box = $("messages");
    const isActiveConv = () => state.activeConvId === cid;
    const getLiveWrap = () => {
      if (!isActiveConv()) return null;
      if (asstRow && asstRow.isConnected) return asstRow.querySelector(".msg-assistant");
      return box.lastElementChild?.querySelector(".msg-assistant") || null;
    };
    const getTimeline = () => {
      const wrap = getLiveWrap();
      if (!wrap) return null;
      let tl = wrap.querySelector(".msg-timeline");
      if (!tl) {
        tl = document.createElement("div");
        tl.className = "msg-timeline";
        wrap.appendChild(tl);
      }
      return tl;
    };

    let activeTextEl = null;
    let textRenderTimer = null;
    let thoughtRenderTimer = null;
    let activityTimer = null;
    const activityStartMs = Date.now();
    let terminalEvent = null; // "done" | "error" | "cancelled" | "idle"

    const formatElapsed = (ms) => {
      const secs = Math.max(0, Math.floor(ms / 1000));
      if (secs < 60) return `${secs}s`;
      const m = Math.floor(secs / 60);
      const s = secs % 60;
      return `${m}m ${s}s`;
    };

    const ensureLiveActivity = () => {
      const wrap = getLiveWrap();
      if (!wrap) return null;
      let det = wrap.querySelector(":scope > details.agy-activity");
      if (!det) {
        det = document.createElement("details");
        det.className = "agy-activity is-live";
        det.open = false;
        det.innerHTML = `<summary><span class="agy-activity-title">Working</span><span class="agy-activity-time">0s</span><span class="agy-activity-chev">›</span></summary><div class="agy-act-list"><div class="agy-working-line"><span class="agy-thought-shimmer">Working</span></div></div>`;
        const stepsCard = wrap.querySelector(":scope > .agy-steps-card");
        if (stepsCard && stepsCard.nextSibling) wrap.insertBefore(det, stepsCard.nextSibling);
        else if (stepsCard) wrap.appendChild(det);
        else wrap.insertBefore(det, wrap.firstChild);
        if (!activityTimer) {
          activityTimer = setInterval(() => {
            const w = getLiveWrap();
            const tEl = w && w.querySelector(":scope > details.agy-activity.is-live > summary .agy-activity-time");
            if (tEl) tEl.textContent = formatElapsed(Date.now() - activityStartMs);
          }, 1000);
        }
      }
      return det;
    };

    const updateLiveActivityTitle = (tool) => {
      const det = ensureLiveActivity();
      if (!det) return;
      const titleEl = det.querySelector(":scope > summary .agy-activity-title");
      if (!titleEl) return;
      const rawP = String((tool.args && (tool.args.Path || tool.args.path || tool.args.file_path || tool.args.AbsolutePath)) || "");
      const nm = String(tool.name || "").toLowerCase();
      if (rawP) titleEl.textContent = `Reading ${rawP.split("/").pop()}`;
      else if (nm === "run_command") {
        const hint = String((tool.args && (tool.args.toolSummary || tool.args.CommandLine || tool.args.command)) || "command").slice(0, 36);
        titleEl.textContent = `Ran ${hint}`;
      } else if (tool.name) {
        titleEl.textContent = `Ran ${tool.name}`;
      }
    };

    const settleLiveUi = (finalStatus) => {
      if (activityTimer) { clearInterval(activityTimer); activityTimer = null; }
      const wrapEl = getLiveWrap();
      if (!wrapEl) return;
      const stepSeg = asstMsg.segments.find((s) => s.type === "steps");
      if (stepSeg) {
        const tmp = document.createElement("div");
        tmp.innerHTML = buildStepsCardHtml(stepSeg.steps, { isLive: false, finalStatus }).trim();
        const old = wrapEl.querySelector(":scope > .agy-steps-card");
        if (old && tmp.firstElementChild) old.replaceWith(tmp.firstElementChild);
      }
      wrapEl.querySelectorAll(".agy-activity.is-live").forEach((el) => {
        el.classList.remove("is-live");
        if (finalStatus === "done") el.open = false;
      });
      wrapEl.querySelectorAll(".agy-working-line").forEach((el) => el.remove());
    };

    const flushThoughtRender = (finalize = false) => {
      thoughtRenderTimer = null;
      const wrap = getLiveWrap();
      if (!wrap || !asstMsg.thoughts) return;
      const actDet = ensureLiveActivity();
      const actList = actDet && actDet.querySelector(":scope > .agy-act-list");
      let det = wrap.querySelector(".thought-card");
      if (!det && actList) {
        det = document.createElement("details");
        det.className = "thought-card agy-thought-row";
        det.innerHTML = `<summary><span class="agy-thought-label">Thought</span><span class="agy-act-chev">›</span></summary><div class="thought-body"></div>`;
        det.addEventListener("toggle", () => {
          if (det.open) det.querySelector(".thought-body").textContent = asstMsg.thoughts;
        });
        actList.insertBefore(det, actList.firstChild);
      }
      if (!det) return;
      // Skip expensive textContent rewrite + scroll when thought card is collapsed mid-stream
      if (finalize || det.open) {
        det.querySelector(".thought-body").textContent = asstMsg.thoughts;
        if (!finalize) scrollToBottom(false);
      }
    };

    const scheduleThoughtRender = () => {
      if (thoughtRenderTimer) return;
      thoughtRenderTimer = setTimeout(flushThoughtRender, 50);
    };

    // Incremental streaming markdown: freeze completed top-level paragraphs/blocks
    // (outside fenced code blocks) into immutable DOM children and only re-parse
    // the live tail block, reducing O(n^2) re-rendering to O(1) per delta.
    const splitCompletedMarkdownBlocks = (text) => {
      const blocks = [];
      let cur = [];
      let inFence = false;
      const lines = text.replace(/\r\n/g, "\n").split("\n");
      for (let i = 0; i < lines.length; i++) {
        const ln = lines[i];
        if (/^```/.test(ln.trim())) inFence = !inFence;
        if (!inFence && ln.trim() === "" && cur.length > 0 && i < lines.length - 1) {
          blocks.push(cur.join("\n"));
          cur = [];
        } else {
          cur.push(ln);
        }
      }
      return { frozen: blocks, tail: cur.join("\n") };
    };

    const flushTextRender = (finalize = false) => {
      if (textRenderTimer) { clearTimeout(textRenderTimer); textRenderTimer = null; }
      if (!activeTextEl || !activeTextEl.isConnected) return;
      const lastSeg = asstMsg.segments[asstMsg.segments.length - 1];
      if (!lastSeg || lastSeg.type !== "text") return;
      if (finalize) {
        activeTextEl.dataset.frozenCount = "0";
        activeTextEl.innerHTML = renderMarkdown(lastSeg.text, false);
        enhanceRenderedMarkdown(activeTextEl);
        activeTextEl.dataset.enhanced = "1";
      } else {
        const { frozen, tail } = splitCompletedMarkdownBlocks(lastSeg.text);
        let frozenCount = Number(activeTextEl.dataset.frozenCount || 0);
        if (frozenCount > frozen.length) {
          activeTextEl.innerHTML = "";
          frozenCount = 0;
        }
        let tailEl = activeTextEl.querySelector(":scope > .md-stream-tail");
        if (!tailEl) {
          tailEl = document.createElement("div");
          tailEl.className = "md-stream-tail";
          activeTextEl.appendChild(tailEl);
        }
        for (let i = frozenCount; i < frozen.length; i++) {
          const blk = document.createElement("div");
          blk.className = "md-stream-block";
          blk.innerHTML = renderMarkdown(frozen[i], false);
          activeTextEl.insertBefore(blk, tailEl);
        }
        activeTextEl.dataset.frozenCount = String(frozen.length);
        tailEl.innerHTML = renderMarkdown(tail, true);
        delete activeTextEl.dataset.enhanced;
      }
      scrollToBottom(false);
    };

    const appendTextDelta = (delta) => {
      const tl = getTimeline();
      if (!tl) return;
      const lastSeg = asstMsg.segments[asstMsg.segments.length - 1];
      if (lastSeg && lastSeg.type === "text" && activeTextEl && activeTextEl.parentElement === tl) {
        lastSeg.text += delta;
      } else {
        asstMsg.segments.push({ type: "text", text: delta });
        activeTextEl = document.createElement("div");
        activeTextEl.className = "md-body";
        activeTextEl.dataset.frozenCount = "0";
        tl.appendChild(activeTextEl);
      }
      if (!textRenderTimer) {
        textRenderTimer = setTimeout(() => flushTextRender(false), 40);
      }
    };

    const appendToolNode = (tool) => {
      flushTextRender(true);
      const actDet = ensureLiveActivity();
      const actList = actDet && actDet.querySelector(":scope > .agy-act-list");
      const target = actList || getTimeline();
      if (!target) return;
      activeTextEl = null; // next text starts a fresh block after this tool
      asstMsg.segments.push({ type: "tool", tool_id: tool.id });
      const tmp = document.createElement("div");
      tmp.innerHTML = buildToolCardHtml(tool, asstMsg.id || "").trim();
      if (tmp.firstElementChild) {
        const workLine = target.querySelector(":scope > .agy-working-line");
        if (workLine) target.insertBefore(tmp.firstElementChild, workLine);
        else target.appendChild(tmp.firstElementChild);
      }
      updateLiveActivityTitle(tool);
      scrollToBottom(false);
    };

    const patchToolNode = (tool) => {
      const wrap = getLiveWrap();
      const existing = wrap && wrap.querySelector(`details.tool-card[data-tool-id="${CSS.escape(tool.id)}"]`);
      const actDet = ensureLiveActivity();
      const target = (actDet && actDet.querySelector(":scope > .agy-act-list")) || getTimeline();
      if (!target && !existing) return;
      const wasOpen = existing ? existing.open : false;
      const tmp = document.createElement("div");
      tmp.innerHTML = buildToolCardHtml(tool, asstMsg.id || "").trim();
      const fresh = tmp.firstElementChild;
      if (!fresh) return;
      if (wasOpen) fresh.open = true;
      if (existing) existing.replaceWith(fresh);
      else if (target) {
        const workLine = target.querySelector(":scope > .agy-working-line");
        if (workLine) target.insertBefore(fresh, workLine);
        else target.appendChild(fresh);
      }
      scrollToBottom(false);
    };

    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buf = "";

    try {
      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        buf += decoder.decode(value, { stream: true });
        const parts = buf.split("\n\n");
        buf = parts.pop() || "";
        for (const frame of parts) {
          let evName = "message";
          let dataStr = "";
          for (const line of frame.split("\n")) {
            if (line.startsWith("event:")) evName = line.slice(6).trim();
            else if (line.startsWith("data:")) dataStr += line.slice(5).trim();
          }
          if (!dataStr) continue;
          let payload = {};
          try { payload = JSON.parse(dataStr); } catch { continue; }

          if (evName === "idle") {
            terminalEvent = "idle";
          } else if (evName === "stale") {
            // Server says this stream attached to a superseded turn — caller must re-sync
            terminalEvent = "stale";
          } else if (evName === "start") {
            if (userMsg) userMsg.id = payload.user_message_id || userMsg.id;
            asstMsg.id = payload.assistant_message_id || asstMsg.id;
            if (asstRow && asstMsg.id) asstRow.dataset.msgId = asstMsg.id;
          } else if (evName === "title" && payload.title) {
            const c = state.conversations.find((x) => x.id === cid);
            if (c) { c.title = payload.title; renderConversations(); }
          } else if (evName === "status") {
            if (isActiveConv()) {
              $("stream-banner-text").textContent = payload.detail || payload.stage || "Working…";
              if (payload.progress != null) setStartupProgress(payload.progress, payload.eta_secs || 5);
            }
          } else if (evName === "subagent_update") {
            if (isActiveConv() && payload.run) {
              const r = payload.run;
              const idx = _orchRunsCache.findIndex((x) => x.id === r.id);
              if (idx >= 0) _orchRunsCache[idx] = r;
              else _orchRunsCache.unshift(r);
              renderOrchBoard();
            }
          } else if (evName === "compaction") {
            if (isActiveConv()) {
              const active = Boolean(payload.active);
              if (active) {
                startCompactionProgress(payload.detail || "Compacting conversation context…", payload.eta_secs || 20, payload.mode || "auto");
                showToast(payload.mode === "manual" ? "⚡ Manual compaction started" : "⚡ Auto-compaction triggered", 3500);
                const tl = getTimeline();
                if (tl && !tl.querySelector(".compaction-divider")) {
                  const div = document.createElement("div");
                  div.className = "compaction-divider";
                  div.textContent = payload.mode === "manual"
                    ? "⚡ Manual compaction — summarizing conversation state"
                    : "⚡ Context auto-compacted to stay within token limits";
                  tl.appendChild(div);
                }
              } else {
                const oldK = payload.old_tokens ? `${(payload.old_tokens / 1000).toFixed(1)}k` : "";
                const newK = payload.new_tokens ? `${(payload.new_tokens / 1000).toFixed(1)}k` : "";
                const lbl = (oldK && newK) ? `Context compacted: ${oldK} → ~${newK} tok` : "Context compacted";
                stopCompactionProgress(true, lbl);
                if (oldK && newK) showToast(`⚡ ${lbl}`, 4500);
              }
            }
          } else if (evName === "steps" && Array.isArray(payload.steps) && payload.steps.length) {
            const existingIdx = asstMsg.segments.findIndex((s) => s.type === "steps");
            if (existingIdx >= 0) asstMsg.segments[existingIdx] = { type: "steps", steps: payload.steps };
            else asstMsg.segments.unshift({ type: "steps", steps: payload.steps });
            const wrapEl = getLiveWrap();
            if (wrapEl) {
              const tmp = document.createElement("div");
              tmp.innerHTML = buildStepsCardHtml(payload.steps, { isLive: true }).trim();
              const fresh = tmp.firstElementChild;
              if (fresh) {
                const old = wrapEl.querySelector(":scope > .agy-steps-card");
                if (old) old.replaceWith(fresh);
                else wrapEl.insertBefore(fresh, wrapEl.firstChild);
              }
            }
            if (isActiveConv()) {
              stopStartupProgress();
              const activeStep = payload.steps.find((s) => s.status === "in_progress");
              if (activeStep && activeStep.title) setLiveActivity(activeStep.title, "");
            }
            scrollToBottom(false);
          } else if (evName === "thought") {
            asstMsg.thoughts += payload.delta || "";
            if (isActiveConv()) {
              stopStartupProgress();
              if (_compactionMode !== "manual") stopCompactionProgress(true);
              const stillRunning = asstMsg.tools.find((t) => t.status === "running");
              if (!stillRunning) setLiveActivity("Thinking…");
              updateLiveThoughtPeek(asstMsg.thoughts);
            }
            scheduleThoughtRender();
          } else if (evName === "text") {
            if (isActiveConv()) {
              stopStartupProgress();
              if (_compactionMode !== "manual") stopCompactionProgress(true);
              const stillRunning = asstMsg.tools.find((t) => t.status === "running");
              if (!stillRunning) setLiveActivity("Writing response…", "");
            }
            const delta = payload.delta || "";
            if (delta) {
              asstMsg.content += delta;
              appendTextDelta(delta);
            }
          } else if (evName === "tool_call") {
            if (!asstMsg.tools.some((t) => t.id === payload.id)) {
              asstMsg.tools.push(payload);
              appendToolNode(payload);
            }
            if (isActiveConv()) {
              stopStartupProgress();
              if (_compactionMode !== "manual") {
                stopCompactionProgress(false);
                $("compaction-banner").classList.add("hidden");
              }
              const argHint = summarizeToolArgs(payload.name, payload.args);
              setLiveActivity(`Running tool: ${payload.name}`, argHint);
            }
          } else if (evName === "tool_result") {
            let idx = payload.id ? asstMsg.tools.findIndex((t) => t.id === payload.id) : -1;
            if (idx < 0) {
              for (let k = asstMsg.tools.length - 1; k >= 0; k--) {
                if (asstMsg.tools[k].status === "running" && (!payload.name || asstMsg.tools[k].name === payload.name)) {
                  idx = k;
                  break;
                }
              }
            }
            if (idx >= 0) {
              asstMsg.tools[idx] = { ...asstMsg.tools[idx], ...payload };
              patchToolNode(asstMsg.tools[idx]);
            } else {
              asstMsg.tools.push(payload);
              appendToolNode(payload);
            }
            if (isActiveConv()) {
              const nextRunning = asstMsg.tools.find((t) => t.status === "running");
              if (nextRunning) {
                setLiveActivity(`Running tool: ${nextRunning.name}`, summarizeToolArgs(nextRunning.name, nextRunning.args));
              } else {
                const doneName = payload.name || (idx >= 0 ? asstMsg.tools[idx].name : "tool");
                setLiveActivity(
                  payload.status === "error" ? `Tool error: ${doneName} · Thinking…` : `Finished ${doneName} · Thinking…`,
                );
              }
            }
          } else if (evName === "approval_required") {
            if (isActiveConv()) {
              setLiveActivity(`Waiting for approval: ${payload.name}`, summarizeToolArgs(payload.name, payload.args));
              const tl = getTimeline();
              appendApprovalCard(tl, payload);
            }
          } else if (evName === "approval_resolved") {
            if (isActiveConv()) {
              markApprovalResolved(payload.approval_id, Boolean(payload.approved), Boolean(payload.timeout));
              setLiveActivity(payload.approved ? "Approval granted — running…" : "Approval denied — continuing…", "");
            }
          } else if (evName === "queue_update") {
            if (isActiveConv()) {
              state.queue = payload.queue || [];
              renderQueueBanner();
            }
          } else if (evName === "usage") {
            asstMsg.usage = payload;
            if (isActiveConv()) updateContextPillFromMessages();
          } else if (evName === "done") {
            terminalEvent = "done";
            for (const t of asstMsg.tools) {
              if (t.status === "running") { t.status = "done"; patchToolNode(t); }
            }
            settleLiveUi("done");
          } else if (evName === "error") {
            terminalEvent = "error";
            for (const t of asstMsg.tools) {
              if (t.status === "running") { t.status = "error"; patchToolNode(t); }
            }
            settleLiveUi("error");
            const errDelta = (asstMsg.content ? "\n\n" : "") + `**Error:** ${payload.message || "Unknown error"}`;
            asstMsg.content += errDelta;
            appendTextDelta(errDelta);
            showToast(payload.message || "Stream error", 4500);
          } else if (evName === "cancelled") {
            terminalEvent = "cancelled";
            for (const t of asstMsg.tools) {
              if (t.status === "running") { t.status = "cancelled"; patchToolNode(t); }
            }
            settleLiveUi("cancelled");
            showToast("Generation stopped");
          }
        }
      }
    } finally {
      if (activityTimer) { clearInterval(activityTimer); activityTimer = null; }
      if (thoughtRenderTimer) { clearTimeout(thoughtRenderTimer); }
      if (asstMsg.thoughts) flushThoughtRender(true);
      flushTextRender(true);
    }
    return terminalEvent;
  }

  async function reconnectLiveTurn(cid, existingRow = null) {
    let asstMsg = state.messages[state.messages.length - 1];
    let asstRow = existingRow;
    if (!asstMsg || asstMsg.role !== "assistant") {
      asstMsg = { id: "a-live", role: "assistant", content: "", thoughts: "", tools: [], segments: [], usage: {}, status: "streaming" };
      state.messages.push(asstMsg);
      asstRow = renderMessageNode(asstMsg, state.messages.length - 1);
      $("empty-state").classList.add("hidden");
      $("messages").appendChild(asstRow);
      scrollToBottom(false);
    } else {
      asstMsg.content = ""; asstMsg.thoughts = ""; asstMsg.tools = []; asstMsg.segments = []; asstMsg.status = "streaming";
      if (!asstRow || !asstRow.isConnected) {
        asstRow = $("messages").lastElementChild;
      }
      if (asstRow && asstRow.isConnected) {
        const freshRow = renderMessageNode(asstMsg, state.messages.length - 1);
        asstRow.replaceWith(freshRow);
        asstRow = freshRow;
      }
    }

    const ac = new AbortController();
    state.abortController = ac;
    setStreamingUi(true, "Reconnected to live turn…");
    let term = null;
    try {
      for (let attempt = 0; attempt < 3 && !term && !ac.signal.aborted; attempt++) {
        if (attempt > 0) {
          $("stream-banner-text").textContent = `Reconnecting to live turn (${attempt}/2)…`;
          await new Promise((r) => setTimeout(r, 900 * attempt));
          if (state.activeConvId !== cid || ac.signal.aborted) break;
          asstMsg.content = ""; asstMsg.thoughts = ""; asstMsg.tools = []; asstMsg.segments = [];
          const freshRow = renderMessageNode(asstMsg, state.messages.length - 1);
          if (asstRow && asstRow.isConnected) { asstRow.replaceWith(freshRow); asstRow = freshRow; }
        }
        const res = await fetch(`/api/conversations/${cid}/stream?gen=${encodeURIComponent(state.turnGen)}`, { credentials: "same-origin", signal: ac.signal });
        if (res.ok && res.body) {
          term = await consumeSseResponse(res, cid, asstMsg, null, asstRow);
        }
      }
      if ((term === "idle" || term === "stale") && state.activeConvId === cid) {
        // Turn already finished or superseded on server — sync authoritative state cleanly
        const synced = await api(`/api/conversations/${cid}`).catch(() => null);
        if (synced?.messages) {
          state.messages = synced.messages;
          state.turnGen = Number(synced.gen || state.turnGen);
          renderMessages();
        }
      } else {
        asstMsg.status = term === "error" ? "error" : "done";
        if (state.activeConvId === cid) {
          finalizeAssistantRow(asstRow, asstMsg, state.messages.length - 1);
        }
      }
      updateContextPillFromMessages();
      refreshLiveContext(true);
      refreshStatus();
    } catch (e) {
      if (e.name !== "AbortError") showToast(e.message);
    } finally {
      if (state.abortController === ac) {
        state.abortController = null;
        setStreamingUi(false);
      }
    }
  }

  function appendTerminalOutput(cmdText, bodyText, statusTag = "ok") {
    const box = $("messages");
    $("empty-state").classList.add("hidden");
    const row = document.createElement("div");
    row.className = "msg-row assistant";
    row.innerHTML = `
      <div class="slash-output-card">
        <div class="slash-output-head">
          <span>$ ${escapeHtml(cmdText)}</span>
          <span class="small muted">${escapeHtml(statusTag)}</span>
        </div>
        <pre class="slash-output-body">${escapeHtml(bodyText)}</pre>
      </div>
    `;
    box.appendChild(row);
    scrollToBottom(true);
  }

  function hideSlashPopover() {
    $("slash-popover").classList.add("hidden");
    state.slashMatches = [];
    state.slashIdx = 0;
  }

  function renderSlashPopover(inputVal) {
    const pop = $("slash-popover");
    if (!inputVal.startsWith("/") || inputVal.includes("\n") || inputVal.includes(" ")) {
      hideSlashPopover();
      return;
    }
    const q = inputVal.toLowerCase();
    state.slashMatches = SLASH_COMMANDS.filter((c) => c.cmd.startsWith(q));
    if (!state.slashMatches.length) { hideSlashPopover(); return; }
    state.slashIdx = Math.min(state.slashIdx, state.slashMatches.length - 1);
    pop.innerHTML = "";
    state.slashMatches.forEach((c, idx) => {
      const el = document.createElement("div");
      el.className = "slash-item" + (idx === state.slashIdx ? " selected" : "");
      el.innerHTML = `<span class="slash-cmd">${escapeHtml(c.cmd)}${c.args ? ` <span class="muted">${escapeHtml(c.args)}</span>` : ""}</span><span class="slash-desc">${escapeHtml(c.desc)}</span>`;
      el.addEventListener("mousedown", (ev) => {
        ev.preventDefault();
        const inp = $("prompt-input");
        inp.value = c.args ? `${c.cmd} ` : c.cmd;
        hideSlashPopover();
        if (!c.args) $("composer").requestSubmit();
        else inp.focus();
      });
      pop.appendChild(el);
    });
    pop.classList.remove("hidden");
  }

  async function handleSlashCommand(raw) {
    const trimmed = raw.trim();
    if (!trimmed.startsWith("/") && !trimmed.startsWith("!")) return false;
    hideSlashPopover();

    if (trimmed.startsWith("!")) {
      const shellCmd = trimmed.slice(1).trim();
      if (!shellCmd) return true;
      appendTerminalOutput(`!${shellCmd}`, "Running on host…", "running");
      const lastPre = $("messages").lastElementChild?.querySelector(".slash-output-body");
      const lastTag = $("messages").lastElementChild?.querySelector(".slash-output-head span:last-child");
      try {
        const res = await api("/api/terminal/run", {
          method: "POST",
          body: JSON.stringify({ command: shellCmd, cwd: getSelectedWorkspace() }),
        });
        const out = [res.stdout, res.stderr ? `[stderr]\n${res.stderr}` : ""].filter(Boolean).join("\n") || "(no output)";
        if (lastPre) lastPre.textContent = out;
        if (lastTag) lastTag.textContent = `exit ${res.exit_code}`;
      } catch (e) {
        if (lastPre) lastPre.textContent = `Error: ${e.message}`;
        if (lastTag) lastTag.textContent = "error";
      }
      return true;
    }

    const spIdx = trimmed.indexOf(" ");
    const cmd = (spIdx >= 0 ? trimmed.slice(0, spIdx) : trimmed).toLowerCase();
    const arg = spIdx >= 0 ? trimmed.slice(spIdx + 1).trim() : "";

    if (cmd === "/help") {
      const lines = SLASH_COMMANDS.map((c) => `${(c.cmd + (c.args ? " " + c.args : "")).padEnd(24)} ${c.desc}`);
      lines.push("", "!<command>               Run a shell command directly and show output inline", "Ctrl+K / ⌘K              Open Command Palette");
      appendTerminalOutput("/help", lines.join("\n"), "commands");
      return true;
    }

    if (cmd === "/status") {
      const st = await refreshStatus();
      if (!st) { appendTerminalOutput("/status", "Failed to query status.", "error"); return true; }
      const ptype = st.provider_type || "strata";
      const lines = [
        `Provider:  ${st.provider_label || st.engine || ptype} (${st.desktop_reachable ? "ONLINE" : "OFFLINE"})`,
        `Endpoint:  ${st.base_url || `${st.host}:${st.port}`}`,
        `Model:     ${st.model || "n/a"}${ptype === "strata" ? ` (${st.loaded ? "loaded" : "unloaded"})` : ""}`,
        `Context:   ${st.context_native ? st.context_native.toLocaleString() + " tokens" : "n/a"}`,
        `Host Exec: ${st.host_exec ? "enabled (nsenter)" : "container-only"}`,
      ];
      if (st.gpu) {
        lines.push(`GPU:       ${st.gpu.name} (${Math.round(st.gpu.used_mib)}/${Math.round(st.gpu.total_mib)} MiB, ${st.gpu.temp_c}°C, ${st.gpu.util_pct}% util)`);
      }
      if (ptype === "strata") {
        lines.push(
          `Proxies:   lms2-proxy=${st.proxies?.["lms2-proxy"]?.reachable ? "up" : "down"} | lms-proxy=${st.proxies?.["lms-proxy"]?.reachable ? "up" : "down"}`,
          `Idle Auto: ${st.idle_unload_minutes ? st.idle_unload_minutes + " min" : "off"}`,
        );
      } else if (st.models?.length) {
        lines.push(`Models:    ${st.models.slice(0, 8).join(", ")}${st.models.length > 8 ? "…" : ""}`);
      }
      appendTerminalOutput("/status", lines.join("\n"), st.desktop_reachable ? "online" : "offline");
      return true;
    }

    if (cmd === "/context") {
      const last = [...state.messages].reverse().find((m) => m.usage && m.usage.prompt_tokens);
      const used = last ? Number(last.usage.prompt_tokens || 0) : 0;
      const ctx = (last && last.usage.context_native) || 262144;
      const pct = ((used / ctx) * 100).toFixed(2);
      const cache = last && last.usage.cache_n && used ? `${last.usage.cache_n.toLocaleString()} (${Math.round((last.usage.cache_n / used) * 100)}%)` : "n/a";
      const speed = last && last.usage.predicted_per_second ? `${Number(last.usage.predicted_per_second).toFixed(1)} tok/s` : "n/a";
      const barFill = Math.round((Math.min(100, Number(pct)) / 100) * 30);
      const bar = "[" + "█".repeat(barFill) + "░".repeat(30 - barFill) + `] ${pct}%`;
      const lines = [
        `Usage:      ${bar}`,
        `Prompt:     ${used.toLocaleString()} / ${ctx.toLocaleString()} tokens`,
        `KV Cache:   ${cache}`,
        `Speed:      ${speed}`,
        `Messages:   ${state.messages.length} in current conversation`,
        `Compaction: auto at 96,000 tokens`,
      ];
      appendTerminalOutput("/context", lines.join("\n"), `${pct}%`);
      return true;
    }

    if (cmd === "/config" || cmd === "/settings") {
      const lines = [
        `Workspace:        ${getSelectedWorkspace()}`,
        `Backend:          ${$("backend-select").value}`,
        `Proxy:            ${$("proxy-select").value}`,
        `Persona:          ${$("persona-select").value}`,
        `Lightweight:      ${$("toggle-lightweight").checked}`,
        `Auto-approve:     ${$("toggle-allow-all").checked}`,
        `Read outside:     ${$("toggle-outside-reads").checked}`,
        `Review edits:     ${$("toggle-review-edits").checked}`,
        `MCP Servers:      ${state.selectedMcp.length ? state.selectedMcp.join(", ") : "none"}`,
        `Idle unload:      ${$("idle-unload-select").value} min`,
      ];
      appendTerminalOutput(cmd, lines.join("\n"), "session");
      return true;
    }

    if (cmd === "/model") {
      if (!arg) {
        appendTerminalOutput("/model", `Current backend: ${$("backend-select").value}\nUsage: /model strata  or  /model gemini`, "info");
        return true;
      }
      if (arg === "strata" || arg === "primary" || arg === "gemini") {
        $("backend-select").value = arg === "gemini" ? "gemini" : "primary";
        await syncActiveConvSettings();
        appendTerminalOutput(`/model ${arg}`, `Switched active conversation backend to: ${arg}`, "updated");
      } else {
        appendTerminalOutput(`/model ${arg}`, `Unknown backend "${arg}". Choose: strata | gemini`, "error");
      }
      return true;
    }

    if (cmd === "/agents") {
      $("tools-drawer")?.classList.remove("hidden");
      selectDrawerTab("subagents");
      if (_orchRunsCache.length) inspectSubagentRun(_orchRunsCache[0].id);
      return true;
    }

    if (cmd === "/diff") {
      const ws = getSelectedWorkspace();
      const data = await api(`/api/git/diff?path=${encodeURIComponent(ws)}`);
      if (!data.is_git_repo) {
        appendTerminalOutput("/diff", `${ws} is not a Git repository.`, "info");
      } else {
        const body = [data.status ? `--- git status ---\n${data.status}` : "", data.diff || "(working tree clean)"].filter(Boolean).join("\n\n");
        appendTerminalOutput(`/diff (${ws})`, body, data.diff ? "changes" : "clean");
      }
      return true;
    }

    if (cmd === "/wake") {
      const res = await api("/api/strata/wake", { method: "POST" });
      appendTerminalOutput("/wake", `Wake-on-LAN magic packet sent to ${res.mac}\nTargets: ${(res.sent_to || []).join(", ")}`, "sent");
      return true;
    }

    if (cmd === "/load") {
      appendTerminalOutput("/load", "Loading Strata model into VRAM…", "loading");
      const lastPre = $("messages").lastElementChild?.querySelector(".slash-output-body");
      const lastTag = $("messages").lastElementChild?.querySelector(".slash-output-head span:last-child");
      try {
        const res = await api("/api/strata/load", { method: "POST" });
        await refreshStatus();
        if (lastPre) lastPre.textContent = `Loaded model: ${res.status?.model || "ready"}`;
        if (lastTag) lastTag.textContent = "loaded";
      } catch (e) {
        if (lastPre) lastPre.textContent = `Load failed: ${e.message}`;
        if (lastTag) lastTag.textContent = "error";
      }
      return true;
    }

    if (cmd === "/unload") {
      await api("/api/strata/unload", { method: "POST" });
      await refreshStatus();
      appendTerminalOutput("/unload", "Strata model unloaded from GPU VRAM.", "unloaded");
      return true;
    }

    if (cmd === "/clear" || cmd === "/new") {
      await createNewConversation();
      appendTerminalOutput(cmd, "Started a new conversation.", "new");
      return true;
    }

    if (cmd === "/goal") {
      if (!arg) { appendTerminalOutput("/goal", "Usage: /goal <task description>", "error"); return true; }
      return { rewrittenPrompt: `[GOAL MODE — be extra thorough, verify every step end-to-end, and do not stop until the goal is completely achieved]\n\n${arg}` };
    }

    if (cmd === "/plan") {
      if (!arg) { appendTerminalOutput("/plan", "Usage: /plan <task description>", "error"); return true; }
      return { rewrittenPrompt: `[PLAN MODE — explore the workspace first and present a clear, step-by-step implementation plan for review BEFORE making any edits]\n\n${arg}` };
    }

    if (cmd === "/compact") {
      const note = arg ? `\n\nAfter compacting, continue with: ${arg}` : "";
      return { rewrittenPrompt: `Summarize our entire conversation so far into a concise, durable State Snapshot preserving all exact file paths, identifiers, decisions, errors, and open work.${note}` };
    }

    // Unrecognized slash command: show helpful terminal error
    appendTerminalOutput(trimmed, `Unknown slash command: ${cmd}\nType /help to see all available commands.`, "unknown");
    return true;
  }

  async function sendPrompt(rawPrompt) {
    let prompt = rawPrompt.trim();
    if (!prompt && !state.attachments.length) return;
    if (prompt) {
      const slashRes = await handleSlashCommand(prompt);
      if (slashRes === true) return;
      if (slashRes && typeof slashRes === "object" && slashRes.rewrittenPrompt) {
        prompt = slashRes.rewrittenPrompt;
      }
    }

    if (state.attachments.length) {
      const blocks = state.attachments.map((a) =>
        a.binary
          ? `[Attached binary file: ${a.name} saved at ${a.path}]`
          : `[Attached file: ${a.name} (${a.path})]\n\`\`\`\n${a.text}\n\`\`\``
      );
      prompt = (prompt ? prompt + "\n\n" : "") + blocks.join("\n\n");
      state.attachments = [];
      renderAttachments();
    }

    if (!state.activeConvId) await createNewConversation();
    const cid = state.activeConvId;

    // If a turn is already running, queue the follow-up message!
    if (state.streaming) {
      const res = await api(`/api/conversations/${cid}/chat`, { method: "POST", body: JSON.stringify({ prompt }) });
      if (res && res.queued) {
        state.queue = res.queue || [];
        if (res.gen != null) state.turnGen = Number(res.gen);
        renderQueueBanner();
        showToast("Follow-up queued");
      }
      return;
    }

    const userMsg = { id: "u-tmp", role: "user", content: prompt };
    const asstMsg = { id: "a-tmp", role: "assistant", content: "", thoughts: "", tools: [], segments: [], usage: {}, status: "streaming" };
    state.autoScroll = true;
    state.messages.push(userMsg, asstMsg);

    // Append ONLY the two new nodes instead of wiping & re-rendering the entire chat
    const box = $("messages");
    $("empty-state").classList.add("hidden");
    const userRow = renderMessageNode(userMsg, state.messages.length - 2);
    let asstRow = renderMessageNode(asstMsg, state.messages.length - 1);
    box.appendChild(userRow);
    box.appendChild(asstRow);
    scrollToBottom(true);

    const ac = new AbortController();
    state.abortController = ac;
    setStreamingUi(true, "Connecting…");
    let handingOffToQueue = false;

    try {
      const res = await fetch(`/api/conversations/${cid}/chat`, {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ prompt }),
        signal: ac.signal,
      });
      if (res.status === 401) { showLogin(); return; }
      if (!res.ok || !res.body) throw new Error(`HTTP ${res.status}`);

      let term = null;
      let streamErr = null;
      try {
        term = await consumeSseResponse(res, cid, asstMsg, userMsg, asstRow);
      } catch (e) {
        if (e.name === "AbortError") throw e;
        streamErr = e;
      }

      // Auto-recover if the SSE connection dropped mid-turn (network/proxy hiccup)
      if (!term && state.activeConvId === cid && !ac.signal.aborted) {
        for (let attempt = 1; attempt <= 3 && !term && !ac.signal.aborted; attempt++) {
          $("stream-banner-text").textContent = `Connection dropped — reconnecting (${attempt}/3)…`;
          await new Promise((r) => setTimeout(r, 900 * attempt));
          if (state.activeConvId !== cid || ac.signal.aborted) break;
          try {
            // Reset local buffers because /stream replays the full LiveTurn event log
            asstMsg.content = ""; asstMsg.thoughts = ""; asstMsg.tools = []; asstMsg.segments = [];
            const freshRow = renderMessageNode(asstMsg, state.messages.length - 1);
            if (asstRow.isConnected) { asstRow.replaceWith(freshRow); }
            asstRow = freshRow;
            asstRow.dataset.replaced = "1";
            const r2 = await fetch(`/api/conversations/${cid}/stream?gen=${encodeURIComponent(state.turnGen)}`, { credentials: "same-origin", signal: ac.signal });
            if (r2.ok && r2.body) {
              term = await consumeSseResponse(r2, cid, asstMsg, null, asstRow);
              if (term === "idle" || term === "stale") {
                const synced = await api(`/api/conversations/${cid}`).catch(() => null);
                if (synced?.messages) {
                  state.messages = synced.messages;
                  state.turnGen = Number(synced.gen || state.turnGen);
                  renderMessages();
                }
              } else if (term) {
                asstMsg.status = term === "error" ? "error" : "done";
                finalizeAssistantRow(freshRow, asstMsg, state.messages.length - 1);
              }
              streamErr = null;
              break;
            }
          } catch (re) {
            if (re.name === "AbortError") throw re;
            streamErr = re;
          }
        }
        if (streamErr && !term) throw streamErr;
      } else {
        asstMsg.status = term === "error" ? "error" : (term === "cancelled" ? "cancelled" : "done");
        if (state.activeConvId === cid) {
          finalizeAssistantRow(asstRow, asstMsg, state.messages.length - 1);
        }
      }

      updateContextPillFromMessages();
      refreshLiveContext(true);
      notifyTurnDone(asstMsg.content);
      refreshStatus();

      // Check if server auto-started a queued follow-up. Retry briefly: the
      // drain task may not have registered the next turn yet when this turn's
      // stream ends, and missing the handoff leaves the UI stuck until refresh.
      let check = null;
      for (let i = 0; i < 3; i++) {
        check = await api(`/api/conversations/${cid}`).catch(() => null);
        if (check && (check.running || !check.queue?.length)) break;
        await new Promise((r) => setTimeout(r, 400));
      }
      if (check && state.activeConvId === cid) {
        state.queue = check.queue || [];
        if (check.gen != null) state.turnGen = check.gen;
        renderQueueBanner();
        if (check.running) {
          handingOffToQueue = true;
          state.messages = check.messages || [];
          renderMessages();
          reconnectLiveTurn(cid);
        }
      }
    } catch (e) {
      if (e.name !== "AbortError") {
        asstMsg.content += (asstMsg.content ? "\n\n" : "") + `**Error:** ${e.message}`;
        asstMsg.status = "error";
        if (state.activeConvId === cid) {
          const freshRow = renderMessageNode(asstMsg, state.messages.length - 1);
          if (asstRow.isConnected) asstRow.replaceWith(freshRow);
        }
        showToast(e.message, 4500);
      }
    } finally {
      if (!handingOffToQueue && state.abortController === ac) {
        state.abortController = null;
        setStreamingUi(false);
      }
    }
  }

  // ------------------------------------------------------------------ WebSocket PTY Terminal (xterm.js)
  async function initPtyTerminal(forceReconnect = false) {
    if (!window.Terminal) {
      try {
        loadCssOnce("/static/vendor/xterm.min.css");
        await loadScriptOnce("/static/vendor/xterm.min.js");
        await loadScriptOnce("/static/vendor/addon-fit.min.js").catch(() => {});
      } catch {
        showToast("Failed to load terminal assets");
        return;
      }
    }
    if (!window.Terminal) return;
    if (!state.ptyTerm) {
      state.ptyTerm = new window.Terminal({
        cursorBlink: true,
        fontSize: 13,
        fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace',
        theme: { background: "#080b10", foreground: "#e6edf7", cursor: "#60a5fa" },
      });
      if (window.FitAddon) {
        state.ptyFit = new window.FitAddon.FitAddon();
        state.ptyTerm.loadAddon(state.ptyFit);
      }
      state.ptyTerm.open($("xterm-container"));
      state.ptyTerm.onData((data) => {
        if (state.ptyWs && state.ptyWs.readyState === WebSocket.OPEN) state.ptyWs.send(data);
      });
      window.addEventListener("resize", fitPty);
    }
    if (forceReconnect && state.ptyWs) { try { state.ptyWs.close(); } catch {} state.ptyWs = null; }
    if (state.ptyWs && state.ptyWs.readyState <= WebSocket.OPEN) { fitPty(); return; }

    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const ws = new WebSocket(`${proto}//${location.host}/api/terminal/ws?cwd=${encodeURIComponent(getSelectedWorkspace())}`);
    state.ptyWs = ws;
    ws.onopen = () => { state.ptyRetries = 0; fitPty(); state.ptyTerm.focus(); };
    ws.onmessage = (ev) => state.ptyTerm.write(ev.data);
    ws.onclose = () => {
      if (state.ptyWs !== ws) return;
      state.ptyWs = null;
      const termVisible = !$("tools-drawer").classList.contains("hidden") && !$("tab-terminal").classList.contains("hidden");
      if (termVisible && state.ptyRetries < 5) {
        state.ptyRetries += 1;
        const delay = Math.min(8000, 1000 * Math.pow(2, state.ptyRetries - 1));
        state.ptyTerm.write(`\r\n\x1b[33m[PTY disconnected — reconnecting in ${Math.round(delay / 1000)}s…]\x1b[0m\r\n`);
        setTimeout(() => {
          if (!$("tools-drawer").classList.contains("hidden") && !$("tab-terminal").classList.contains("hidden") && !state.ptyWs) {
            initPtyTerminal(false);
          }
        }, delay);
      } else {
        state.ptyTerm.write("\r\n\x1b[33m[PTY disconnected — click Reconnect]\x1b[0m\r\n");
      }
    };
  }

  function fitPty() {
    if (!state.ptyFit || !state.ptyTerm) return;
    try {
      state.ptyFit.fit();
      if (state.ptyWs && state.ptyWs.readyState === WebSocket.OPEN) {
        state.ptyWs.send(JSON.stringify({ type: "resize", cols: state.ptyTerm.cols, rows: state.ptyTerm.rows }));
      }
    } catch {}
  }

  // ------------------------------------------------------------------ Docker, Ops, Files, Diff, Logs, Artifacts
  function selectDrawerTab(name) {
    document.querySelectorAll(".tab-btn").forEach((b) => b.classList.toggle("active", b.dataset.tab === name));
    for (const tab of ["terminal", "docker", "ops", "files", "diff", "logs", "artifacts", "subagents"]) {
      $(`tab-${tab}`)?.classList.toggle("hidden", tab !== name);
    }
    if (name === "terminal") setTimeout(() => initPtyTerminal(false), 30);
    if (name === "docker") loadDockerContainers();
    if (name === "ops") loadOpsPanel();
    if (name === "files") loadFiles(state.filesPath);
    if (name === "diff") loadGitDiff();
    if (name === "logs") loadLogSources();
    if (name === "artifacts") loadArtifacts();
  }

  async function loadOpsPanel() {
    try {
      const [ops, schedData] = await Promise.all([api("/api/ops/summary"), api("/api/schedules")]);
      // Host metrics
      const diskHtml = (ops.disks || []).map((d) => `<div class="ops-metric"><div class="muted small">Disk ${escapeHtml(d.path)}</div><div class="val">${d.used_gb}/${d.total_gb} GB (${d.pct}%)</div></div>`).join("");
      $("ops-metrics").innerHTML = `
        <h4>Host Resources</h4>
        <div class="ops-grid">
          <div class="ops-metric"><div class="muted small">CPU Load (1/5/15m)</div><div class="val">${ops.load.join(" / ")}</div></div>
          <div class="ops-metric"><div class="muted small">RAM Used</div><div class="val">${ops.ram.used_gb} / ${ops.ram.total_gb} GB</div></div>
          ${diskHtml}
        </div>
      `;

      // Homelab scripts
      const scBox = $("ops-scripts");
      scBox.innerHTML = "<h4>Homelab Agent Scripts</h4>";
      for (const s of ops.scripts || []) {
        const row = document.createElement("div");
        row.className = "ops-row";
        row.innerHTML = `<span>${escapeHtml(s.label)} <code class="small muted">${escapeHtml(s.script)}</code></span><div class="docker-btns"><button class="btn btn-primary btn-xs btn-run-sc">▶ Run</button><button class="btn btn-ghost btn-xs btn-log-sc">Log</button></div>`;
        row.querySelector(".btn-run-sc").addEventListener("click", async () => {
          if (!confirm(`Run ${s.script} now?`)) return;
          await api("/api/ops/run-script", { method: "POST", body: JSON.stringify({ script: s.script }) });
          showToast(`Started ${s.script} in background`);
        });
        row.querySelector(".btn-log-sc").addEventListener("click", async () => {
          selectDrawerTab("logs");
          await loadLogSources();
          $("log-source-select").value = s.log_source;
          stopLogStream();
          toggleLogStream();
        });
        scBox.appendChild(row);
      }

      // Fail2Ban
      const f2b = $("ops-f2b");
      f2b.innerHTML = "<h4>Fail2Ban Active Bans</h4>";
      const anyBans = (ops.fail2ban || []).some((j) => j.banned_ips.length > 0);
      if (!anyBans) {
        f2b.innerHTML += '<div class="muted small">No IPs currently banned.</div>';
      } else {
        for (const j of ops.fail2ban || []) {
          for (const ip of j.banned_ips || []) {
            const row = document.createElement("div");
            row.className = "ops-row";
            row.innerHTML = `<span><code class="mono">${escapeHtml(ip)}</code> <span class="badge">${escapeHtml(j.name)}</span></span><button class="btn btn-danger btn-xs btn-unban">Unban</button>`;
            row.querySelector(".btn-unban").addEventListener("click", async () => {
              await api("/api/ops/fail2ban/unban", { method: "POST", body: JSON.stringify({ jail: j.name, ip }) });
              showToast(`Unbanned ${ip} from ${j.name}`);
              loadOpsPanel();
            });
            f2b.appendChild(row);
          }
        }
      }

      // Scheduled Prompts
      const sb = $("ops-schedules");
      sb.innerHTML = `<div class="sec-head"><h4>Scheduled Prompts (Cron)</h4><button id="btn-new-sched" class="btn btn-primary btn-xs">+ New</button></div>`;
      sb.querySelector("#btn-new-sched").addEventListener("click", async () => {
        const name = prompt("Schedule name (e.g. Daily Docker Check):");
        if (!name) return;
        const cron_expr = prompt("5-field cron expression (e.g. '0 8 * * *' for 8 AM daily):", "0 8 * * *");
        if (!cron_expr) return;
        const promptTxt = prompt("Prompt to run:");
        if (!promptTxt) return;
        try {
          await api("/api/schedules", {
            method: "POST",
            body: JSON.stringify({ name, cron_expr, prompt: promptTxt, workspace: getSelectedWorkspace(), backend: $("backend-select").value }),
          });
          showToast("Schedule created!");
          loadOpsPanel();
        } catch (e) { showToast(e.message, 4500); }
      });
      const scheds = schedData.schedules || [];
      if (!scheds.length) {
        sb.insertAdjacentHTML("beforeend", '<div class="muted small">No scheduled prompts yet.</div>');
      } else {
        for (const sc of scheds) {
          const row = document.createElement("div");
          row.className = "ops-row";
          const nextStr = sc.next_run_at ? new Date(sc.next_run_at * 1000).toLocaleString() : "—";
          row.innerHTML = `
            <div style="min-width:0">
              <div><strong>${escapeHtml(sc.name)}</strong> <code class="small muted">${escapeHtml(sc.cron_expr)}</code></div>
              <div class="muted small truncate">Next: ${escapeHtml(nextStr)}${sc.last_status ? ` · Last: ${escapeHtml(sc.last_status)}` : ""}</div>
            </div>
            <div class="docker-btns">
              <button class="btn btn-ghost btn-xs sc-run" title="Run now">▶</button>
              ${sc.last_conversation_id ? '<button class="btn btn-ghost btn-xs sc-open" title="Open last run">↗</button>' : ""}
              <button class="btn btn-ghost btn-xs sc-tog">${sc.enabled ? "On" : "Off"}</button>
              <button class="btn btn-danger btn-xs sc-del">✕</button>
            </div>
          `;
          row.querySelector(".sc-run").addEventListener("click", async () => {
            await api(`/api/schedules/${sc.id}/run`, { method: "POST" });
            showToast(`Triggered "${sc.name}"`);
            loadOpsPanel();
          });
          const openBtn = row.querySelector(".sc-open");
          if (openBtn) openBtn.addEventListener("click", () => selectConversation(sc.last_conversation_id));
          row.querySelector(".sc-tog").addEventListener("click", async () => {
            await api(`/api/schedules/${sc.id}`, { method: "PATCH", body: JSON.stringify({ enabled: !sc.enabled }) });
            loadOpsPanel();
          });
          row.querySelector(".sc-del").addEventListener("click", async () => {
            await api(`/api/schedules/${sc.id}`, { method: "DELETE" });
            loadOpsPanel();
          });
          sb.appendChild(row);
        }
      }
    } catch (e) { showToast(e.message); }
  }

  async function loadDockerContainers() {
    const list = $("docker-list");
    list.innerHTML = '<div class="muted small">Loading containers…</div>';
    try {
      const data = await api("/api/docker/containers");
      list.innerHTML = "";
      for (const c of data.containers || []) {
        const up = c.state === "running";
        const healthy = c.status.includes("unhealthy") ? "offline" : up ? "online" : "offline";
        const card = document.createElement("div");
        card.className = "docker-card";
        card.innerHTML = `
          <div class="docker-head">
            <span class="docker-name"><span class="status-dot ${healthy}"></span><span class="truncate">${escapeHtml(c.name)}</span></span>
            <span class="muted small">${escapeHtml(c.status)}</span>
          </div>
          <div class="muted small mono truncate">${escapeHtml(c.image)}</div>
          <div class="docker-btns">
            <button class="btn btn-ghost btn-xs d-logs">Logs</button>
            ${c.name === "agy-local-web" ? "" : '<button class="btn btn-ghost btn-xs d-restart">↻ Restart</button>'}
            <button class="btn btn-ghost btn-xs d-diag">Ask Agent</button>
          </div>
        `;
        card.querySelector(".d-logs").addEventListener("click", async () => {
          selectDrawerTab("logs");
          await loadLogSources();
          $("log-source-select").value = `docker:${c.name}`;
          stopLogStream();
          toggleLogStream();
        });
        const rst = card.querySelector(".d-restart");
        if (rst) {
          rst.addEventListener("click", async () => {
            if (!confirm(`Restart container "${c.name}"?`)) return;
            await api(`/api/docker/containers/${encodeURIComponent(c.name)}/restart`, { method: "POST" });
            showToast(`Restarted ${c.name}`);
            loadDockerContainers();
          });
        }
        card.querySelector(".d-diag").addEventListener("click", () => {
          $("prompt-input").value = `Check the recent logs and health of Docker container "${c.name}" and diagnose any issues.`;
          $("prompt-input").focus();
        });
        list.appendChild(card);
      }
    } catch (e) { list.innerHTML = `<div class="muted small">${escapeHtml(e.message)}</div>`; }
  }

  async function loadFiles(path) {
    try {
      const data = await api(`/api/files?path=${encodeURIComponent(path)}`);
      state.filesPath = data.path;
      $("files-path").textContent = data.path;
      $("files-path").dataset.parent = data.parent;
      const list = $("files-list");
      list.innerHTML = "";
      for (const e of data.entries) {
        const row = document.createElement("div");
        row.className = "file-row";
        row.innerHTML = `<span>${e.is_dir ? "📁" : "📄"} ${escapeHtml(e.name)}</span><span class="muted small">${e.size != null ? `${e.size} B` : ""}</span>`;
        row.addEventListener("click", () => (e.is_dir ? loadFiles(e.path) : openFilePreview(e.path)));
        list.appendChild(row);
      }
    } catch (e) { showToast(e.message); }
  }

  function setFileEditMode(editing) {
    $("preview-content").classList.toggle("hidden", editing);
    $("preview-editor").classList.toggle("hidden", !editing);
    $("btn-preview-edit").classList.toggle("hidden", editing || state.previewBinary);
    $("btn-preview-save").classList.toggle("hidden", !editing);
    $("btn-preview-cancel").classList.toggle("hidden", !editing);
    if (editing) {
      $("preview-editor").value = state.previewText;
      $("preview-editor").focus();
    }
  }

  async function saveEditedFile() {
    if (!state.previewPath) return;
    const content = $("preview-editor").value;
    try {
      await api("/api/files/write", { method: "PUT", body: JSON.stringify({ path: state.previewPath, content }) });
      state.previewText = content;
      $("preview-content").textContent = content;
      setFileEditMode(false);
      showToast(`Saved ${state.previewPath}`);
    } catch (e) { showToast(`Save failed: ${e.message}`, 4500); }
  }

  async function openFilePreview(path) {
    try {
      const data = await api(`/api/files/read?path=${encodeURIComponent(path)}`);
      state.previewPath = data.path;
      state.previewBinary = Boolean(data.binary);
      state.previewText = data.binary ? "" : data.content;
      $("preview-name").textContent = data.path + (data.truncated ? " (truncated)" : "");
      $("preview-content").textContent = data.binary ? "[Binary file — preview unavailable]" : data.content;
      setFileEditMode(false);
      $("file-preview").classList.remove("hidden");
    } catch (e) { showToast(e.message); }
  }

  async function loadGitDiff() {
    const ws = getSelectedWorkspace();
    $("diff-path").textContent = ws;
    const view = $("diff-view");
    view.innerHTML = '<div class="muted small">Loading git diff…</div>';
    try {
      const data = await api(`/api/git/diff?path=${encodeURIComponent(ws)}`);
      if (!data.is_git_repo) { view.innerHTML = `<div class="muted small">${escapeHtml(ws)} is not a Git repository.</div>`; return; }
      const parts = [];
      if (data.status) parts.push(`<div class="muted small" style="margin-bottom:6px">Status</div><pre class="tool-pre">${escapeHtml(data.status)}</pre>`);
      if (!data.diff) parts.push('<div class="muted small" style="margin-top:8px">Working tree clean.</div>');
      else {
        const linesHtml = data.diff.split("\n").map((ln) => {
          let cls = "diff-line";
          if (ln.startsWith("+") && !ln.startsWith("+++")) cls += " diff-add";
          else if (ln.startsWith("-") && !ln.startsWith("---")) cls += " diff-del";
          else if (ln.startsWith("@@") || ln.startsWith("diff ")) cls += " diff-hunk";
          return `<div class="${cls}">${escapeHtml(ln)}</div>`;
        }).join("");
        parts.push(`<div style="margin-top:8px">${linesHtml}</div>`);
      }
      view.innerHTML = parts.join("");
    } catch (e) { view.innerHTML = `<div class="muted small">${escapeHtml(e.message)}</div>`; }
  }

  async function loadLogSources() {
    const sel = $("log-source-select");
    if (sel.options.length > 0) return;
    try {
      const data = await api("/api/logs/sources");
      sel.innerHTML = "";
      for (const s of data.sources || []) {
        const opt = document.createElement("option");
        opt.value = s.id; opt.textContent = s.label; sel.appendChild(opt);
      }
    } catch (e) { showToast(e.message); }
  }

  function stopLogStream() {
    if (state.logAbort) { state.logAbort.abort(); state.logAbort = null; }
    $("btn-log-toggle").textContent = "Stream";
  }

  async function toggleLogStream() {
    if (state.logAbort) { stopLogStream(); return; }
    const src = $("log-source-select").value;
    if (!src) return;
    const out = $("log-output");
    out.textContent = "";
    const ac = new AbortController();
    state.logAbort = ac;
    $("btn-log-toggle").textContent = "Stop";
    try {
      const res = await fetch(`/api/logs/stream?source=${encodeURIComponent(src)}&tail=120`, { credentials: "same-origin", signal: ac.signal });
      if (!res.ok || !res.body) throw new Error(`HTTP ${res.status}`);
      const reader = res.body.getReader();
      const dec = new TextDecoder();
      let buf = "";
      const lines = [];
      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        buf += dec.decode(value, { stream: true });
        const frames = buf.split("\n\n");
        buf = frames.pop() || "";
        for (const f of frames) {
          const dataLine = f.split("\n").find((l) => l.startsWith("data:"));
          if (!dataLine) continue;
          try { lines.push(JSON.parse(dataLine.slice(5).trim()).line ?? ""); if (lines.length > 500) lines.shift(); } catch {}
        }
        out.textContent = lines.join("\n");
        out.scrollTop = out.scrollHeight;
      }
    } catch (e) { if (e.name !== "AbortError") out.textContent += `\n[Stream error: ${e.message}]`; }
    finally { stopLogStream(); }
  }

  async function loadArtifacts() {
    const url = state.activeConvId ? `/api/artifacts?conversation_id=${encodeURIComponent(state.activeConvId)}` : "/api/artifacts";
    const data = await api(url);
    state.artifacts = data.artifacts || [];
    const list = $("artifacts-list");
    list.innerHTML = "";
    if (!state.artifacts.length) {
      list.innerHTML = '<div class="muted small">No artifacts saved yet. Click "★ Save Artifact" on any assistant reply.</div>';
      return;
    }
    for (const a of state.artifacts) {
      const card = document.createElement("div");
      card.className = "artifact-card";
      card.innerHTML = `
        <div class="docker-head">
          <strong class="small truncate">${escapeHtml(a.title)}</strong>
          <button class="conv-act-btn del" title="Delete">✕</button>
        </div>
        <div class="muted small">${new Date(a.created_at * 1000).toLocaleString()}</div>
      `;
      card.addEventListener("click", (ev) => {
        if (ev.target.closest(".del")) return;
        state.activeArtifact = a;
        $("artifact-title").textContent = a.title;
        $("artifact-body").innerHTML = renderMarkdown(a.content);
        enhanceRenderedMarkdown($("artifact-body"));
        $("artifact-viewer").classList.remove("hidden");
      });
      card.querySelector(".del").addEventListener("click", async (ev) => {
        ev.stopPropagation();
        await api(`/api/artifacts/${a.id}`, { method: "DELETE" });
        loadArtifacts();
      });
      list.appendChild(card);
    }
  }

  // ------------------------------------------------------------------ Command Palette (Ctrl+K)
  function buildPaletteItems() {
    const items = [
      { label: "New conversation", cat: "Action", run: () => createNewConversation() },
      { label: "Wake Strata desktop (WoL)", cat: "Strata", run: () => $("btn-wake").click() },
      { label: "Load Strata model", cat: "Strata", run: () => $("btn-load").click() },
      { label: "Unload Strata model", cat: "Strata", run: () => $("btn-unload").click() },
      { label: "Open PTY Terminal", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("terminal"); } },
      { label: "Open Docker Containers", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("docker"); } },
      { label: "Open Homelab Ops, Fail2Ban & Schedules", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("ops"); } },
      { label: "Download Full Backup (.zip)", cat: "Settings", run: () => { window.location.href = "/api/backup/export"; } },
      { label: "Open Files Browser", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("files"); } },
      { label: "Open Git Diff", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("diff"); } },
      { label: "Open Live Logs", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("logs"); } },
      { label: "Open Artifacts", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("artifacts"); } },
      { label: "Open Agent Inspector", cat: "Subagents", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("subagents"); if (_orchRunsCache.length) inspectSubagentRun(_orchRunsCache[0].id); } },
      { label: "Open Settings, Security & Cloud", cat: "Settings", run: () => openSecurityModal() },
    ];
    for (const w of state.workspaces) {
      items.push({ label: `Workspace: ${w}`, cat: "Workspace", run: () => { setSelectedWorkspace(w); syncActiveConvSettings(); } });
    }
    for (const c of state.conversations.slice(0, 20)) {
      items.push({ label: c.title, cat: "Chat", run: () => selectConversation(c.id) });
    }
    return items;
  }

  function renderPalette(q = "") {
    const query = q.trim().toLowerCase();
    const all = buildPaletteItems();
    state.paletteItems = query ? all.filter((i) => i.label.toLowerCase().includes(query) || i.cat.toLowerCase().includes(query)) : all;
    state.paletteIdx = 0;
    const list = $("palette-list");
    list.innerHTML = "";
    state.paletteItems.forEach((item, idx) => {
      const row = document.createElement("div");
      row.className = "palette-item" + (idx === state.paletteIdx ? " selected" : "");
      row.innerHTML = `<span class="truncate">${escapeHtml(item.label)}</span><span class="palette-cat">${escapeHtml(item.cat)}</span>`;
      row.addEventListener("click", () => { closePalette(); item.run(); });
      list.appendChild(row);
    });
  }

  function openPalette() { $("cmd-palette").classList.remove("hidden"); $("palette-input").value = ""; renderPalette(""); $("palette-input").focus(); }
  function closePalette() { $("cmd-palette").classList.add("hidden"); }

  // ------------------------------------------------------------------ Parallel Subagents & Orchestrator (AGY Online Parity)
  let _orchPollTimer = null;
  let _orchTickTimer = null;
  let _orchRunsCache = [];
  let _orchMaxParallel = 2;
  let _orchActiveCount = 0;
  let _inspectedRunId = null;
  let _inspAbort = null;
  let _orchCollapsed = (() => { try { return localStorage.getItem("agy_orch_collapsed") === "1"; } catch { return false; } })();

  function formatElapsed(createdAt, finishedAt) {
    if (!createdAt) return "";
    const end = finishedAt || (Date.now() / 1000);
    const secs = Math.max(0, Math.round(end - createdAt));
    if (secs < 60) return `${secs}s`;
    const m = Math.floor(secs / 60);
    const s = secs % 60;
    return `${m}m ${String(s).padStart(2, "0")}s`;
  }

  async function loadSubagentSettings() {
    try {
      const s = await api("/api/subagents/settings");
      $("subagents-enabled").checked = Boolean(s.enabled);
      $("subagents-max-parallel").value = String(s.max_parallel ?? 2);
      const nativeEl = $("subagents-native");
      if (nativeEl) nativeEl.checked = Boolean(s.native_enabled);
      const orchOnlyEl = $("subagents-orchestrator-only");
      if (orchOnlyEl) orchOnlyEl.checked = s.orchestrator_only == null ? true : Boolean(s.orchestrator_only);
      _orchMaxParallel = Number(s.max_parallel ?? 2);
      _orchActiveCount = Number(s.active ?? 0);
      const badge = $("subagents-badge");
      const activeEffective = s.max_parallel > 0 && (s.enabled || s.native_enabled);
      badge.textContent = s.max_parallel === 0
        ? "Disabled (0 slots)"
        : (activeEffective ? `Enabled · ${s.active}/${s.max_parallel} active` : "Disabled");
      badge.className = `badge ${activeEffective ? "badge-indigo" : ""}`;
      await loadSubagentRuns();
    } catch (e) {
      showToast(`Subagent settings failed: ${e.message}`);
    }
  }

  async function loadSubagentRuns() {
    const listEl = $("subagents-runs-list");
    if (!listEl) return;
    try {
      const { runs } = await api("/api/subagents");
      if (!runs.length) {
        listEl.innerHTML = `<p class="muted small">No subagent runs yet.</p>`;
        return;
      }
      listEl.innerHTML = runs.map((r) => {
        const st = r.status || "done";
        const ts = new Date((r.created_at || 0) * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
        const roleTag = r.role ? `<span class="agent-role-pill ${roleClass(r.role)}">${escapeHtml(r.role)}</span>` : "";
        const preview = stripMarkdownPreview(r.result || r.error || r.prompt || "", 120);
        const cancelBtn = st === "running"
          ? `<button class="btn btn-ghost btn-xs" data-subagent-cancel="${escapeHtml(r.id)}">Stop</button>` : "";
        const inspBtn = `<button class="btn btn-ghost btn-xs" data-subagent-inspect="${escapeHtml(r.id)}">Inspect</button>`;
        return `<div class="session-row">
          <div style="min-width:0; flex:1;">
            <div style="display:flex; align-items:center; gap:7px;">
              <span class="agent-state-dot ${escapeHtml(st)}">${st === "done" ? "✓" : st === "error" ? "!" : ""}</span>
              ${roleTag}
              <strong class="truncate">${escapeHtml(r.title || "Subagent")}</strong>
            </div>
            <div class="muted tiny" style="margin-top:3px;">${escapeHtml(preview)} · ${escapeHtml(ts)}</div>
          </div>
          <div class="inline-row" style="gap:6px;">
            <span class="agent-status-pill ${escapeHtml(st)}">${escapeHtml(st)}</span>${inspBtn}${cancelBtn}
          </div>
        </div>`;
      }).join("");
      listEl.querySelectorAll("[data-subagent-cancel]").forEach((b) => b.addEventListener("click", async () => {
        try { await api(`/api/subagents/${b.dataset.subagentCancel}/cancel`, { method: "POST" }); showToast("Subagent stopped"); await loadSubagentRuns(); }
        catch (e) { showToast(`Cancel failed: ${e.message}`); }
      }));
      listEl.querySelectorAll("[data-subagent-inspect]").forEach((b) => b.addEventListener("click", () => {
        $("security-modal").classList.add("hidden");
        inspectSubagentRun(b.dataset.subagentInspect);
      }));
    } catch (e) {
      listEl.innerHTML = `<p class="muted small">Failed to load runs: ${escapeHtml(e.message)}</p>`;
    }
  }

  async function saveSubagentSettings() {
    const btn = $("btn-subagents-save");
    const statusEl = $("subagents-save-status");
    btn.disabled = true;
    try {
      const rawMax = parseInt($("subagents-max-parallel").value, 10);
      const maxParallel = Number.isNaN(rawMax) ? 2 : Math.max(0, Math.min(8, rawMax));
      const body = {
        enabled: $("subagents-enabled").checked,
        max_parallel: maxParallel,
      };
      const nativeEl = $("subagents-native");
      if (nativeEl) body.native_enabled = nativeEl.checked;
      const orchOnlyEl = $("subagents-orchestrator-only");
      if (orchOnlyEl) body.orchestrator_only = orchOnlyEl.checked;
      const res = await api("/api/subagents/settings", { method: "PUT", body: JSON.stringify(body) });
      statusEl.textContent = "Saved ✓";
      _orchMaxParallel = Number(res.max_parallel ?? 2);
      _orchActiveCount = Number(res.active ?? 0);
      const activeEffective = res.max_parallel > 0 && (res.enabled || res.native_enabled);
      $("subagents-badge").textContent = res.max_parallel === 0
        ? "Disabled (0 slots)"
        : (activeEffective ? `Enabled · ${res.active}/${res.max_parallel} active` : "Disabled");
      $("subagents-badge").className = `badge ${activeEffective ? "badge-indigo" : ""}`;
      state.subagentsEnabled = Boolean(res.enabled && res.max_parallel > 0);
      updateSubagentBadge();
      if (res.enabled) refreshOrchBoard();
      setTimeout(() => { statusEl.textContent = ""; }, 2500);
    } catch (e) {
      statusEl.textContent = `Save failed: ${e.message}`;
    } finally {
      btn.disabled = false;
    }
  }

  // ------------------------------------------------------- Orchestrator task board (in-chat)
  const ORCH_STATUS_ICON = { running: "⏳", done: "✅", error: "❌", cancelled: "🚫", superseded: "↩️" };

  function orchVisibleRuns(runs) {
    const active = runs.filter((r) => r.status === "running");
    const settled = runs.filter((r) => r.status !== "running").slice(0, 10);
    const seen = new Set();
    const out = [];
    for (const r of [...active, ...settled]) { if (!seen.has(r.id)) { seen.add(r.id); out.push(r); } }
    return out.slice(0, 24);
  }

  async function refreshOrchBoard() {
    const cid = state.activeConvId;
    if (!cid) { renderOrchBoard(); stopOrchPoll(); stopOrchTick(); return; }
    try {
      const { runs } = await api(`/api/subagents?parent=${encodeURIComponent(cid)}`);
      if (state.activeConvId !== cid) return; // stale response guard
      _orchRunsCache = runs || [];
      renderOrchBoard();
      const anyRunning = _orchRunsCache.some((r) => r.status === "running");
      if (anyRunning) { startOrchPoll(); startOrchTick(); } else { stopOrchPoll(); stopOrchTick(); }
      if (_inspectedRunId) {
        const cur = _orchRunsCache.find((r) => r.id === _inspectedRunId);
        if (cur) updateInspectorHeader(cur);
      }
    } catch { /* ignore transient errors */ }
  }

  // Whisper-quiet topbar chip ONLY when subagents are actively running (zero persistent bubble above composer)
  function renderOrchBoard() {
    const chip = $("btn-live-agents");
    const lbl = $("live-agents-label");
    if (!chip || !lbl) return;
    const running = _orchRunsCache.filter((r) => r.status === "running").length;
    chip.classList.toggle("hidden", running === 0);
    if (running > 0) {
      lbl.innerHTML = `${running}<span class="live-agents-word"> ${running === 1 ? "agent running" : "agents running"}</span>`;
    }
  }

  function startOrchPoll() {
    if (_orchPollTimer) return;
    _orchPollTimer = setInterval(() => {
      if (document.visibilityState !== "visible") return;
      refreshOrchBoard();
    }, 2500);
  }
  function stopOrchPoll() { if (_orchPollTimer) { clearInterval(_orchPollTimer); _orchPollTimer = null; } }

  function startOrchTick() {
    if (_orchTickTimer) return;
    _orchTickTimer = setInterval(() => {
      document.querySelectorAll(".orch-elapsed[data-elapsed-start]").forEach((el) => {
        const start = Number(el.dataset.elapsedStart || 0);
        if (start) el.textContent = formatElapsed(start, null);
      });
    }, 1000);
  }
  function stopOrchTick() { if (_orchTickTimer) { clearInterval(_orchTickTimer); _orchTickTimer = null; } }

  // Subagent Live Inspector Drawer (inspect & steer without leaving parent chat)
  function stopSubagentInspectorStream() {
    if (_inspAbort) { try { _inspAbort.abort(); } catch {} _inspAbort = null; }
  }

  function updateInspectorHeader(run) {
    if (!run) return;
    $("sub-insp-title").textContent = run.title || "Subagent";
    const roleEl = $("sub-insp-role-pill");
    if (roleEl) {
      if (run.role) {
        roleEl.textContent = run.role;
        roleEl.className = `agent-role-pill ${roleClass(run.role)}`;
      } else {
        roleEl.className = "agent-role-pill hidden";
      }
    }
    const stEl = $("sub-insp-status");
    const st = run.status || "idle";
    stEl.textContent = st;
    stEl.className = `agent-status-pill ${escapeHtml(st)}`;
    const pills = [];
    if (run.model) pills.push(`<span class="sub-insp-pill">${escapeHtml(run.model)}</span>`);
    const elap = formatElapsed(run.created_at, run.finished_at);
    if (elap) pills.push(`<span class="sub-insp-pill">${escapeHtml(elap)}</span>`);
    if (run.tokens) pills.push(`<span class="sub-insp-pill">${escapeHtml(formatCompactToks(run.tokens))}</span>`);
    if (run.workspace) pills.push(`<span class="sub-insp-pill">${escapeHtml(run.workspace)}</span>`);
    $("sub-insp-meta").innerHTML = pills.join("") || `<span class="muted tiny">${escapeHtml(run.stage || "Ready")}</span>`;
    const prEl = $("sub-insp-prompt");
    if (prEl) {
      if (run.prompt) {
        prEl.classList.remove("hidden");
        prEl.innerHTML = `<div class="agent-task-callout"><div class="agent-task-label">Delegated Task</div>${escapeHtml(run.prompt)}</div>`;
      } else {
        prEl.classList.add("hidden");
      }
    }
    $("btn-sub-insp-open")?.classList.toggle("hidden", !run.child_conversation_id);
    $("btn-sub-insp-synth")?.classList.toggle("hidden", !(st === "done" && run.result));
    $("btn-sub-insp-retry")?.classList.toggle("hidden", !(st === "error" || st === "cancelled"));
    $("btn-sub-insp-cancel")?.classList.toggle("hidden", st !== "running");
    $("sub-insp-steer-form")?.classList.toggle("hidden", st !== "running");
  }

  function renderInspectorThread(messages) {
    const th = $("sub-insp-thread");
    if (!th) return;
    if (!messages || !messages.length) { th.classList.add("hidden"); th.innerHTML = ""; return; }
    th.classList.remove("hidden");
    th.innerHTML = messages.map((m) => `<div class="orch-msg"><b>${escapeHtml(m.role || "coordinator")}:</b> ${escapeHtml(m.text || "")}</div>`).join("");
  }

  async function inspectSubagentRun(rid, focusSteer = false) {
    stopSubagentInspectorStream();
    _inspectedRunId = rid;
    $("tools-drawer")?.classList.remove("hidden");
    selectDrawerTab("subagents");
    const bodyEl = $("sub-insp-body");
    if (bodyEl) bodyEl.innerHTML = `<p class="muted small">Loading subagent…</p>`;
    try {
      const data = await api(`/api/subagents/${encodeURIComponent(rid)}`);
      const run = data.run;
      updateInspectorHeader(run);
      renderInspectorThread(data.messages || []);
      if (focusSteer && run.status === "running") $("sub-insp-steer-input")?.focus();
      if (run.status === "running" && run.child_conversation_id) {
        await attachSubagentInspectorStream(run);
      } else {
        const content = run.result || run.error || run.prompt || "(no output yet)";
        if (bodyEl) bodyEl.innerHTML = renderMarkdown(content, false);
      }
    } catch (e) {
      if (bodyEl) bodyEl.innerHTML = `<p class="muted small">Failed to inspect: ${escapeHtml(e.message)}</p>`;
    }
  }

  async function attachSubagentInspectorStream(run) {
    const bodyEl = $("sub-insp-body");
    if (!bodyEl || !run.child_conversation_id) return;
    const ac = new AbortController();
    _inspAbort = ac;
    let accText = "";
    let accTools = [];
    const renderLive = () => {
      if (_inspAbort !== ac) return;
      const toolHtml = accTools.length
        ? `<div class="muted tiny" style="margin-bottom:8px;">Tools used: ${accTools.map((t) => `<code>${escapeHtml(t)}</code>`).join(" · ")}</div>`
        : "";
      bodyEl.innerHTML = accText
        ? (toolHtml + renderMarkdown(accText, true))
        : (toolHtml + `<div class="sub-insp-waiting"><span class="agent-state-dot running"></span><span>${escapeHtml(run.stage || "Subagent is analyzing and executing tools…")}</span></div>`);
      bodyEl.scrollTop = bodyEl.scrollHeight;
    };
    renderLive();
    try {
      const res = await fetch(`/api/conversations/${encodeURIComponent(run.child_conversation_id)}/stream`, { credentials: "same-origin", signal: ac.signal });
      if (!res.ok || !res.body) return;
      const reader = res.body.getReader();
      const dec = new TextDecoder();
      let buf = "";
      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        buf += dec.decode(value, { stream: true });
        let idx;
        while ((idx = buf.indexOf("\n\n")) !== -1) {
          const frame = buf.slice(0, idx);
          buf = buf.slice(idx + 2);
          let ev = "message", ds = "";
          for (const ln of frame.split("\n")) {
            if (ln.startsWith("event:")) ev = ln.slice(6).trim();
            else if (ln.startsWith("data:")) ds += ln.slice(5).trim();
          }
          if (!ds) continue;
          let p; try { p = JSON.parse(ds); } catch { continue; }
          if (ev === "text" && p.delta) { accText += p.delta; renderLive(); }
          else if (ev === "tool_call" && p.name) { accTools.push(p.name); renderLive(); }
          else if (ev === "done" || ev === "error" || ev === "cancelled") {
            refreshOrchBoard();
            return;
          }
        }
      }
    } catch (e) {
      if (e.name !== "AbortError") { /* ignore transient disconnect */ }
    }
  }

  // Coordinator -> worker steering (opens inline Inspector form instead of window.prompt)
  async function openOrchSteer(rid) {
    await inspectSubagentRun(rid, true);
  }

  // Fan-out batch composer (checklist builder)
  function orchBatchRow(title = "", prompt = "", role = "researcher") {
    const row = document.createElement("div");
    row.className = "orch-batch-row";
    row.innerHTML = `
      <select class="input-select orch-row-role" style="max-width:105px;">
        <option value="researcher" ${role === "researcher" ? "selected" : ""}>Researcher</option>
        <option value="implementer" ${role === "implementer" ? "selected" : ""}>Implementer</option>
        <option value="reviewer" ${role === "reviewer" ? "selected" : ""}>Reviewer</option>
        <option value="worker" ${role === "worker" ? "selected" : ""}>Worker</option>
      </select>
      <input class="input-text orch-row-title" placeholder="Task title" value="${escapeHtml(title)}" style="max-width:120px;" />
      <input class="input-text orch-row-prompt" placeholder="Scoped prompt for this worker…" value="${escapeHtml(prompt)}" />
      <button type="button" class="btn btn-ghost btn-xs orch-row-del" title="Remove task">✕</button>`;
    row.querySelector(".orch-row-del").addEventListener("click", () => row.remove());
    $("orch-batch-rows").appendChild(row);
    row.querySelector(".orch-row-prompt").focus();
  }

  function openOrchBatchPop() {
    if (!state.activeConvId) { showToast("Open a conversation first"); return; }
    const pop = $("orch-batch-pop");
    if (!pop.classList.contains("hidden")) { pop.classList.add("hidden"); return; }
    $("orch-batch-rows").innerHTML = "";
    orchBatchRow(); orchBatchRow();
    pop.classList.remove("hidden");
  }

  async function launchOrchBatch() {
    if (!state.activeConvId) { showToast("Open a conversation first"); return; }
    const tasks = [];
    document.querySelectorAll("#orch-batch-rows .orch-batch-row").forEach((row) => {
      const t = row.querySelector(".orch-row-title").value.trim();
      const p = row.querySelector(".orch-row-prompt").value.trim();
      const role = row.querySelector(".orch-row-role")?.value || "worker";
      if (p) tasks.push({ title: t, prompt: p, role, read_only: role === "researcher" || role === "planner" });
    });
    if (!tasks.length) { showToast("Add at least one task prompt"); return; }
    try {
      const res = await api(`/api/conversations/${state.activeConvId}/subagents/batch`, { method: "POST", body: JSON.stringify({ tasks }) });
      $("orch-batch-pop").classList.add("hidden");
      showToast(`⚡ Batch launched: ${res.runs.length} workers`);
      refreshOrchBoard();
    } catch (e) { showToast(`Batch launch failed: ${e.message}`); }
  }

  function openSubagentSpawnModal() {
    if (!state.activeConvId) { showToast("Open a conversation first"); return; }
    const modal = $("subagent-spawn-modal");
    if (!modal) return;
    $("sub-spawn-error").textContent = "";
    $("sub-spawn-slots").textContent = `${_orchActiveCount}/${_orchMaxParallel} slots`;
    modal.classList.remove("hidden");
    $("sub-spawn-prompt")?.focus();
  }

  function launchSubagentFromChat() {
    openSubagentSpawnModal();
  }

  function updateSubagentBadge() {
    const btn = $("btn-subagents-launch");
    if (btn) btn.classList.toggle("hidden", !state.subagentsEnabled);
    if (!state.subagentsEnabled && !_orchRunsCache.length) { $("orch-board")?.classList.add("hidden"); stopOrchPoll(); stopOrchTick(); }
  }

  async function refreshSubagentsEnabled() {
    try {
      const s = await api("/api/subagents/settings");
      state.subagentsEnabled = Boolean(s.enabled);
      _orchMaxParallel = Number(s.max_parallel ?? 2);
      _orchActiveCount = Number(s.active ?? 0);
      updateSubagentBadge();
      if (state.subagentsEnabled) refreshOrchBoard();
    } catch { state.subagentsEnabled = false; }
  }

  // ------------------------------------------------------------------ Security & Settings Modal (Tabbed)
  function switchSettingsTab(tabName) {
    document.querySelectorAll(".settings-tab").forEach((b) => b.classList.toggle("active", b.dataset.stab === tabName));
    document.querySelectorAll(".settings-pane").forEach((p) => p.classList.toggle("hidden", p.id !== `stab-${tabName}`));
  }

  const CONN_HINTS = {
    llama_cpp: {
      urlPlaceholder: "http://host.docker.internal:8080/v1",
      urlHint: "Default llama-server port is 8080. Use host.docker.internal for host services from Docker.",
      keyLabel: "API Key (optional — for llama-server --api-key)",
      keyReq: false,
      showUrl: true,
      showStrata: false,
      showHeaders: true,
    },
    ollama: {
      urlPlaceholder: "http://host.docker.internal:11434/v1",
      urlHint: "Ollama OpenAI-compatible endpoint (usually port 11434). Run `OLLAMA_HOST=0.0.0.0` on host.",
      keyLabel: "API Key (optional)",
      keyReq: false,
      showUrl: true,
      showStrata: false,
      showHeaders: false,
    },
    lm_studio: {
      urlPlaceholder: "http://host.docker.internal:1234/v1",
      urlHint: "Enable 'Local Server' & 'Serve on Local Network' in LM Studio (default port 1234).",
      keyLabel: "API Key (optional)",
      keyReq: false,
      showUrl: true,
      showStrata: false,
      showHeaders: false,
    },
    openai_compat: {
      urlPlaceholder: "https://openrouter.ai/api/v1  or  https://api.openai.com/v1  or  http://host:8000/v1",
      urlHint: "Works with OpenAI, OpenRouter, vLLM, SGLang, Groq, DeepSeek, Together, LiteLLM, or any /v1 server.",
      keyLabel: "API Key (Bearer token)",
      keyReq: true,
      showUrl: true,
      showStrata: false,
      showHeaders: true,
    },
    strata: {
      urlPlaceholder: "http://192.168.1.50:1234/v1",
      urlHint: "",
      keyLabel: "Strata API Key",
      keyReq: false,
      showUrl: false,
      showStrata: true,
      showHeaders: false,
    },
    gemini: {
      urlPlaceholder: "",
      urlHint: "",
      keyLabel: "Google Gemini API Key (GEMINI_API_KEY)",
      keyReq: true,
      showUrl: false,
      showStrata: false,
      showHeaders: false,
    },
  };

  function applyConnectionTypeUI(ptype, autoSwapUrl = false) {
    const meta = CONN_HINTS[ptype] || CONN_HINTS.openai_compat;
    $("conn-base-url-group").classList.toggle("hidden", !meta.showUrl);
    $("conn-strata-group").classList.toggle("hidden", !meta.showStrata);
    $("conn-headers-group").classList.toggle("hidden", !meta.showHeaders);
    $("conn-base-url").placeholder = meta.urlPlaceholder;
    $("conn-base-url-hint").textContent = meta.urlHint;
    $("conn-api-key-label").innerHTML = meta.keyLabel + (meta.keyReq ? ' <span class="req">*</span>' : "");

    if (autoSwapUrl && state.providerPresets[ptype]?.default_base_url) {
      const cur = $("conn-base-url").value.trim();
      const presetUrls = Object.values(state.providerPresets).map((p) => p.default_base_url).filter(Boolean);
      if (!cur || presetUrls.includes(cur)) {
        $("conn-base-url").value = state.providerPresets[ptype].default_base_url;
      }
    }
    const badge = $("conn-active-badge");
    if (badge) badge.textContent = state.providerPresets[ptype]?.label || ptype;
  }

  function populateConnectionForm(conn) {
    if (!conn) return;
    const ptype = conn.type || "llama_cpp";
    $("conn-type").value = ptype;
    $("conn-base-url").value = conn.base_url || "";
    $("conn-api-key").value = "";
    $("conn-clear-key").checked = false;
    const kb = $("conn-key-badge");
    kb.textContent = conn.has_api_key ? "Configured" : "Not set";
    kb.className = "badge " + (conn.has_api_key ? "badge-green" : "");
    $("conn-model").value = conn.model || "auto";
    $("conn-compaction").value = String(conn.compaction_token_threshold || 96000);
    $("conn-extra-headers").value = conn.extra_headers && Object.keys(conn.extra_headers).length
      ? JSON.stringify(conn.extra_headers)
      : "";
    $("conn-strata-host").value = conn.strata_host || "";
    $("conn-strata-port").value = String(conn.strata_port || 1234);
    $("conn-strata-proxy-mode").value = conn.proxy_mode || "direct";
    $("conn-strata-mac").value = conn.strata_mac || "";
    $("conn-lms2-url").value = conn.lms2_proxy_url || "";
    $("conn-lms-url").value = conn.lms_proxy_url || "";
    $("conn-wol-enabled").checked = Boolean(conn.wol_enabled);
    $("conn-wol-broadcasts").value = (conn.wol_broadcasts || ["255.255.255.255"]).join(", ");
    $("conn-test-result").classList.add("hidden");
    applyConnectionTypeUI(ptype, false);
  }

  function collectConnectionPayload() {
    const ptype = $("conn-type").value;
    let extraHeaders = {};
    const rawHeaders = $("conn-extra-headers").value.trim();
    if (rawHeaders) {
      try {
        const parsed = JSON.parse(rawHeaders);
        if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error("Must be a JSON object");
        extraHeaders = parsed;
      } catch (e) {
        throw new Error(`Invalid Extra Headers JSON: ${e.message}`);
      }
    }
    const payload = {
      type: ptype,
      base_url: $("conn-base-url").value.trim(),
      api_key: $("conn-api-key").value.trim() || null,
      clear_api_key: $("conn-clear-key").checked,
      model: $("conn-model").value.trim() || "auto",
      extra_headers: extraHeaders,
      compaction_token_threshold: Math.max(4000, parseInt($("conn-compaction").value, 10) || 96000),
    };
    if (ptype === "strata") {
      payload.strata_host = $("conn-strata-host").value.trim();
      payload.strata_port = parseInt($("conn-strata-port").value, 10) || 1234;
      payload.strata_mac = $("conn-strata-mac").value.trim();
      payload.wol_enabled = $("conn-wol-enabled").checked;
      payload.wol_broadcasts = $("conn-wol-broadcasts").value.split(",").map((s) => s.trim()).filter(Boolean);
      payload.proxy_mode = $("conn-strata-proxy-mode").value;
      payload.lms2_proxy_url = $("conn-lms2-url").value.trim();
      payload.lms_proxy_url = $("conn-lms-url").value.trim();
    }
    return payload;
  }

  async function runConnectionTest(populateOnly = false) {
    const box = $("conn-test-result");
    let payload;
    try { payload = collectConnectionPayload(); } catch (e) {
      box.className = "conn-test-result err";
      box.textContent = e.message;
      box.classList.remove("hidden");
      return;
    }
    box.className = "conn-test-result";
    box.textContent = populateOnly ? "Fetching models…" : "Testing connection…";
    box.classList.remove("hidden");
    try {
      const res = await api("/api/settings/connection/test", { method: "POST", body: JSON.stringify(payload) });
      const dl = $("conn-model-datalist");
      dl.innerHTML = "";
      for (const m of res.models || []) {
        const opt = document.createElement("option");
        opt.value = m;
        dl.appendChild(opt);
      }
      if (res.ok) {
        const ctxNote = res.context_native ? ` · Context: ${res.context_native.toLocaleString()} tok` : "";
        const latNote = res.latency_ms ? ` (${res.latency_ms}ms)` : "";
        const modelsNote = (res.models && res.models.length)
          ? `Models (${res.models.length}): ${res.models.slice(0, 6).join(", ")}${res.models.length > 6 ? "…" : ""}`
          : "Connected (no models listed on /v1/models)";
        box.className = "conn-test-result ok";
        box.textContent = `✓ Connected${latNote}${ctxNote} — ${modelsNote}`;
        if (populateOnly && res.models?.length && (!$("conn-model").value.trim() || $("conn-model").value.trim() === "auto")) {
          $("conn-model").value = res.models[0];
        }
      } else {
        box.className = "conn-test-result err";
        box.textContent = `✕ ${res.error || "Connection failed"}`;
      }
    } catch (e) {
      box.className = "conn-test-result err";
      box.textContent = `✕ ${e.message}`;
    }
  }

  async function saveConnectionSettings() {
    let payload;
    try { payload = collectConnectionPayload(); } catch (e) { showToast(e.message, 4500); return; }
    try {
      const res = await api("/api/settings/connection", { method: "PUT", body: JSON.stringify(payload) });
      state.connection = res.connection;
      populateConnectionForm(res.connection);
      await refreshStatus();
      showToast(`Saved ${res.connection.label} connection`);
    } catch (e) {
      showToast(e.message, 4500);
    }
  }

  async function openSecurityModal(defaultTab = "conn") {
    $("security-modal").classList.remove("hidden");
    $("totp-setup-box").classList.add("hidden");
    switchSettingsTab(defaultTab);
    const [me, connData] = await Promise.all([
      api("/api/auth/me"),
      api("/api/settings/connection").catch(() => null),
    ]);
    state.totpEnabled = Boolean(me.totp_enabled);
    state.geminiConfigured = Boolean(me.gemini_configured);
    if (connData) {
      state.providerPresets = connData.presets || state.providerPresets;
      state.connection = connData.connection;
      populateConnectionForm(connData.connection);
    }
    updateSecurityBadges();
    await Promise.all([loadSessions(), loadPasskeys(), loadMcpSettings(defaultTab === "mcp"), syncPushUiState()]);
  }

  function updateSecurityBadges() {
    const badge = $("totp-badge");
    badge.textContent = state.totpEnabled ? "Enabled" : "Off";
    badge.className = "badge " + (state.totpEnabled ? "badge-green" : "");
    $("totp-off-panel").classList.toggle("hidden", state.totpEnabled);
    $("totp-on-panel").classList.toggle("hidden", !state.totpEnabled);

    const gb = $("gemini-badge");
    gb.textContent = state.geminiConfigured ? "Configured" : "Not configured";
    gb.className = "badge " + (state.geminiConfigured ? "badge-green" : "");
  }

  async function loadSessions() {
    const data = await api("/api/security/sessions");
    const list = $("sessions-list");
    list.innerHTML = "";
    for (const s of data.sessions || []) {
      const row = document.createElement("div");
      row.className = "session-row";
      row.innerHTML = `
        <div style="min-width:0">
          <div><strong>${escapeHtml(s.ip || "local")}</strong> ${s.is_current ? '<span class="badge badge-green">This device</span>' : ""}</div>
          <div class="muted small truncate">${escapeHtml((s.user_agent || "Unknown").slice(0, 48))} · ${new Date(s.last_seen * 1000).toLocaleString()}</div>
        </div>
        ${s.is_current ? "" : '<button class="btn btn-danger btn-xs btn-rev">Revoke</button>'}
      `;
      const rev = row.querySelector(".btn-rev");
      if (rev) rev.addEventListener("click", async () => { await api(`/api/security/sessions/${s.id}`, { method: "DELETE" }); showToast("Session revoked"); loadSessions(); });
      list.appendChild(row);
    }
  }

  // ------------------------------------------------------------------ Event Wiring
  function wireEvents() {
    document.addEventListener("keydown", (ev) => {
      if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "k") {
        ev.preventDefault();
        if ($("cmd-palette").classList.contains("hidden")) openPalette();
        else closePalette();
      } else if (ev.key === "Escape") {
        closePalette();
        $("templates-popover").classList.add("hidden");
        $("security-modal").classList.add("hidden");
      }
    });

    $("btn-cmd-palette").addEventListener("click", openPalette);
    $("cmd-palette").addEventListener("click", (ev) => { if (ev.target === $("cmd-palette")) closePalette(); });
    $("palette-input").addEventListener("input", (ev) => renderPalette(ev.target.value));
    $("palette-input").addEventListener("keydown", (ev) => {
      if (!state.paletteItems.length) return;
      if (ev.key === "ArrowDown") { ev.preventDefault(); state.paletteIdx = (state.paletteIdx + 1) % state.paletteItems.length; }
      else if (ev.key === "ArrowUp") { ev.preventDefault(); state.paletteIdx = (state.paletteIdx - 1 + state.paletteItems.length) % state.paletteItems.length; }
      else if (ev.key === "Enter") { ev.preventDefault(); const it = state.paletteItems[state.paletteIdx]; closePalette(); it?.run(); return; }
      else return;
      [...$("palette-list").children].forEach((el, i) => el.classList.toggle("selected", i === state.paletteIdx));
    });

    $("login-form").addEventListener("submit", async (ev) => {
      ev.preventDefault();
      $("login-error").classList.add("hidden");
      try {
        const res = await api("/api/auth/login", {
          method: "POST",
          body: JSON.stringify({ username: $("login-user").value, password: $("login-pass").value, totp_code: $("login-totp").value.trim() || null }),
        });
        state.user = res.username;
        $("login-totp").value = "";
        $("login-totp-wrap").classList.add("hidden");
        await bootApp();
      } catch (e) {
        if (e.data && e.data.totp_required) { $("login-totp-wrap").classList.remove("hidden"); $("login-totp").focus(); }
        $("login-error").textContent = e.message;
        $("login-error").classList.remove("hidden");
      }
    });

    const msgBox = $("messages");
    let touchStartY = 0;
    msgBox.addEventListener("wheel", (ev) => {
      if (ev.deltaY < 0) {
        state.autoScroll = false;
        updateJumpButton();
      }
    }, { passive: true });
    msgBox.addEventListener("touchstart", (ev) => {
      if (ev.touches.length) touchStartY = ev.touches[0].clientY;
    }, { passive: true });
    msgBox.addEventListener("touchmove", (ev) => {
      if (ev.touches.length && ev.touches[0].clientY > touchStartY + 8) {
        state.autoScroll = false;
        updateJumpButton();
      }
    }, { passive: true });
    msgBox.addEventListener("scroll", () => {
      const gap = msgBox.scrollHeight - msgBox.scrollTop - msgBox.clientHeight;
      if (gap <= 24) state.autoScroll = true;
      else if (gap > 80) state.autoScroll = false;
      const btn = $("btn-jump-bottom");
      if (btn) btn.classList.toggle("hidden", state.autoScroll || gap <= 120);
    }, { passive: true });
    $("btn-jump-bottom").addEventListener("click", () => scrollToBottom(true));

    $("btn-passkey-login").addEventListener("click", loginWithPasskey);
    $("btn-passkey-register").addEventListener("click", registerPasskey);
    $("btn-download-backup").addEventListener("click", () => { window.location.href = "/api/backup/export"; });
    $("toggle-group-ws").checked = state.groupByWorkspace;
    $("toggle-group-ws").addEventListener("change", (ev) => {
      state.groupByWorkspace = ev.target.checked;
      localStorage.setItem("agy_group_ws", state.groupByWorkspace ? "1" : "0");
      renderConversations();
    });
    $("btn-refresh-ops").addEventListener("click", loadOpsPanel);
    $("btn-preview-edit").addEventListener("click", () => setFileEditMode(true));
    $("btn-preview-cancel").addEventListener("click", () => setFileEditMode(false));
    $("btn-preview-save").addEventListener("click", saveEditedFile);
    $("preview-editor").addEventListener("keydown", (ev) => {
      if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "s") { ev.preventDefault(); saveEditedFile(); }
    });

    $("btn-logout").addEventListener("click", async () => {
      await api("/api/auth/logout", { method: "POST" }).catch(() => {});
      try {
        localStorage.removeItem("agy_boot_cache");
        localStorage.removeItem("agy_last_cid");
      } catch {}
      try { navigator.serviceWorker?.controller?.postMessage({ type: "PURGE_CACHE" }); } catch {}
      showLogin();
    });
    $("btn-open-sidebar").addEventListener("click", openSidebar);
    $("btn-close-sidebar").addEventListener("click", closeSidebar);
    $("drawer-backdrop").addEventListener("click", closeSidebar);
    $("btn-new-chat").addEventListener("click", createNewConversation);

    $("workspace-select").addEventListener("change", () => {
      const isCustom = $("workspace-select").value === "__custom__";
      $("workspace-custom").classList.toggle("hidden", !isCustom);
      if (!isCustom) syncActiveConvSettings();
    });
    $("workspace-custom").addEventListener("change", syncActiveConvSettings);
    $("backend-select").addEventListener("change", syncActiveConvSettings);
    $("persona-select").addEventListener("change", syncActiveConvSettings);
    $("proxy-select").addEventListener("change", syncActiveConvSettings);
    $("toggle-lightweight").addEventListener("change", syncActiveConvSettings);
    $("toggle-allow-all").addEventListener("change", syncActiveConvSettings);
    $("toggle-outside-reads").addEventListener("change", syncActiveConvSettings);
    $("toggle-review-edits").addEventListener("change", syncActiveConvSettings);

    $("idle-unload-select").addEventListener("change", async () => {
      const mins = Number($("idle-unload-select").value);
      await api("/api/settings", { method: "PATCH", body: JSON.stringify({ idle_unload_minutes: mins }) });
      showToast(mins ? `Auto-unload set to ${mins} min` : "Auto-unload disabled");
    });

    $("conv-search").addEventListener("input", () => {
      clearTimeout(state.searchTimer);
      state.searchTimer = setTimeout(() => loadConversations($("conv-search").value), 220);
    });

    $("btn-notify").addEventListener("click", async () => {
      if (state.notifyEnabled) await disableWebPush();
      else await enableWebPush();
    });
    $("btn-push-toggle")?.addEventListener("click", async () => {
      const active = await syncPushUiState();
      if (active || state.notifyEnabled) await disableWebPush();
      else await enableWebPush();
    });
    $("btn-push-test")?.addEventListener("click", async () => {
      try {
        const res = await api("/api/push/test", { method: "POST" });
        showToast(res.ok ? `Test push sent (${res.sent} device${res.sent > 1 ? "s" : ""})` : (res.error || "No active push subscriptions — click Enable Push first"), 4500);
      } catch (e) { showToast(e.message, 4500); }
    });

    $("btn-refresh-status").addEventListener("click", refreshStatus);
    $("btn-wake").addEventListener("click", async () => { try { await api("/api/strata/wake", { method: "POST" }); showToast("Wake-on-LAN sent"); } catch (e) { showToast(e.message); } });
    $("btn-load").addEventListener("click", async () => { showToast("Loading Strata…"); try { await api("/api/strata/load", { method: "POST" }); await refreshStatus(); showToast("Strata loaded"); } catch (e) { showToast(e.message, 4500); } });
    $("btn-unload").addEventListener("click", async () => { try { await api("/api/strata/unload", { method: "POST" }); await refreshStatus(); showToast("Strata unloaded"); } catch (e) { showToast(e.message); } });

    // Attachments & Drag/Drop
    $("btn-attach").addEventListener("click", () => $("file-upload-input").click());
    $("file-upload-input").addEventListener("change", (ev) => { if (ev.target.files?.length) uploadAttachments(ev.target.files); ev.target.value = ""; });
    const dropZone = $("chat-drop-zone");
    dropZone.addEventListener("dragover", (ev) => { ev.preventDefault(); dropZone.classList.add("drag-over"); });
    dropZone.addEventListener("dragleave", () => dropZone.classList.remove("drag-over"));
    dropZone.addEventListener("drop", (ev) => {
      ev.preventDefault();
      dropZone.classList.remove("drag-over");
      if (ev.dataTransfer?.files?.length) uploadAttachments(ev.dataTransfer.files);
    });

    // Templates
    $("btn-templates").addEventListener("click", () => $("templates-popover").classList.toggle("hidden"));
    $("btn-add-template").addEventListener("click", async () => {
      const name = prompt("Template name:");
      if (!name) return;
      const body = prompt("Template prompt text:");
      if (!body) return;
      const res = await api("/api/templates", { method: "POST", body: JSON.stringify({ name, prompt: body }) });
      state.templates.push(res.template);
      renderTemplates();
    });

    $("btn-clear-queue").addEventListener("click", async () => {
      if (!state.activeConvId) return;
      await api(`/api/conversations/${state.activeConvId}/queue`, { method: "DELETE" });
      state.queue = [];
      renderQueueBanner();
    });

    // Tools Drawer
    $("btn-terminal").addEventListener("click", () => {
      $("tools-drawer").classList.toggle("hidden");
      if ($("tools-drawer").classList.contains("hidden")) stopLogStream();
      else {
        const activeTab = document.querySelector(".tab-btn.active")?.dataset.tab || "terminal";
        selectDrawerTab(activeTab);
      }
    });
    $("btn-close-tools").addEventListener("click", () => { $("tools-drawer").classList.add("hidden"); stopLogStream(); });
    document.querySelectorAll(".tab-btn").forEach((b) => b.addEventListener("click", () => selectDrawerTab(b.dataset.tab)));
    const decodePtySeq = (s) =>
      String(s || "").replace(/\\x([0-9a-fA-F]{2})|\\u([0-9a-fA-F]{4})|\\t|\\r|\\n/g, (m, hx, ux) => {
        if (hx) return String.fromCharCode(parseInt(hx, 16));
        if (ux) return String.fromCharCode(parseInt(ux, 16));
        return m === "\\t" ? "\t" : m === "\\r" ? "\r" : "\n";
      });
    document.querySelectorAll(".pty-key").forEach((b) => b.addEventListener("click", () => {
      const seq = decodePtySeq(b.dataset.seq);
      if (state.ptyWs && state.ptyWs.readyState === WebSocket.OPEN) state.ptyWs.send(seq);
      state.ptyTerm?.focus();
    }));
    $("btn-pty-reconnect").addEventListener("click", () => initPtyTerminal(true));
    $("btn-refresh-docker").addEventListener("click", loadDockerContainers);
    $("btn-files-up").addEventListener("click", () => loadFiles($("files-path").dataset.parent || "/"));
    $("btn-preview-close").addEventListener("click", () => $("file-preview").classList.add("hidden"));
    $("btn-preview-ask").addEventListener("click", () => { if (state.previewPath) { $("prompt-input").value = `Inspect ${state.previewPath}`; $("prompt-input").focus(); } });
    $("btn-refresh-diff").addEventListener("click", loadGitDiff);
    $("btn-log-toggle").addEventListener("click", toggleLogStream);
    $("btn-refresh-artifacts").addEventListener("click", loadArtifacts);
    $("btn-artifact-close").addEventListener("click", () => $("artifact-viewer").classList.add("hidden"));
    $("btn-artifact-copy").addEventListener("click", async () => { if (state.activeArtifact) { await navigator.clipboard.writeText(state.activeArtifact.content); showToast("Artifact copied"); } });
    $("btn-artifact-dl").addEventListener("click", () => {
      if (!state.activeArtifact) return;
      const blob = new Blob([state.activeArtifact.content], { type: "text/markdown" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `${state.activeArtifact.title.replace(/[^a-zA-Z0-9._-]+/g, "_")}.md`;
      a.click();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    });

    // Security & Settings Modal
    $("btn-security").addEventListener("click", () => { closeSidebar(); openSecurityModal("conn"); });
    $("btn-open-mcp-settings")?.addEventListener("click", () => { closeSidebar(); openSecurityModal("mcp"); });
    $("btn-close-security").addEventListener("click", () => $("security-modal").classList.add("hidden"));
    $("security-modal").addEventListener("click", (ev) => { if (ev.target === $("security-modal")) $("security-modal").classList.add("hidden"); });
    document.querySelectorAll(".settings-tab").forEach((btn) => {
      btn.addEventListener("click", () => {
        switchSettingsTab(btn.dataset.stab);
        if (btn.dataset.stab === "mcp") loadMcpSettings(true);
        if (btn.dataset.stab === "subagents") loadSubagentSettings();
      });
    });
    $("mcp-search")?.addEventListener("input", renderMcpTable);
    $("mcp-filter")?.addEventListener("change", renderMcpTable);
    $("btn-subagents-launch")?.addEventListener("click", launchSubagentFromChat);
    $("btn-subagents-save")?.addEventListener("click", saveSubagentSettings);
    $("btn-subagents-refresh")?.addEventListener("click", loadSubagentRuns);
    $("orch-head")?.addEventListener("click", (ev) => {
      if (ev.target.closest("button")) return;
      _orchCollapsed = !_orchCollapsed;
      try { localStorage.setItem("agy_orch_collapsed", _orchCollapsed ? "1" : "0"); } catch {}
      $("orch-board")?.classList.toggle("collapsed", _orchCollapsed);
    });
    $("btn-orch-toggle")?.addEventListener("click", () => {
      _orchCollapsed = !_orchCollapsed;
      try { localStorage.setItem("agy_orch_collapsed", _orchCollapsed ? "1" : "0"); } catch {}
      $("orch-board")?.classList.toggle("collapsed", _orchCollapsed);
    });
    $("btn-live-agents")?.addEventListener("click", () => {
      const runningRun = _orchRunsCache.find((r) => r.status === "running") || _orchRunsCache[0];
      if (runningRun) inspectSubagentRun(runningRun.id);
      else { $("tools-drawer")?.classList.remove("hidden"); selectDrawerTab("subagents"); }
    });
    // Delegated click handler on #messages for inline subagent Inspect & Copy buttons
    $("messages")?.addEventListener("click", async (ev) => {
      const inspBtn = ev.target.closest("[data-sub-inspect]");
      if (inspBtn) {
        ev.preventDefault();
        ev.stopPropagation();
        const tid = inspBtn.dataset.subInspect;
        const match = _orchRunsCache.find((r) => r.id === tid);
        if (match) { inspectSubagentRun(match.id); return; }
        // Fallback: inspect inline tool payload directly if no DB run row matches
        for (const m of state.messages) {
          const t = (m.tools || []).find((x) => x.id === tid);
          if (t) {
            inspectSubagentRun(t.id);
            return;
          }
        }
        return;
      }
      const copyBtn = ev.target.closest("[data-sub-copy]");
      if (copyBtn) {
        ev.preventDefault();
        ev.stopPropagation();
        const tid = copyBtn.dataset.subCopy;
        for (const m of state.messages) {
          const t = (m.tools || []).find((x) => x.id === tid);
          if (t?.result) {
            await navigator.clipboard?.writeText(t.result).catch(() => {});
            showToast("Subagent report copied");
            return;
          }
        }
      }
    });
    $("btn-back-to-parent")?.addEventListener("click", () => {
      if (_activeParentConvId) selectConversation(_activeParentConvId);
    });
    // Subagent Inspector drawer actions
    $("btn-sub-insp-open")?.addEventListener("click", () => {
      const r = _orchRunsCache.find((x) => x.id === _inspectedRunId);
      if (r?.child_conversation_id) selectConversation(r.child_conversation_id, null, state.activeConvId);
    });
    $("btn-sub-insp-synth")?.addEventListener("click", async () => {
      if (!_inspectedRunId) return;
      try { await api(`/api/subagents/${_inspectedRunId}/synthesize`, { method: "POST" }); showToast("↙ Inserted result into parent chat"); }
      catch (e) { showToast(`Insert failed: ${e.message}`); }
    });
    $("btn-sub-insp-retry")?.addEventListener("click", async () => {
      if (!_inspectedRunId) return;
      try {
        const res = await api(`/api/subagents/${_inspectedRunId}/retry`, { method: "POST" });
        showToast("↻ Retrying subagent…");
        refreshOrchBoard();
        if (res?.run?.id) inspectSubagentRun(res.run.id);
      } catch (e) { showToast(`Retry failed: ${e.message}`); }
    });
    $("btn-sub-insp-cancel")?.addEventListener("click", async () => {
      if (!_inspectedRunId) return;
      try { await api(`/api/subagents/${_inspectedRunId}/cancel`, { method: "POST" }); showToast("Subagent cancelled"); }
      catch (e) { showToast(`Cancel failed: ${e.message}`); }
      refreshOrchBoard();
    });
    $("sub-insp-steer-form")?.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      if (!_inspectedRunId) return;
      const inp = $("sub-insp-steer-input");
      const text = (inp?.value || "").trim();
      if (!text) return;
      try {
        const res = await api(`/api/subagents/${_inspectedRunId}/steer`, { method: "POST", body: JSON.stringify({ text }) });
        inp.value = "";
        renderInspectorThread(res.messages || []);
        showToast("💬 Steering instruction sent");
      } catch (e) { showToast(`Steer failed: ${e.message}`); }
    });
    $("btn-mcp-scan")?.addEventListener("click", () => loadMcpSettings(true));
    $("btn-mcp-add-toggle")?.addEventListener("click", () => $("mcp-add-panel")?.classList.toggle("hidden"));
    $("btn-mcp-add-close")?.addEventListener("click", () => $("mcp-add-panel")?.classList.add("hidden"));
    $("mcp-new-transport")?.addEventListener("change", (ev) => {
      const isHttp = ev.target.value === "http";
      $("mcp-new-stdio-fields")?.classList.toggle("hidden", isHttp);
      $("mcp-new-http-fields")?.classList.toggle("hidden", !isHttp);
    });
    $("mcp-add-form")?.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const transport = $("mcp-new-transport").value;
      const body = {
        name: $("mcp-new-name").value.trim(),
        transport,
        command: transport === "stdio" ? $("mcp-new-cmd").value.trim() : "",
        args: transport === "stdio" ? $("mcp-new-args").value.trim().split(/\s+/).filter(Boolean) : [],
        url: transport === "http" ? $("mcp-new-url").value.trim() : "",
        description: $("mcp-new-desc").value.trim(),
        enabled: $("mcp-new-enabled").checked,
      };
      try {
        const res = await api("/api/mcp/servers", { method: "POST", body: JSON.stringify(body) });
        state.mcpCatalog = res.servers || [];
        renderMcpList();
        renderMcpTable();
        $("mcp-add-form").reset();
        $("mcp-add-panel").classList.add("hidden");
        showToast(`Saved MCP server "${body.name}"`);
      } catch (e) { showToast(e.message, 4500); }
    });
    $("btn-mcp-import-json")?.addEventListener("click", async () => {
      const txt = $("mcp-import-json").value.trim();
      if (!txt) return;
      try {
        const res = await api("/api/mcp/import-json", { method: "POST", body: JSON.stringify({ json_text: txt, auto_enable: true }) });
        state.mcpCatalog = res.servers || [];
        renderMcpList();
        renderMcpTable();
        $("mcp-import-json").value = "";
        $("mcp-add-panel").classList.add("hidden");
        showToast(`Imported ${res.imported_count} MCP server(s)`);
      } catch (e) { showToast(e.message, 4500); }
    });
    $("btn-mcp-add-dir")?.addEventListener("click", async () => {
      const dir = $("mcp-scan-dir-input").value.trim();
      if (!dir) return;
      const next = [...new Set([...(state.mcpScanDirs || []), dir])];
      const res = await api("/api/mcp/scan-dirs", { method: "PUT", body: JSON.stringify({ dirs: next }) });
      state.mcpScanDirs = res.scan_dirs || [];
      $("mcp-scan-dir-input").value = "";
      await loadMcpSettings(true);
    });
    $("conn-type").addEventListener("change", (ev) => applyConnectionTypeUI(ev.target.value, true));
    $("btn-conn-test").addEventListener("click", () => runConnectionTest(false));
    $("btn-conn-fetch").addEventListener("click", () => runConnectionTest(true));
    $("btn-conn-save").addEventListener("click", saveConnectionSettings);
    $("btn-conn-save-profile")?.addEventListener("click", async () => {
      const defName = $("conn-type").options[$("conn-type").selectedIndex]?.text.split("(")[0].trim() || "My LLM";
      const name = prompt("Profile name (e.g. Desktop Strata, Local llama.cpp, OpenRouter):", defName);
      if (!name || !name.trim()) return;
      try {
        const payload = collectConnectionPayload();
        const res = await api("/api/settings/profiles", { method: "POST", body: JSON.stringify({ name: name.trim(), connection: payload }) });
        state.profiles = res.profiles || [];
        renderProfilesUi();
        showToast(`Saved profile "${name.trim()}"`);
      } catch (e) { showToast(e.message, 4500); }
    });
    $("profile-switcher")?.addEventListener("change", async (ev) => {
      const pid = ev.target.value;
      ev.target.value = "";
      if (pid) await activateProfile(pid);
    });
    $("btn-save-gemini-key").addEventListener("click", async () => {
      const res = await api("/api/settings", { method: "PATCH", body: JSON.stringify({ gemini_api_key: $("gemini-key-input").value.trim() }) });
      state.geminiConfigured = Boolean(res.gemini_configured);
      $("gemini-key-input").value = "";
      updateSecurityBadges();
      showToast(state.geminiConfigured ? "Gemini API key saved" : "Gemini API key cleared");
    });
    $("persona-form").addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const res = await api("/api/personas", { method: "POST", body: JSON.stringify({ name: $("persona-name").value, instructions: $("persona-instr").value }) });
      state.personas.push(res.persona);
      populatePersonas();
      $("persona-name").value = ""; $("persona-instr").value = "";
      showToast(`Added persona "${res.persona.name}"`);
    });
    $("btn-totp-setup").addEventListener("click", async () => {
      try {
        const data = await api("/api/security/totp/setup", { method: "POST" });
        const qrBox = $("totp-qr");
        qrBox.textContent = "";
        const img = document.createElement("img");
        img.alt = "2FA QR code";
        img.style.cssText = "max-width:200px; height:auto; display:block;";
        img.src = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(String(data.qr_svg || ""))}`;
        qrBox.appendChild(img);
        $("totp-secret-text").textContent = data.secret;
        $("totp-setup-box").classList.remove("hidden");
        $("totp-verify-input").focus();
      } catch (e) { showToast(e.message, 4000); }
    });
    $("btn-totp-confirm").addEventListener("click", async () => {
      try {
        await api("/api/security/totp/enable", { method: "POST", body: JSON.stringify({ code: $("totp-verify-input").value.trim() }) });
        state.totpEnabled = true; updateSecurityBadges(); $("totp-setup-box").classList.add("hidden"); $("totp-verify-input").value = ""; showToast("2FA enabled!");
      } catch (e) { showToast(e.message, 4000); }
    });
    $("btn-totp-disable").addEventListener("click", async () => {
      try {
        await api("/api/security/totp/disable", { method: "POST", body: JSON.stringify({ current_password: $("totp-disable-pw").value }) });
        state.totpEnabled = false; $("totp-disable-pw").value = ""; updateSecurityBadges(); showToast("2FA disabled");
      } catch (e) { showToast(e.message, 4000); }
    });
    $("pw-form").addEventListener("submit", async (ev) => {
      ev.preventDefault();
      try {
        await api("/api/security/password", { method: "POST", body: JSON.stringify({ current_password: $("pw-current").value, new_password: $("pw-new").value }) });
        $("pw-current").value = ""; $("pw-new").value = ""; showToast("Password updated!");
      } catch (e) { showToast(e.message, 4000); }
    });
    $("btn-revoke-others").addEventListener("click", async () => {
      const res = await api("/api/security/sessions/revoke-others", { method: "POST" });
      showToast(`Revoked ${res.revoked} other session(s)`);
      loadSessions();
    });

    // Prompt composer
    document.querySelectorAll(".chip").forEach((chip) => chip.addEventListener("click", () => sendPrompt(chip.dataset.prompt)));
    const input = $("prompt-input");
    // Clipboard screenshot / image paste support (Ctrl+V)
    input.addEventListener("paste", async (ev) => {
      const items = ev.clipboardData?.items;
      if (!items) return;
      const files = [];
      for (const it of items) {
        if (it.kind === "file") {
          const f = it.getAsFile();
          if (f) files.push(f);
        }
      }
      if (files.length) {
        ev.preventDefault();
        showToast(`Uploading ${files.length} pasted file${files.length > 1 ? "s" : ""}…`);
        await uploadAttachments(files);
      }
    });

    input.addEventListener("input", () => {
      input.style.height = "auto";
      input.style.height = Math.min(input.scrollHeight, 180) + "px";
      saveDraft(state.activeConvId, input.value);
      renderSlashPopover(input.value);
    });
    input.addEventListener("blur", () => setTimeout(hideSlashPopover, 120));
    input.addEventListener("keydown", (ev) => {
      if (state.slashMatches.length) {
        if (ev.key === "ArrowDown") {
          ev.preventDefault();
          state.slashIdx = (state.slashIdx + 1) % state.slashMatches.length;
          renderSlashPopover(input.value);
          return;
        }
        if (ev.key === "ArrowUp") {
          ev.preventDefault();
          state.slashIdx = (state.slashIdx - 1 + state.slashMatches.length) % state.slashMatches.length;
          renderSlashPopover(input.value);
          return;
        }
        if (ev.key === "Tab" || (ev.key === "Enter" && !ev.shiftKey)) {
          const picked = state.slashMatches[state.slashIdx];
          if (picked && input.value.trim() !== picked.cmd) {
            ev.preventDefault();
            input.value = picked.args ? `${picked.cmd} ` : picked.cmd;
            hideSlashPopover();
            if (!picked.args && ev.key === "Enter") $("composer").requestSubmit();
            return;
          }
        }
        if (ev.key === "Escape") { hideSlashPopover(); return; }
      }
      // Terminal-style prompt history with ArrowUp / ArrowDown
      if (ev.key === "ArrowUp" && (!input.value || state.promptHistoryIdx >= 0) && input.selectionStart === 0) {
        const userPrompts = state.messages.filter((m) => m.role === "user" && m.content).map((m) => m.content);
        if (userPrompts.length) {
          ev.preventDefault();
          state.promptHistoryIdx = state.promptHistoryIdx < 0 ? userPrompts.length - 1 : Math.max(0, state.promptHistoryIdx - 1);
          input.value = userPrompts[state.promptHistoryIdx];
          input.style.height = "auto";
          input.style.height = Math.min(input.scrollHeight, 180) + "px";
          return;
        }
      }
      if (ev.key === "ArrowDown" && state.promptHistoryIdx >= 0) {
        const userPrompts = state.messages.filter((m) => m.role === "user" && m.content).map((m) => m.content);
        ev.preventDefault();
        state.promptHistoryIdx += 1;
        if (state.promptHistoryIdx >= userPrompts.length) {
          state.promptHistoryIdx = -1;
          input.value = "";
        } else {
          input.value = userPrompts[state.promptHistoryIdx];
        }
        input.style.height = "auto";
        input.style.height = Math.min(input.scrollHeight, 180) + "px";
        return;
      }
      if (ev.key === "Enter" && !ev.shiftKey && window.innerWidth > 900) { ev.preventDefault(); hideSlashPopover(); $("composer").requestSubmit(); }
    });
    $("composer").addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const text = input.value.trim();
      input.value = ""; input.style.height = "auto";
      state.promptHistoryIdx = -1;
      saveDraft(state.activeConvId, "");
      await sendPrompt(text);
    });
    // Lazy-load full tool output when expanding a truncated tool card
    $("messages").addEventListener("toggle", async (ev) => {
      const det = ev.target;
      if (!det || !det.matches?.("details.tool-card[data-truncated='1']") || !det.open) return;
      const mid = det.dataset.msgId;
      const tid = det.dataset.toolId;
      if (!mid || !tid) return;
      det.dataset.truncated = "loading";
      try {
        const res = await api(`/api/messages/${encodeURIComponent(mid)}/tool/${encodeURIComponent(tid)}`);
        const pre = det.querySelector(".tool-result-pre");
        if (pre && res.tool?.result != null) {
          pre.textContent = res.tool.result;
          det.dataset.truncated = "0";
          const note = det.querySelector(".tool-body .muted.tiny");
          if (note) note.remove();
        }
      } catch {
        det.dataset.truncated = "1";
      }
    }, true);

    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "visible" && state.activeConvId) {
        refreshLiveContext(true);
        if (state.streaming) {
          syncPendingApprovals(state.activeConvId);
        } else {
          // Cross-device live turn sync: auto-attach if another device started a turn
          api(`/api/conversations/${state.activeConvId}/approvals`).then((d) => {
            if (d && d.running && !state.streaming) reconnectLiveTurn(state.activeConvId);
          }).catch(() => {});
        }
      }
    });

    $("btn-stop").addEventListener("click", async () => {
      if (state.activeConvId) {
        await api(`/api/conversations/${state.activeConvId}/cancel`, { method: "POST" }).catch(() => {});
        state.turnGen += 1;
        refreshLiveContext(true);
      }
      if (state.abortController) state.abortController.abort();
    });
    $("btn-toggle-live-thought")?.addEventListener("click", () => {
      const peek = $("stream-thought-peek");
      const btn = $("btn-toggle-live-thought");
      if (!peek || !btn) return;
      const opening = peek.classList.contains("hidden");
      peek.classList.toggle("hidden", !opening);
      btn.textContent = opening ? "Hide" : "Thoughts";
      if (opening) {
        if (peek.dataset.latest) peek.textContent = peek.dataset.latest;
        peek.scrollTop = peek.scrollHeight;
      }
    });
  }

  async function bootApp() {
    showApp();
    updateNotifyButton();
    $("user-label").textContent = state.user || "admin";

    // 0ms optimistic boot paint from local cache while network syncs in parallel
    restoreBootCache();

    // Fire config, conversations list, and last active conversation in ONE parallel burst!
    const lastCid = (() => { try { return localStorage.getItem("agy_last_cid") || ""; } catch { return ""; } })();
    const [cfgData, convsData, prefetchedConv] = await Promise.all([
      api("/api/config").catch(() => null),
      api("/api/conversations").catch(() => ({ conversations: [] })),
      lastCid ? api(`/api/conversations/${encodeURIComponent(lastCid)}?limit=25`).catch(() => null) : Promise.resolve(null),
      refreshSubagentsEnabled(),
    ]);

    if (cfgData?.workspaces?.length) state.workspaces = cfgData.workspaces;
    if (cfgData?.default_workspace) {
      state.defaultWorkspace = cfgData.default_workspace;
      state.filesPath = cfgData.default_workspace;
      $("active-workspace-pill").textContent = cfgData.default_workspace;
      $("files-path").textContent = cfgData.default_workspace;
      $("diff-path").textContent = cfgData.default_workspace;
    }
    if (cfgData?.presets) state.providerPresets = cfgData.presets;
    if (cfgData?.profiles) state.profiles = cfgData.profiles;
    if (cfgData?.connection) {
      state.connection = cfgData.connection;
      applyProviderChrome(cfgData.connection.type, cfgData.connection.label);
    }
    if (cfgData?.mcp_servers) state.mcpCatalog = cfgData.mcp_servers;
    if (cfgData?.personas) state.personas = cfgData.personas;
    if (cfgData?.templates) state.templates = cfgData.templates;
    if (cfgData?.idle_unload_minutes != null) $("idle-unload-select").value = String(cfgData.idle_unload_minutes);
    state.geminiConfigured = Boolean(cfgData?.gemini_configured);
    populateWorkspaces();
    populatePersonas();
    renderTemplates();
    renderMcpList();
    renderProfilesUi();

    state.conversations = convsData?.conversations || [];
    renderConversations();

    // Load active conversation immediately without waiting on slow LLM /api/status!
    if (prefetchedConv?.conversation && state.conversations.some((c) => c.id === prefetchedConv.conversation.id)) {
      await selectConversation(prefetchedConv.conversation.id, prefetchedConv);
    } else if (state.conversations.length > 0) {
      await selectConversation(state.conversations[0].id);
    }

    // First-run onboarding: open LLM Connection settings automatically on fresh installs
    if (cfgData?.needs_setup) {
      openSecurityModal("conn");
      showToast("Welcome! Configure your LLM endpoint to get started.", 5000);
    }

    // Check LLM status non-blocking in the background — but never WHILE a turn
    // is streaming: the poll can trigger a provider probe that competes with
    // the live token stream and slows generation.
    const myEpoch = _sessionEpoch;
    refreshStatus();
    if (_statusPollTimer) clearInterval(_statusPollTimer);
    _statusPollTimer = setInterval(() => {
      if (_sessionEpoch !== myEpoch) return;
      if (!state.streaming) refreshStatus();
    }, 25000);

    // Cross-device live turn sync (auto-attach if another device starts a turn)
    if (_syncPollTimer) clearInterval(_syncPollTimer);
    _syncPollTimer = setInterval(() => {
      if (_sessionEpoch !== myEpoch) return;
      if (document.visibilityState !== "visible" || state.streaming || !state.activeConvId) return;
      api(`/api/conversations/${state.activeConvId}/approvals`).then((d) => {
        if (_sessionEpoch === myEpoch && d && d.running && !state.streaming) reconnectLiveTurn(state.activeConvId);
      }).catch(() => {});
    }, 6000);
    window.addEventListener("beforeunload", teardownApp, { once: true });
  }

  async function init() {
    wireEvents();
    try {
      const me = await api("/api/auth/me");
      state.user = me.username;
      state.totpEnabled = Boolean(me.totp_enabled);
      state.geminiConfigured = Boolean(me.gemini_configured);
      await bootApp();
    } catch { showLogin(); }
  }

  init();
})();
