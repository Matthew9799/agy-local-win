/* Antigravity Local Web UI — Core state, icons, transport & shared formatting helpers */
(() => {
  "use strict";
  const Agy = (window.Agy = window.Agy || {});

  const ICONS = {
    bolt: '<polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2"/>',
    bell: '<path d="M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9"/><path d="M10.3 21a1.94 1.94 0 0 0 3.4 0"/>',
    "bell-off": '<path d="M8.7 3A6 6 0 0 1 18 8a21.3 21.3 0 0 0 .6 5"/><path d="M17 17H3s3-2 3-9a4.67 4.67 0 0 1 .3-1.7"/><path d="M10.3 21a1.94 1.94 0 0 0 3.4 0"/><line x1="2" y1="2" x2="22" y2="22"/>',
    lock: '<rect x="3" y="11" width="18" height="11" rx="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/>',
    search: '<circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/>',
    pin: '<path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/>',
    pencil: '<path d="M17 3a2.85 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/>',
    folder: '<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/>',
    paperclip: '<path d="m21.44 11.05-9.19 9.19a6 6 0 0 1-8.49-8.49l8.57-8.57A4 4 0 1 1 18 8.84l-8.59 8.57a2 2 0 0 1-2.83-2.83l8.49-8.48"/>',
    "file-text": '<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/>',
    "file-diff": '<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M9 13h6"/><path d="M12 10v6"/><path d="M9 19h6"/>',
    "file-edit": '<path d="M12 22h6a2 2 0 0 0 2-2V7l-5-5H6a2 2 0 0 0-2 2v10"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M10.4 12.6a2 2 0 1 1 3 3L8 21l-4 1 1-4Z"/>',
    "file-code": '<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="m10 13-2 2 2 2"/><path d="m14 17 2-2-2-2"/>',
    terminal: '<polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/>',
    globe: '<circle cx="12" cy="12" r="10"/><path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20"/><path d="M2 12h20"/>',
    palette: '<circle cx="13.5" cy="6.5" r=".5" fill="currentColor"/><circle cx="17.5" cy="10.5" r=".5" fill="currentColor"/><circle cx="8.5" cy="7.5" r=".5" fill="currentColor"/><circle cx="6.5" cy="12.5" r=".5" fill="currentColor"/><path d="M12 2C6.5 2 2 6.5 2 12s4.5 10 10 10c.926 0 1.648-.746 1.648-1.688 0-.437-.18-.835-.437-1.125-.29-.289-.438-.652-.438-1.125a1.64 1.64 0 0 1 1.668-1.668h1.996c3.051 0 5.555-2.503 5.555-5.554C21.965 6.012 17.461 2 12 2z"/>',
    braces: '<path d="M8 3H7a2 2 0 0 0-2 2v5a2 2 0 0 1-2 2 2 2 0 0 1 2 2v5c0 1.1.9 2 2 2h1"/><path d="M16 21h1a2 2 0 0 0 2-2v-5c0-1.1.9-2 2-2a2 2 0 0 1-2-2V5a2 2 0 0 0-2-2h-1"/>',
    star: '<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>',
    play: '<polygon points="6 3 20 12 6 21 6 3"/>',
    alert: '<path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3Z"/><path d="M12 9v4"/><path d="M12 17h.01"/>',
    clock: '<circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/>',
    "check-circle": '<path d="M22 11.08V12a10 10 0 1 1-5.93-9.14"/><path d="m9 11 3 3L22 4"/>',
    "x-circle": '<circle cx="12" cy="12" r="10"/><path d="m15 9-6 6"/><path d="m9 9 6 6"/>',
    slash: '<circle cx="12" cy="12" r="10"/><path d="m4.9 4.9 14.2 14.2"/>',
    undo: '<path d="M3 7v6h6"/><path d="M21 17a9 9 0 0 0-9-9 9 9 0 0 0-6 2.3L3 13"/>',
    message: '<path d="M7.9 20A9 9 0 1 0 4 16.1L2 22Z"/>',
    trash: '<path d="M3 6h18"/><path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6"/><path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2"/>',
    "git-branch": '<line x1="6" y1="3" x2="6" y2="15"/><circle cx="18" cy="6" r="3"/><circle cx="6" cy="18" r="3"/><path d="M18 9a9 9 0 0 1-9 9"/>',
    database: '<ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M3 5v14a9 3 0 0 0 18 0V5"/><path d="M3 12a9 3 0 0 0 18 0"/>',
    package: '<path d="M16.5 9.4 7.55 4.24"/><path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z"/><polyline points="3.29 7 12 12 20.71 7"/><line x1="12" y1="22" x2="12" y2="12"/>',
    cpu: '<rect x="4" y="4" width="16" height="16" rx="2"/><rect x="9" y="9" width="6" height="6"/><path d="M15 2v2M9 2v2M15 20v2M9 20v2M2 9h2M2 15h2M20 9h2M20 15h2"/>',
    "list-checks": '<path d="m3 7 2 2 4-4"/><path d="m3 17 2 2 4-4"/><path d="M13 6h8"/><path d="M13 12h8"/><path d="M13 18h8"/>',
    activity: '<path d="M22 12h-4l-3 9L9 3l-3 9H2"/>',
    "help-circle": '<circle cx="12" cy="12" r="10"/><path d="M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3"/><line x1="12" y1="17" x2="12.01" y2="17"/>',
    check: '<polyline points="20 6 9 17 4 12"/>',
    download: '<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/>',
    eye: '<path d="M2 12s3-7 10-7 10 7 10 7-3 7-10 7-10-7-10-7Z"/><circle cx="12" cy="12" r="3"/>',
  };

  function iconSvg(name, cls = "") {
    const body = ICONS[name] || ICONS["file-text"];
    return `<svg class="agy-ic agy-ic-${name}${cls ? " " + cls : ""}" viewBox="0 0 24 24" aria-hidden="true">${body}</svg>`;
  }

  const state = {
    user: null,
    totpEnabled: false,
    geminiConfigured: false,
    pushSubscribed: false,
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
    contextConversations: [],
    drawerMaximized: false,
    previewChunk: null,
    reasoningLevel: "medium",
    reasoningLevels: [],
    defaultReasoningLevel: "",
    liveModelName: "",
    availableModels: [],
    compactionThreshold: 96000,
    queue: [],
    turnGen: 0,
    streaming: false,
    // v2.7.0: true while a blocking golden-prefill bake/restore runs — the
    // composer Send button stays disabled so the first message never races a
    // cold KV slot (see streaming.js runGoldenPrefillEnsure).
    goldenPrefillBusy: false,
    // v2.7.0: latest /api/llama-slots/status fragment (null until first fetch).
    llamaSlots: null,
    // v2.7.3: true when the managed engine is loaded/healthy — gates the
    // boot-time golden-prefill pre-flight so it doesn't fire while the engine
    // is still lazy-loading (which would show a premature banner).
    engineHealthy: false,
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
    // v5.3.1 duplicate-notification fix: when a Web Push subscription is
    // registered, the server already delivered a push for this exact turn.
    if (state.pushSubscribed) return;
    if (document.hidden && "Notification" in window && Notification.permission === "granted") {
      new Notification("Antigravity Local", {
        body: (preview || "Turn completed").slice(0, 140),
        icon: "/static/icon-192.svg",
        tag: `turn-${state.activeConvId || "local"}`,
      });
    }
  }

  function isSafeAssetUrl(raw) {
    const u = String(raw || "").trim();
    if (!u) return false;
    if (u.startsWith("/") && !u.startsWith("//")) return true;
    try {
      const parsed = new URL(u, window.location?.origin || "http://localhost");
      return (
        (parsed.protocol === "http:" || parsed.protocol === "https:") &&
        parsed.origin === (window.location?.origin || parsed.origin)
      );
    } catch {
      return false;
    }
  }

  async function readSseFrames(res, onFrame, opts = {}) {
    if (!res) return;
    if (res.status === 401) {
      Agy.showLogin?.();
      return;
    }
    if (!res.ok || !res.body) throw new Error(`HTTP ${res.status}`);
    const reader = res.body.getReader();
    opts.onReader?.(reader);
    const decoder = new TextDecoder();
    let buf = "";
    const dispatchFrame = async (rawFrame) => {
      let evName = "message";
      const dataLines = [];
      for (const rawLine of rawFrame.split("\n")) {
        const line = rawLine.replace(/\r$/, "");
        if (!line || line.startsWith(":")) continue;
        if (line.startsWith("event:")) evName = line.slice(6).trim() || "message";
        else if (line.startsWith("data:")) {
          let val = line.slice(5);
          if (val.startsWith(" ")) val = val.slice(1);
          dataLines.push(val);
        }
      }
      if (!dataLines.length) return;
      return onFrame(evName, dataLines.join("\n"));
    };
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      opts.onBytes?.();
      buf += decoder.decode(value, { stream: true });
      buf = buf.replace(/\r\n/g, "\n");
      const parts = buf.split("\n\n");
      buf = parts.pop() || "";
      for (const frame of parts) {
        if (frame.trim()) {
          const keepGoing = await dispatchFrame(frame);
          if (keepGoing === false) return;
        }
      }
    }
    buf += decoder.decode();
    buf = buf.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
    if (buf.trim()) {
      for (const frame of buf.split("\n\n")) {
        if (frame.trim()) {
          const keepGoing = await dispatchFrame(frame);
          if (keepGoing === false) return;
        }
      }
    }
  }

  function purgeSensitiveClientState() {
    try {
      localStorage.removeItem("agy_boot_cache");
      localStorage.removeItem("agy_boot_cache_v1");
      localStorage.removeItem("agy_last_cid");
      const keys = [];
      if (typeof localStorage.key === "function") {
        for (let i = 0; i < (localStorage.length || 0); i += 1) {
          const k = localStorage.key(i);
          if (k) keys.push(k);
        }
      }
      for (const k of keys) {
        if (k.startsWith("agy_draft_") || k.startsWith("agy_fc_")) {
          localStorage.removeItem(k);
        }
      }
    } catch {}
    try { sessionStorage.removeItem("agy_tab_cid"); } catch {}

    state.user = null;
    state.totpEnabled = false;
    state.geminiConfigured = false;
    state.conversations = [];
    state.activeConvId = null;
    state.messages = [];
    state.queue = [];
    state.artifacts = [];
    state.attachments = [];
    state.contextConversations = [];
    state.profiles = [];
    state.mcpCatalog = [];
    state.availableModels = [];
    state.liveModelName = "";
    state.connection = null;
    state.previewText = "";
    state.previewPath = "";
    state.previewChunk = null;
    state.activeArtifact = null;

    if ($("conv-list")) $("conv-list").innerHTML = "";
    const msgBox = $("messages");
    if (msgBox) msgBox.querySelectorAll(".msg-row, .load-earlier-btn").forEach((n) => n.remove());
    $("empty-state")?.classList.remove("hidden");
    if ($("attach-chips")) $("attach-chips").innerHTML = "";
    if ($("artifacts-list")) $("artifacts-list").innerHTML = "";
    const dock = $("approval-dock");
    if (dock) { dock.innerHTML = ""; dock.classList.add("hidden"); }
    const qb = $("queue-banner");
    if (qb) qb.classList.add("hidden");
    const ob = $("orch-board");
    if (ob) ob.classList.add("hidden");
    const wf = $("btn-workflows");
    if (wf) wf.classList.add("hidden");
    if ($("prompt-input")) $("prompt-input").value = "";
  }

  async function api(path, opts = {}) {
    const isForm = opts.body instanceof FormData;
    const headers = isForm ? { ...(opts.headers || {}) } : { "Content-Type": "application/json", ...(opts.headers || {}) };
    const res = await fetch(path, { credentials: "same-origin", ...opts, headers });
    if (res.status === 401 && !path.startsWith("/api/auth/")) {
      Agy.showLogin();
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

  function formatUsage(u) {
    if (!u || (!u.prompt_tokens && !u.completion_tokens)) return "";
    const parts = [];
    if (u.prompt_tokens != null) parts.push(`${u.prompt_tokens.toLocaleString()} in`);
    if (u.completion_tokens != null) parts.push(`${u.completion_tokens.toLocaleString()} out`);
    if (u.cache_n && u.prompt_tokens) parts.push(`${Math.round((u.cache_n / u.prompt_tokens) * 100)}% cache`);
    if (u.predicted_per_second) parts.push(`${Number(u.predicted_per_second).toFixed(1)} tok/s`);
    return parts.join(" · ");
  }

  function formatCompactAge(ts) {
    if (!ts) return "";
    const diffSec = Math.max(0, Math.floor(Date.now() / 1000 - Number(ts)));
    if (diffSec < 60) return "now";
    if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m`;
    if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}h`;
    return `${Math.floor(diffSec / 86400)}d`;
  }

  function formatCompactToks(n) {
    const num = Number(n || 0);
    if (!num) return "";
    return num >= 1000 ? `${(num / 1000).toFixed(1)}k tok` : `${num} tok`;
  }

  function formatElapsed(createdAt, finishedAt) {
    if (!createdAt) return "";
    const end = finishedAt || (Date.now() / 1000);
    const secs = Math.max(0, Math.round(end - createdAt));
    if (secs < 60) return `${secs}s`;
    const m = Math.floor(secs / 60);
    const s = secs % 60;
    return `${m}m ${String(s).padStart(2, "0")}s`;
  }

  function shortBaseName(p) {
    return String(p || "").replace(/\/+$/, "").split("/").pop() || "";
  }

  Object.assign(Agy, {
    ICONS,
    iconSvg,
    state,
    SLASH_COMMANDS,
    $,
    showToast,
    playChime,
    notifyTurnDone,
    api,
    isSafeAssetUrl,
    readSseFrames,
    purgeSensitiveClientState,
    escapeHtml,
    loadScriptOnce,
    loadCssOnce,
    scheduleIdle,
    formatUsage,
    formatCompactAge,
    formatCompactToks,
    formatElapsed,
    shortBaseName,
  });
})();
