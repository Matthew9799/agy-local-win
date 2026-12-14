/* Subagent orchestration, live inspector drawer & batch spawner */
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
    formatElapsed,
    formatCompactToks,
    renderMarkdown,
    stripMarkdownPreview,
    roleClass,
    selectDrawerTab,
  } = Agy;

  let _orchPollTimer = null;
  let _orchTickTimer = null;
  let _orchRunsCache = [];
  let _orchMaxParallel = 2;
  let _orchActiveCount = 0;
  let _inspectedRunId = null;
  let _inspectedRun = null;
  let _inspAbort = null;
  let _orchCollapsed = (() => { try { return localStorage.getItem("agy_orch_collapsed") === "1"; } catch { return false; } })();

  const ORCH_STATUS_ICON = {
    queued: iconSvg("clock", "agy-ic-sm agy-ic-muted"),
    running: iconSvg("clock", "agy-ic-sm agy-ic-amber"),
    done: iconSvg("check-circle", "agy-ic-sm agy-ic-green"),
    error: iconSvg("x-circle", "agy-ic-sm agy-ic-red"),
    cancelled: iconSvg("slash", "agy-ic-sm agy-ic-muted"),
    superseded: iconSvg("undo", "agy-ic-sm agy-ic-muted"),
  };

  function isRunActive(r) {
    return r && (r.status === "running" || r.status === "queued");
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
        const metaParts = [ts];
        const elap = formatElapsed(r.created_at, r.finished_at);
        if (elap) metaParts.push(elap);
        if (r.tokens) metaParts.push(formatCompactToks(r.tokens));
        const cancelBtn = (st === "running" || st === "queued")
          ? `<button class="btn btn-ghost btn-xs" data-subagent-cancel="${escapeHtml(r.id)}">Stop</button>` : "";
        const retryBtn = (st === "error" || st === "cancelled")
          ? `<button class="btn btn-ghost btn-xs" data-subagent-retry="${escapeHtml(r.id)}">Retry</button>` : "";
        const inspBtn = `<button class="btn btn-ghost btn-xs" data-subagent-inspect="${escapeHtml(r.id)}">Inspect</button>`;
        return `<div class="session-row">
          <div style="min-width:0; flex:1;">
            <div style="display:flex; align-items:center; gap:7px;">
              <span class="agent-state-dot ${escapeHtml(st)}">${st === "done" ? "✓" : st === "error" ? "!" : ""}</span>
              ${roleTag}
              <strong class="truncate">${escapeHtml(r.title || "Subagent")}</strong>
            </div>
            <div class="muted tiny" style="margin-top:3px;">${escapeHtml(preview)} · ${escapeHtml(metaParts.join(" · "))}</div>
          </div>
          <div class="inline-row" style="gap:6px;">
            <span class="agent-status-pill ${escapeHtml(st)}">${escapeHtml(st)}</span>${inspBtn}${retryBtn}${cancelBtn}
          </div>
        </div>`;
      }).join("");
      listEl.querySelectorAll("[data-subagent-cancel]").forEach((b) => b.addEventListener("click", async () => {
        try { await api(`/api/subagents/${b.dataset.subagentCancel}/cancel`, { method: "POST" }); showToast("Subagent stopped"); await loadSubagentRuns(); }
        catch (e) { showToast(`Cancel failed: ${e.message}`); }
      }));
      listEl.querySelectorAll("[data-subagent-retry]").forEach((b) => b.addEventListener("click", async () => {
        try {
          const res = await api(`/api/subagents/${b.dataset.subagentRetry}/retry`, { method: "POST" });
          showToast("Retrying subagent…");
          await loadSubagentRuns();
          if (res?.run?.id) {
            $("security-modal")?.classList.add("hidden");
            inspectSubagentRun(res.run.id);
          }
        } catch (e) { showToast(`Retry failed: ${e.message}`); }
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
      state.subagentsEnabled = Boolean((res.enabled || res.native_enabled) && res.max_parallel > 0);
      updateSubagentBadge();
      if (state.subagentsEnabled) refreshOrchBoard();
      setTimeout(() => { statusEl.textContent = ""; }, 2500);
    } catch (e) {
      statusEl.textContent = `Save failed: ${e.message}`;
    } finally {
      btn.disabled = false;
    }
  }

  function orchVisibleRuns(runs) {
    const active = runs.filter((r) => isRunActive(r));
    const settled = runs.filter((r) => !isRunActive(r)).slice(0, 10);
    const seen = new Set();
    const out = [];
    for (const r of [...active, ...settled]) { if (!seen.has(r.id)) { seen.add(r.id); out.push(r); } }
    return out.slice(0, 24);
  }

  function renderInspectorRunsBar() {
    const bar = $("sub-insp-runs-bar");
    if (!bar) return;
    const runs = orchVisibleRuns(_orchRunsCache);
    if (!runs.length) {
      bar.classList.add("hidden");
      bar.innerHTML = "";
      return;
    }
    bar.classList.remove("hidden");
    bar.innerHTML = runs.map((r) => {
      const st = r.status || "done";
      const activeCls = r.id === _inspectedRunId ? " active" : "";
      const dotTxt = st === "done" ? "✓" : st === "error" ? "!" : "";
      const label = r.title || r.role || "Subagent";
      return `<button type="button" class="sub-insp-run-tab${activeCls}" data-insp-switch="${escapeHtml(r.id)}" title="${escapeHtml(label)} (${escapeHtml(st)})">
        <span class="agent-state-dot ${escapeHtml(st)}">${dotTxt}</span>
        <span class="truncate">${escapeHtml(label)}</span>
      </button>`;
    }).join("");
    bar.querySelectorAll("[data-insp-switch]").forEach((btn) => {
      btn.addEventListener("click", () => inspectSubagentRun(btn.dataset.inspSwitch));
    });
  }

  function upsertOrchRun(run) {
    if (!run) return;
    const idx = _orchRunsCache.findIndex((x) => x.id === run.id);
    if (idx >= 0) _orchRunsCache[idx] = run;
    else _orchRunsCache.unshift(run);
    renderOrchBoard();
    renderInspectorRunsBar();
    const anyActive = _orchRunsCache.some((r) => isRunActive(r));
    if (anyActive) { startOrchPoll(); startOrchTick(); } else { stopOrchPoll(); stopOrchTick(); }
    if (_inspectedRunId && _inspectedRunId === run.id) {
      _inspectedRun = run;
      updateInspectorHeader(run);
    }
  }

  async function refreshOrchBoard() {
    const cid = state.activeConvId;
    if (!cid) { _orchRunsCache = []; renderOrchBoard(); renderInspectorRunsBar(); stopOrchPoll(); stopOrchTick(); return; }
    try {
      const { runs } = await api(`/api/subagents?parent=${encodeURIComponent(cid)}`);
      if (state.activeConvId !== cid) return;
      _orchRunsCache = runs || [];
      renderOrchBoard();
      renderInspectorRunsBar();
      const anyRunning = _orchRunsCache.some((r) => isRunActive(r));
      if (anyRunning) { startOrchPoll(); startOrchTick(); } else { stopOrchPoll(); stopOrchTick(); }
      if (_inspectedRunId) {
        const cur = _orchRunsCache.find((r) => r.id === _inspectedRunId);
        if (cur) {
          _inspectedRun = cur;
          updateInspectorHeader(cur);
        }
      }
    } catch {}
  }

  function renderOrchBoard() {
    const chip = $("btn-live-agents");
    const lbl = $("live-agents-label");
    if (!chip || !lbl) return;
    const running = _orchRunsCache.filter((r) => isRunActive(r)).length;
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
    $("btn-sub-insp-cancel")?.classList.toggle("hidden", !(st === "running" || st === "queued"));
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
    renderInspectorRunsBar();
    const bodyEl = $("sub-insp-body");
    if (bodyEl) bodyEl.innerHTML = `<p class="muted small">Loading subagent…</p>`;
    try {
      const data = await api(`/api/subagents/${encodeURIComponent(rid)}`);
      if (_inspectedRunId !== rid) return;
      const run = data.run;
      _inspectedRun = run;
      updateInspectorHeader(run);
      renderInspectorRunsBar();
      renderInspectorThread(data.messages || []);
      if (focusSteer && run.status === "running") $("sub-insp-steer-input")?.focus();
      if ((run.status === "running" || run.status === "queued") && run.child_conversation_id) {
        await attachSubagentInspectorStream(run);
      } else {
        const content = run.result || run.error || run.prompt || "(no output yet)";
        if (bodyEl) {
          bodyEl.innerHTML = renderMarkdown(content, false);
          Agy.enhanceRenderedMarkdown?.(bodyEl);
        }
      }
    } catch (e) {
      if (_inspectedRunId === rid && bodyEl) bodyEl.innerHTML = `<p class="muted small">Failed to inspect: ${escapeHtml(e.message)}</p>`;
    }
  }

  async function attachSubagentInspectorStream(run) {
    const bodyEl = $("sub-insp-body");
    if (!bodyEl || !run.child_conversation_id) return;
    const ac = new AbortController();
    _inspAbort = ac;
    let accText = "";
    let accThought = "";
    const accTools = [];
    let renderTimer = null;
    const renderLive = () => {
      renderTimer = null;
      if (_inspAbort !== ac || _inspectedRunId !== run.id) return;
      const toolHtml = accTools.length
        ? `<div class="muted tiny" style="margin-bottom:8px;">Tools: ${accTools.map((t) => `<code>${escapeHtml(t.name)}${t.status === "done" ? " ✓" : t.status === "error" ? " !" : "…"}</code>`).join(" · ")}</div>`
        : "";
      const thoughtHtml = (!accText && accThought)
        ? `<div class="sub-insp-thought-box">${escapeHtml(accThought.slice(-420))}</div>`
        : "";
      bodyEl.innerHTML = accText
        ? (toolHtml + renderMarkdown(accText, true))
        : (toolHtml + thoughtHtml + `<div class="sub-insp-waiting"><span class="agent-state-dot running"></span><span>${escapeHtml(run.stage || "Subagent is analyzing and executing tools…")}</span></div>`);
      bodyEl.scrollTop = bodyEl.scrollHeight;
    };
    const scheduleLiveRender = () => {
      if (renderTimer) return;
      renderTimer = setTimeout(renderLive, 60);
    };
    renderLive();
    try {
      const res = await fetch(`/api/conversations/${encodeURIComponent(run.child_conversation_id)}/stream`, { credentials: "same-origin", signal: ac.signal });
      if (res.status === 401) { Agy.showLogin?.(); return; }
      if (!res.ok || !res.body) return;
      await Agy.readSseFrames(res, async (ev, ds) => {
        let p; try { p = JSON.parse(ds); } catch { return; }
        if (ev === "text" && p.delta) { accText += p.delta; scheduleLiveRender(); }
        else if (ev === "thought" && p.delta) { accThought += p.delta; scheduleLiveRender(); }
        else if (ev === "tool_call" && p.name) {
          accTools.push({ id: p.id || "", name: p.name, status: "running" });
          scheduleLiveRender();
        } else if (ev === "tool_result" && p.name) {
          const match = accTools.find((x) => (p.id && x.id === p.id) || (x.name === p.name && x.status === "running"));
          if (match) match.status = p.status || (p.error ? "error" : "done");
          scheduleLiveRender();
        } else if (ev === "done" || ev === "error" || ev === "cancelled") {
          if (renderTimer) { clearTimeout(renderTimer); renderTimer = null; }
          refreshOrchBoard();
          if (_inspectedRunId === run.id) {
            try {
              const latest = await api(`/api/subagents/${encodeURIComponent(run.id)}`);
              if (latest?.run && _inspectedRunId === run.id) {
                _inspectedRun = latest.run;
                updateInspectorHeader(latest.run);
                renderInspectorThread(latest.messages || []);
                const finalContent = latest.run.result || latest.run.error || accText || "(no output)";
                bodyEl.innerHTML = renderMarkdown(finalContent, false);
                Agy.enhanceRenderedMarkdown?.(bodyEl);
              }
            } catch {}
          }
          return false;
        }
      });
    } catch (e) {
      if (e.name !== "AbortError") { /* ignore transient disconnect */ }
    } finally {
      if (renderTimer) { clearTimeout(renderTimer); renderTimer = null; }
      if (_inspAbort === ac) _inspAbort = null;
    }
  }

  async function openOrchSteer(rid) {
    await inspectSubagentRun(rid, true);
  }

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
    const rowsBox = $("orch-batch-rows");
    if (!rowsBox) return;
    rowsBox.appendChild(row);
    row.querySelector(".orch-row-prompt").focus();
  }

  function openOrchBatchPop() {
    if (!state.activeConvId) { showToast("Open a conversation first"); return; }
    const pop = $("orch-batch-pop");
    const rowsBox = $("orch-batch-rows");
    if (!pop || !rowsBox) return;
    if (!pop.classList.contains("hidden")) { pop.classList.add("hidden"); return; }
    rowsBox.innerHTML = "";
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
      $("orch-batch-pop")?.classList.add("hidden");
      showToast(`Batch launched: ${res.runs.length} workers`);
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
      state.subagentsEnabled = Boolean((s.enabled || s.native_enabled) && (s.max_parallel ?? 2) > 0);
      _orchMaxParallel = Number(s.max_parallel ?? 2);
      _orchActiveCount = Number(s.active ?? 0);
      updateSubagentBadge();
      if (state.subagentsEnabled) refreshOrchBoard();
    } catch { state.subagentsEnabled = false; }
  }

  Object.assign(Agy, {
    ORCH_STATUS_ICON,
    loadSubagentSettings,
    loadSubagentRuns,
    saveSubagentSettings,
    orchVisibleRuns,
    upsertOrchRun,
    refreshOrchBoard,
    renderOrchBoard,
    startOrchPoll,
    stopOrchPoll,
    startOrchTick,
    stopOrchTick,
    stopSubagentInspectorStream,
    updateInspectorHeader,
    renderInspectorThread,
    inspectSubagentRun,
    attachSubagentInspectorStream,
    openOrchSteer,
    orchBatchRow,
    openOrchBatchPop,
    launchOrchBatch,
    openSubagentSpawnModal,
    launchSubagentFromChat,
    updateSubagentBadge,
    refreshSubagentsEnabled,
    getOrchRunsCache: () => _orchRunsCache,
    getInspectedRunId: () => _inspectedRunId,
    getInspectedRun: () => _inspectedRun,
    renderInspectorRunsBar,
    isOrchCollapsed: () => _orchCollapsed,
    setOrchCollapsed: (v) => {
      _orchCollapsed = Boolean(v);
      try { localStorage.setItem("agy_orch_collapsed", _orchCollapsed ? "1" : "0"); } catch {}
    },
  });
})();
