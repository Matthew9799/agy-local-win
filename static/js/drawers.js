/* Tools drawer tabs (PTY terminal, Docker, Ops, Automations, Files, Git Diff, Logs, Artifacts) & Command Palette */
(() => {
  "use strict";
  const Agy = window.Agy;
  const {
    state,
    $,
    api,
    iconSvg,
    escapeHtml,
    showToast,
    loadCssOnce,
    loadScriptOnce,
    renderMarkdown,
    enhanceRenderedMarkdown,
    getSelectedWorkspace,
    setSelectedWorkspace,
    loadConversations,
    selectConversation,
    createNewConversation,
    syncActiveConvSettings,
    downloadViaFetch,
    refreshStatus,
    setDrawerMaximized,
  } = Agy;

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

  function selectDrawerTab(name) {
    document.querySelectorAll(".tab-btn").forEach((b) => b.classList.toggle("active", b.dataset.tab === name));
    for (const tab of ["terminal", "docker", "ops", "automations", "files", "diff", "logs", "artifacts", "subagents"]) {
      $(`tab-${tab}`)?.classList.toggle("hidden", tab !== name);
    }
    if (name === "terminal") setTimeout(() => initPtyTerminal(false), 30);
    if (name === "docker") loadDockerContainers();
    if (name === "ops") loadOpsPanel();
    if (name === "automations") loadAutomationsHub();
    if (name === "files") loadFiles(state.filesPath);
    if (name === "diff") loadGitDiff();
    if (name === "logs") loadLogSources();
    if (name === "artifacts") loadArtifacts();
    if (name === "subagents") Agy.loadSubagentRuns?.();
  }

  async function loadAutomationsHub() {
    const sumEl = $("automations-summary");
    const bodyEl = $("automations-body");
    if (!bodyEl) return;
    bodyEl.innerHTML = '<div class="muted small">Loading automations…</div>';
    try {
      const data = await api("/api/automations");
      const s = data.summary || {};
      if (sumEl) {
        sumEl.innerHTML = `
          <span class="auto-stat-pill">${Number(s.total_schedules || 0)} automations</span>
          <span class="auto-stat-pill">${Number(s.enabled_schedules || 0)} enabled</span>
          <span class="auto-stat-pill">${Number(s.total_runs || 0)} runs</span>
          <span class="auto-stat-pill">${Number(s.running_runs || 0)} running</span>
        `;
      }
      const schedules = data.schedules || [];
      if (!schedules.length) {
        bodyEl.innerHTML = '<div class="muted small">No automations configured yet. Create a schedule in the Ops tab or schedule a workflow.</div>';
        return;
      }
      bodyEl.innerHTML = "";
      for (const sched of schedules) {
        const card = document.createElement("div");
        card.className = "auto-card";
        const runs = sched.runs || [];
        const runsHtml = runs.length
          ? runs.slice(0, 12).map((r) => {
              const when = r.started_at ? new Date(r.started_at * 1000).toLocaleString() : "";
              const dur = r.started_at && r.finished_at ? ` · ${Math.max(1, Math.round(r.finished_at - r.started_at))}s` : "";
              return `
                <div class="auto-run-row">
                  <div class="auto-run-meta">
                    <div><span class="badge">${escapeHtml(r.status || "done")}</span> <span class="muted tiny">${escapeHtml(when + dur)}</span></div>
                    ${r.summary ? `<div class="tiny muted truncate">${escapeHtml(r.summary)}</div>` : ""}
                  </div>
                  ${r.conversation_id ? `<button type="button" class="btn btn-ghost btn-xs auto-open-chat" data-cid="${escapeHtml(r.conversation_id)}">Open</button>` : ""}
                </div>
              `;
            }).join("")
          : '<div class="auto-run-row"><span class="muted tiny">No runs recorded yet.</span></div>';

        card.innerHTML = `
          <div class="auto-card-head">
            <div style="min-width:0;flex:1;">
              <div class="auto-card-title truncate">${escapeHtml(sched.name)}</div>
              <div class="tiny muted mono">${escapeHtml(sched.cron_expr)} · ${sched.enabled ? "Enabled" : "Paused"} · ${runs.length} run${runs.length === 1 ? "" : "s"}</div>
            </div>
            <button type="button" class="btn btn-primary btn-xs auto-run-now" data-sid="${escapeHtml(sched.id)}">Run</button>
          </div>
          <div class="auto-runs-list">${runsHtml}</div>
        `;
        card.querySelector(".auto-run-now")?.addEventListener("click", async () => {
          showToast(`Running automation: ${sched.name}`);
          try {
            await api(`/api/schedules/${encodeURIComponent(sched.id)}/run`, { method: "POST" });
            await loadAutomationsHub();
          } catch (e) { showToast(e.message); }
        });
        card.querySelectorAll(".auto-open-chat").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const cid = btn.dataset.cid;
            if (!cid) return;
            setDrawerMaximized(false);
            $("tools-drawer")?.classList.add("hidden");
            await loadConversations();
            await selectConversation(cid);
          });
        });
        bodyEl.appendChild(card);
      }
    } catch (e) {
      bodyEl.innerHTML = `<div class="muted small">Failed to load automations: ${escapeHtml(e.message)}</div>`;
    }
  }

  async function loadOpsPanel() {
    try {
      const [ops, schedData] = await Promise.all([api("/api/ops/summary"), api("/api/schedules")]);
      const diskHtml = (ops.disks || []).map((d) => `<div class="ops-metric"><div class="muted small">Disk ${escapeHtml(d.path)}</div><div class="val">${d.used_gb}/${d.total_gb} GB (${d.pct}%)</div></div>`).join("");
      $("ops-metrics").innerHTML = `
        <h4>Host Resources</h4>
        <div class="ops-grid">
          <div class="ops-metric"><div class="muted small">CPU Load (1/5/15m)</div><div class="val">${escapeHtml(ops.load.join(" / "))}</div></div>
          <div class="ops-metric"><div class="muted small">RAM Used</div><div class="val">${escapeHtml(`${ops.ram.used_gb} / ${ops.ram.total_gb}`)} GB</div></div>
          ${diskHtml}
        </div>
      `;

      const scBox = $("ops-scripts");
      scBox.innerHTML = "<h4>Homelab Agent Scripts</h4>";
      for (const s of ops.scripts || []) {
        const row = document.createElement("div");
        row.className = "ops-row";
        row.innerHTML = `<span>${escapeHtml(s.label)} <code class="small muted">${escapeHtml(s.script)}</code></span><div class="docker-btns"><button class="btn btn-primary btn-xs btn-run-sc">${iconSvg("play", "agy-ic-xs")}Run</button><button class="btn btn-ghost btn-xs btn-log-sc">Log</button></div>`;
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
              <div><strong>${escapeHtml(sc.name)}</strong> <code class="small muted">${escapeHtml(sc.cron_expr)}</code>${sc.steps_json && sc.steps_json !== "[]" ? ` <span class="badge badge-indigo" title="Launches a workflow on each firing">⧉ workflow</span>` : ""}</div>
              <div class="muted small truncate">Next: ${escapeHtml(nextStr)}${sc.last_status ? ` · Last: ${escapeHtml(sc.last_status)}` : ""}</div>
            </div>
            <div class="docker-btns">
              <button class="btn btn-ghost btn-xs sc-run" title="Run now">${iconSvg("play", "agy-ic-xs")}</button>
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
        row.innerHTML = `<span>${e.is_dir ? iconSvg("folder", "agy-ic-sm agy-ic-amber") : iconSvg("file-text", "agy-ic-sm agy-ic-muted")} ${escapeHtml(e.name)}</span><span class="muted small">${e.size != null ? `${e.size} B` : ""}</span>`;
        row.addEventListener("click", () => (e.is_dir ? loadFiles(e.path) : openFilePreview(e.path)));
        list.appendChild(row);
      }
    } catch (e) { showToast(e.message); }
  }

  function isPreviewPartialChunk() {
    return Boolean(
      state.previewChunk &&
      (state.previewChunk.hasMore || Number(state.previewChunk.offsetLine || 1) > 1)
    );
  }

  function setFileEditMode(editing) {
    if (editing && isPreviewPartialChunk()) {
      showToast("Load the full file before editing to avoid truncating lines", 4000);
      return;
    }
    $("preview-content")?.classList.toggle("hidden", editing);
    $("preview-editor")?.classList.toggle("hidden", !editing);
    $("btn-preview-edit")?.classList.toggle("hidden", editing || state.previewBinary || isPreviewPartialChunk());
    $("btn-preview-save")?.classList.toggle("hidden", !editing);
    $("btn-preview-cancel")?.classList.toggle("hidden", !editing);
    if (editing && $("preview-editor")) {
      $("preview-editor").value = state.previewText;
      $("preview-editor").focus();
    }
  }

  async function saveEditedFile() {
    if (!state.previewPath) return;
    if (isPreviewPartialChunk()) {
      showToast("Refusing to save partial chunk — load the full file first", 4500);
      return;
    }
    const content = $("preview-editor").value;
    try {
      await api("/api/files/write", { method: "PUT", body: JSON.stringify({ path: state.previewPath, content }) });
      state.previewText = content;
      $("preview-content").textContent = content;
      setFileEditMode(false);
      showToast(`Saved ${state.previewPath}`);
    } catch (e) { showToast(`Save failed: ${e.message}`, 4500); }
  }

  async function openFilePreview(path, offsetLine = 1, append = false) {
    try {
      const limit = 400;
      const data = await api(`/api/files/read?path=${encodeURIComponent(path)}&offset_line=${offsetLine}&limit_lines=${limit}`);
      state.previewPath = data.path;
      state.previewBinary = Boolean(data.binary);
      if (append && !data.binary) {
        state.previewText = (state.previewText || "") + (data.content || "");
      } else {
        state.previewText = data.binary ? "" : (data.content || "");
      }
      state.previewChunk = data.binary
        ? null
        : {
            path: data.path,
            offsetLine: append && state.previewChunk ? state.previewChunk.offsetLine : (data.offset_line || 1),
            endLine: data.end_line || 0,
            totalLines: data.total_lines || 0,
            size: data.size || 0,
            hasMore: Boolean(data.has_more),
          };
      const sizeKb = data.size ? (data.size >= 1048576 ? `${(data.size / 1048576).toFixed(1)} MB` : `${Math.ceil(data.size / 1024)} KB`) : "";
      $("preview-name").textContent = data.path + (sizeKb ? ` (${sizeKb})` : "");
      $("preview-content").textContent = data.binary ? "[Binary file — preview unavailable]" : state.previewText;
      const chunkBar = $("file-chunk-bar");
      const chunkInfo = $("file-chunk-info");
      const loadMoreBtn = $("btn-file-load-more");
      if (chunkBar && state.previewChunk && (state.previewChunk.hasMore || state.previewChunk.totalLines > limit)) {
        chunkBar.classList.remove("hidden");
        if (chunkInfo) {
          chunkInfo.textContent = `Lines ${state.previewChunk.offsetLine}–${state.previewChunk.endLine} of ${state.previewChunk.totalLines}`;
        }
        if (loadMoreBtn) loadMoreBtn.classList.toggle("hidden", !state.previewChunk.hasMore);
      } else if (chunkBar) {
        chunkBar.classList.add("hidden");
      }
      setFileEditMode(false);
      $("file-preview").classList.remove("hidden");
    } catch (e) { showToast(e.message); }
  }

  async function loadGitDiff() {
    const ws = getSelectedWorkspace();
    const diffPath = $("diff-path");
    if (diffPath) diffPath.textContent = ws;
    const view = $("diff-view");
    if (!view) return;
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
    if (!sel || sel.options.length > 0) return;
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
    const btn = $("btn-log-toggle");
    if (btn) btn.textContent = "Stream";
  }

  async function toggleLogStream() {
    if (state.logAbort) { stopLogStream(); return; }
    const sel = $("log-source-select");
    const out = $("log-output");
    if (!sel || !out) return;
    const src = sel.value;
    if (!src) return;
    out.textContent = "";
    const ac = new AbortController();
    state.logAbort = ac;
    const toggleBtn = $("btn-log-toggle");
    if (toggleBtn) toggleBtn.textContent = "Stop";
    try {
      const res = await fetch(`/api/logs/stream?source=${encodeURIComponent(src)}&tail=120`, { credentials: "same-origin", signal: ac.signal });
      if (res.status === 401) { Agy.showLogin?.(); return; }
      if (!res.ok || !res.body) throw new Error(`HTTP ${res.status}`);
      const lines = [];
      await Agy.readSseFrames(res, (_evName, dataStr) => {
        try {
          lines.push(JSON.parse(dataStr).line ?? "");
          if (lines.length > 500) lines.shift();
          out.textContent = lines.join("\n");
          out.scrollTop = out.scrollHeight;
        } catch {}
      });
    } catch (e) { if (e.name !== "AbortError") out.textContent += `\n[Stream error: ${e.message}]`; }
    finally { if (state.logAbort === ac) stopLogStream(); }
  }

  async function loadArtifacts() {
    const url = state.activeConvId ? `/api/artifacts?conversation_id=${encodeURIComponent(state.activeConvId)}` : "/api/artifacts";
    const data = await api(url);
    state.artifacts = data.artifacts || [];
    const list = $("artifacts-list");
    if (!list) return;
    list.innerHTML = "";
    if (!state.artifacts.length) {
      list.innerHTML = '<div class="muted small">No artifacts saved yet. Click "Save Artifact" on any assistant reply.</div>';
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

  function buildPaletteItems() {
    const items = [
      { label: "New conversation", cat: "Action", run: () => createNewConversation() },
      { label: "Wake Strata desktop (WoL)", cat: "Strata", run: async () => { try { await api("/api/strata/wake", { method: "POST" }); showToast("Wake-on-LAN sent"); } catch (e) { showToast(e.message); } } },
      { label: "Load Strata model", cat: "Strata", run: async () => { showToast("Loading Strata…"); try { await api("/api/strata/load", { method: "POST" }); await refreshStatus(); showToast("Strata loaded"); } catch (e) { showToast(e.message, 4500); } } },
      { label: "Unload Strata model", cat: "Strata", run: async () => { try { await api("/api/strata/unload", { method: "POST" }); await refreshStatus(); showToast("Strata unloaded"); } catch (e) { showToast(e.message); } } },
      { label: "Open PTY Terminal", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("terminal"); } },
      { label: "Open Docker Containers", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("docker"); } },
      { label: "Open Homelab Ops, Fail2Ban & Schedules", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("ops"); } },
      { label: "Download Full Backup (.zip)", cat: "Settings", run: () => { downloadViaFetch("/api/backup/export", "agy-backup.zip"); } },
      { label: "Open Files Browser", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("files"); } },
      { label: "Open Git Diff", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("diff"); } },
      { label: "Open Live Logs", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("logs"); } },
      { label: "Open Artifacts", cat: "Tools", run: () => { $("tools-drawer").classList.remove("hidden"); selectDrawerTab("artifacts"); } },
      {
        label: "Open Agent Inspector",
        cat: "Subagents",
        run: () => {
          $("tools-drawer").classList.remove("hidden");
          selectDrawerTab("subagents");
          const runs = Agy.getOrchRunsCache?.() || [];
          if (runs.length) Agy.inspectSubagentRun?.(runs[0].id);
        },
      },
      { label: "Open Settings, Security & Cloud", cat: "Settings", run: () => Agy.openSecurityModal?.() },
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

  Object.assign(Agy, {
    initPtyTerminal,
    fitPty,
    selectDrawerTab,
    loadAutomationsHub,
    loadOpsPanel,
    loadDockerContainers,
    loadFiles,
    setFileEditMode,
    saveEditedFile,
    openFilePreview,
    loadGitDiff,
    loadLogSources,
    stopLogStream,
    toggleLogStream,
    loadArtifacts,
    buildPaletteItems,
    renderPalette,
    openPalette,
    closePalette,
  });
})();
