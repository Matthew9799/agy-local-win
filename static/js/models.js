/* Model brand recognition, reasoning levels, profiles, config & model bottom sheet */
(() => {
  "use strict";
  const Agy = window.Agy;
  const { state, $, api, escapeHtml, showToast } = Agy;

  const MODEL_BRAND_RULES = [
    { id: "qwen",     label: "Qwen",     re: /(?:^|[\s/_:.-])(?:qwen\d*(?:\.\d+)?|qwq|qvq|tongyi)(?:$|[\s/_:.-]|\d)/i },
    { id: "gemini",   label: "Gemini",   re: /(?:^|[\s/_:.-])gemini(?:$|[\s/_:.-]|\d)/i },
    { id: "gemma",    label: "Gemma",    re: /(?:^|[\s/_:.-])(?:gemma\d*|codegemma|paligemma)(?:$|[\s/_:.-]|\d)/i },
    { id: "claude",   label: "Claude",   re: /(?:^|[\s/_:.-])(?:claude|anthropic|sonnet|opus|haiku)(?:$|[\s/_:.-]|\d)/i },
    { id: "openai",   label: "OpenAI",   re: /(?:^|[\s/_:.-])(?:gpt|chatgpt|openai|o[134](?:[-_.]?(?:mini|pro|preview|high))?)(?:$|[\s/_:.-]|\d)/i },
    { id: "deepseek", label: "DeepSeek", re: /(?:^|[\s/_:.-])(?:deepseek|ds[-_]?r1)(?:$|[\s/_:.-]|\d)/i },
    { id: "llama",    label: "Llama",    re: /(?:^|[\s/_:.-])(?:meta[-_]?llama|codellama|llama\d*)(?:$|[\s/_:.-]|\d)/i },
    { id: "mistral",  label: "Mistral",  re: /(?:^|[\s/_:.-])(?:mistral|mixtral|codestral|devstral|pixtral|ministral|mathstral)(?:$|[\s/_:.-]|\d)/i },
    { id: "glm",      label: "GLM",      re: /(?:^|[\s/_:.-])(?:chatglm|codegeex|glm\d*|zhipu|zai[-_]?org)(?:$|[\s/_:.-]|\d)/i },
    { id: "kimi",     label: "Kimi",     re: /(?:^|[\s/_:.-])(?:kimi|moonshot)(?:$|[\s/_:.-]|\d)/i },
    { id: "grok",     label: "Grok",     re: /(?:^|[\s/_:.-])(?:grok\d*|x[-_]?ai)(?:$|[\s/_:.-]|\d)/i },
  ];

  function resolveModelBrand(name, backendType = "") {
    const cleanName = String(name || "")
      .trim()
      .replace(/\.(?:gguf|safetensors|bin)$/i, "")
      .replace(/[@:][^/\s]+$/, "");
    const baseName = cleanName.includes("/") ? cleanName.split("/").pop() : cleanName;
    for (const candidate of [baseName, cleanName, String(backendType || "")]) {
      if (!candidate) continue;
      for (const rule of MODEL_BRAND_RULES) {
        if (rule.re.test(candidate)) {
          return { id: rule.id, label: rule.label, icon: `/static/models/${rule.id}.svg` };
        }
      }
    }
    return { id: "default", label: "Model", icon: "/static/models/default.svg" };
  }

  function getSupportedReasoningLevels() {
    if (Array.isArray(state.reasoningLevels) && state.reasoningLevels.length) {
      return state.reasoningLevels;
    }
    return ["low", "medium", "high"];
  }

  function formatReasoningLabel(level) {
    const l = String(level || "").toLowerCase();
    const map = {
      off: "Off",
      none: "Off",
      minimal: "Min",
      low: "Low",
      medium: "Medium",
      high: "High",
      xhigh: "X-High",
      max: "Max",
    };
    return map[l] || (l ? l.charAt(0).toUpperCase() + l.slice(1) : "Medium");
  }

  function resolveEffectiveReasoningLevel(rawLevel) {
    const levels = getSupportedReasoningLevels();
    const clean = String(rawLevel || "").toLowerCase();
    if (clean && levels.includes(clean)) return clean;
    if (state.defaultReasoningLevel && levels.includes(state.defaultReasoningLevel)) {
      return state.defaultReasoningLevel;
    }
    if (levels.includes("medium")) return "medium";
    if (levels.includes("high")) return "high";
    return levels[0] || "medium";
  }

  function renderReasoningSeg() {
    const seg = $("model-sheet-reasoning-seg");
    if (!seg) return;
    const levels = getSupportedReasoningLevels();
    const activeLevel = resolveEffectiveReasoningLevel(state.reasoningLevel);
    seg.innerHTML = "";
    for (const lvl of levels) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = `reasoning-opt${lvl === activeLevel ? " active" : ""}`;
      btn.dataset.reasoning = lvl;
      btn.textContent = formatReasoningLabel(lvl);
      btn.addEventListener("click", () => setReasoningLevel(lvl));
      seg.appendChild(btn);
    }
  }

  function getActiveModelDisplay() {
    const activeConv = state.conversations.find((c) => c.id === state.activeConvId);
    const backend = activeConv?.backend || $("backend-select")?.value || "primary";
    if (backend === "gemini") {
      return { name: "Gemini Cloud", backend: "gemini" };
    }
    const convModel = activeConv?.model && activeConv.model !== "auto" ? activeConv.model : "";
    const connModel = state.connection?.model && state.connection.model !== "auto" ? state.connection.model : "";
    const liveName = state.liveModelName || "";
    const raw = convModel || liveName || connModel || state.connection?.label || "Primary Model";
    const pretty = raw.split("/").pop().replace(/\.gguf$/i, "");
    return { name: pretty || raw, backend: state.connection?.type || backend };
  }

  function syncComposerModelChip() {
    const activeConv = state.conversations.find((c) => c.id === state.activeConvId);
    const rawLevel = activeConv?.reasoning_level || state.reasoningLevel || state.defaultReasoningLevel || "medium";
    const level = resolveEffectiveReasoningLevel(rawLevel);
    state.reasoningLevel = level;
    const { name, backend } = getActiveModelDisplay();
    const brand = resolveModelBrand(name, backend);
    const rLabel = formatReasoningLabel(level);

    const ic = $("composer-model-icon");
    if (ic) ic.src = brand.icon;
    const nm = $("composer-model-name");
    if (nm) nm.textContent = name;
    const rl = $("composer-reasoning-label");
    if (rl) rl.textContent = rLabel;

    const uIc = $("usage-model-icon");
    if (uIc) uIc.src = brand.icon;
    const uTitle = $("usage-model-title");
    if (uTitle) uTitle.textContent = name;
    const uReas = $("usage-reasoning-val");
    if (uReas) uReas.textContent = rLabel;

    renderReasoningSeg();
  }

  function syncUsageRings(pctUsed, cacheInfo = "") {
    const clampedUsed = Math.max(0, Math.min(100, Number(pctUsed || 0)));
    const leftPct = Math.max(0, Math.round(100 - clampedUsed));
    const ringCls = clampedUsed >= 80 ? "ctx-ring-red" : clampedUsed >= 55 ? "ctx-ring-amber" : "ctx-ring-green";

    const miniRing = $("usage-mini-ring");
    if (miniRing) {
      const c = 56.55;
      miniRing.style.strokeDashoffset = (c * (clampedUsed / 100)).toFixed(2);
      miniRing.classList.remove("ctx-ring-green", "ctx-ring-amber", "ctx-ring-red");
      miniRing.classList.add(ringCls);
    }
    const miniPct = $("usage-mini-pct");
    if (miniPct) miniPct.textContent = `${leftPct}% left`;

    const heroRing = $("usage-hero-ring-fg");
    if (heroRing) {
      const c = 207.35;
      heroRing.style.strokeDashoffset = (c * (clampedUsed / 100)).toFixed(2);
      heroRing.classList.remove("ctx-ring-green", "ctx-ring-amber", "ctx-ring-red");
      heroRing.classList.add(ringCls);
    }
    const heroPct = $("usage-hero-pct");
    if (heroPct) heroPct.textContent = `${leftPct}%`;

    const kvEl = $("usage-kv-label");
    if (kvEl) kvEl.textContent = cacheInfo ? cacheInfo.replace(/^\s*·\s*/, "") : "Live context occupancy";
  }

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
      Agy.populateConnectionForm?.(res.connection);
      Agy.applyProviderChrome?.(res.connection.type, res.connection.label);
      await Agy.refreshStatus?.();
      syncComposerModelChip();
      renderModelSheetList();
      showToast(`Switched to "${res.profile_name}"`);
    } catch (e) {
      showToast(e.message, 4500);
    }
  }

  function applyConfigData(cfgData) {
    if (!cfgData) return;
    if (cfgData.workspaces?.length) state.workspaces = cfgData.workspaces;
    if (cfgData.default_workspace) {
      state.defaultWorkspace = cfgData.default_workspace;
      state.filesPath = cfgData.default_workspace;
      if ($("active-workspace-pill")) $("active-workspace-pill").textContent = cfgData.default_workspace;
      if ($("files-path")) $("files-path").textContent = cfgData.default_workspace;
      if ($("diff-path")) $("diff-path").textContent = cfgData.default_workspace;
    }
    if (cfgData.presets) state.providerPresets = cfgData.presets;
    if (cfgData.profiles) state.profiles = cfgData.profiles;
    if (cfgData.connection) {
      state.connection = cfgData.connection;
      if (cfgData.connection.compaction_token_threshold) {
        state.compactionThreshold = Number(cfgData.connection.compaction_token_threshold);
      }
      Agy.applyProviderChrome?.(cfgData.connection.type, cfgData.connection.label);
    }
    if (cfgData.mcp_servers) state.mcpCatalog = cfgData.mcp_servers;
    if (cfgData.personas) state.personas = cfgData.personas;
    if (cfgData.templates) state.templates = cfgData.templates;
    if (cfgData.idle_unload_minutes != null && $("idle-unload-select")) {
      $("idle-unload-select").value = String(cfgData.idle_unload_minutes);
    }
    // v2.6.0: reflect the mandatory-notes injection toggle from /api/config.
    if (cfgData.mandatory_notes_enabled != null && $("toggle-mandatory-notes")) {
      $("toggle-mandatory-notes").checked = Boolean(cfgData.mandatory_notes_enabled);
    }
    state.geminiConfigured = Boolean(cfgData.gemini_configured);
    populateWorkspaces();
    populatePersonas();
    renderTemplates();
    Agy.renderMcpList?.();
    renderProfilesUi();
    syncComposerModelChip();
  }

  async function loadConfig() {
    const cfgData = await api("/api/config");
    applyConfigData(cfgData);
    return cfgData;
  }

  function showModelSheetView(view = "model") {
    $("model-sheet-main")?.classList.toggle("hidden", view !== "model");
    $("model-sheet-usage")?.classList.toggle("hidden", view !== "usage");
  }

  function renderModelSheetList() {
    const list = $("model-sheet-list");
    if (!list) return;
    const activeConv = state.conversations.find((c) => c.id === state.activeConvId);
    const activeBackend = activeConv?.backend || $("backend-select")?.value || "primary";
    const activeModel = activeConv?.model || "auto";
    const rLabel = formatReasoningLabel(state.reasoningLevel);

    const entries = [];
    const primaryName = state.liveModelName || (state.connection?.model && state.connection.model !== "auto" ? state.connection.model : "") || state.connection?.label || "Primary Local Model";
    const activeIsPrimary = activeBackend !== "gemini" && (!activeModel || activeModel === "auto" || activeModel === primaryName);
    entries.push({
      key: "primary:auto",
      name: primaryName.split("/").pop().replace(/\.gguf$/i, ""),
      backend: "primary",
      model: "auto",
      brandHint: state.connection?.type || "strata",
      badge: state.connection?.label || "Local",
      active: activeIsPrimary,
    });

    for (const mid of (state.availableModels || []).slice(0, 10)) {
      if (!mid || mid === primaryName) continue;
      entries.push({
        key: `primary:${mid}`,
        name: String(mid).split("/").pop().replace(/\.gguf$/i, ""),
        backend: "primary",
        model: mid,
        brandHint: state.connection?.type || "",
        badge: "",
        active: activeBackend !== "gemini" && activeModel === mid,
      });
    }

    const activeProfileId = state.connection?.active_profile_id || "";
    for (const prof of state.profiles || []) {
      entries.push({
        key: `profile:${prof.id}`,
        name: prof.model && prof.model !== "auto" ? prof.model : prof.name,
        backend: "profile",
        profileId: prof.id,
        brandHint: prof.type || "",
        badge: prof.name,
        active: Boolean(activeProfileId && prof.id === activeProfileId),
      });
    }

    if (state.geminiConfigured) {
      entries.push({
        key: "gemini:cloud",
        name: "Gemini Cloud",
        backend: "gemini",
        model: "auto",
        brandHint: "gemini",
        badge: "Cloud",
        active: activeBackend === "gemini",
      });
    }

    list.innerHTML = "";
    for (const item of entries) {
      const brand = resolveModelBrand(item.name, item.brandHint);
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = `ms-row${item.active ? " active" : ""}`;
      btn.innerHTML = `
        <span class="ms-row-left">
          <img class="model-brand-ic" src="${escapeHtml(brand.icon)}" alt="" />
          <span class="ms-row-name truncate">${escapeHtml(item.name)}</span>
          <span class="ms-row-sub">${escapeHtml(rLabel)}</span>
          ${item.badge ? `<span class="ms-row-pill">${escapeHtml(item.badge)}</span>` : ""}
        </span>
        <span>${item.active ? "✓" : "›"}</span>
      `;
      btn.addEventListener("click", async () => {
        try {
          if (item.backend === "profile" && item.profileId) {
            await api(`/api/settings/profiles/${encodeURIComponent(item.profileId)}/activate`, { method: "POST" });
            await loadConfig();
            await Agy.refreshStatus?.();
            showToast(`Switched profile: ${item.badge || item.name}`);
          } else {
            const sel = $("backend-select");
            if (sel) sel.value = item.backend === "gemini" ? "gemini" : "primary";
            if (state.activeConvId) {
              const res = await api(`/api/conversations/${state.activeConvId}`, {
                method: "PATCH",
                body: JSON.stringify({ backend: item.backend === "gemini" ? "gemini" : "primary", model: item.model || "auto" }),
              });
              const idx = state.conversations.findIndex((c) => c.id === state.activeConvId);
              if (idx >= 0 && res?.conversation) state.conversations[idx] = { ...state.conversations[idx], ...res.conversation };
            }
            showToast(`Model set to ${item.name}`);
          }
          syncComposerModelChip();
          $("model-sheet-modal")?.classList.add("hidden");
        } catch (e) { showToast(e.message); }
      });
      list.appendChild(btn);
    }
  }

  async function setReasoningLevel(level) {
    const clean = resolveEffectiveReasoningLevel(level);
    state.reasoningLevel = clean;
    const activeIdx = state.conversations.findIndex((c) => c.id === state.activeConvId);
    if (activeIdx >= 0) {
      state.conversations[activeIdx] = { ...state.conversations[activeIdx], reasoning_level: clean };
    }
    syncComposerModelChip();
    renderModelSheetList();
    if (state.activeConvId) {
      try {
        const res = await api(`/api/conversations/${state.activeConvId}`, {
          method: "PATCH",
          body: JSON.stringify({ reasoning_level: clean }),
        });
        const idx = state.conversations.findIndex((c) => c.id === state.activeConvId);
        if (idx >= 0 && res?.conversation) state.conversations[idx] = { ...state.conversations[idx], ...res.conversation };
        syncComposerModelChip();
      } catch (e) { showToast(e.message); }
    }
  }

  // v2.7.0: golden-prefill sidebar panel (under MCP Servers). Visible only
  // when the built-in engine has slot caching ON. Surfaces bake/restore state,
  // warns when the static-prefix hash drifted (MCP list / persona / notes
  // changes) and offers a manual re-bake with live progress.
  async function refreshGoldenPrefillPanel() {
    const panel = $("golden-prefill-panel");
    if (!panel) return;
    let ls = state.llamaSlots;
    if (!ls) {
      try {
        ls = await api("/api/llama-slots/status");
        state.llamaSlots = ls;
      } catch {
        panel.classList.add("hidden");
        return;
      }
    }
    if (!ls || !ls.enabled) {
      panel.classList.add("hidden");
      return;
    }
    panel.classList.remove("hidden");
    const stateEl = $("golden-prefill-state");
    const noteEl = $("golden-prefill-note");
    const progWrap = $("golden-prefill-progress");
    const progFill = $("golden-prefill-progress-fill");
    const regenBtn = $("btn-golden-regen");
    const inFlight = Boolean(ls.golden_phase && ls.golden_phase !== "idle" && ls.golden_phase !== "failed");
    let badge = "Ready";
    let badgeCls = "badge badge-green";
    let note = "Static system prompt is baked — new chats restore it in seconds instead of re-prefilling.";
    if (!ls.golden_file_present) {
      badge = "Not baked";
      badgeCls = "badge";
      note = "No golden slot file yet — it will be baked on the first message (or press Re-bake now).";
    } else if (ls.golden_stale) {
      badge = "Stale";
      badgeCls = "badge badge-amber";
      note = "The MCP server list, persona, or mandatory-notes changed since the last bake — the next message re-bakes automatically, or press Re-bake now.";
    } else if (ls.golden_phase === "failed") {
      badge = "Failed";
      badgeCls = "badge badge-red";
      note = (ls.golden_progress && ls.golden_progress.error) || "Last bake/restore failed — the first message will prefill normally.";
    } else if (ls.golden_ready_this_run) {
      badge = "Warm";
      badgeCls = "badge badge-green";
      note = "Golden slot is warm in slot 0 this run — first messages start with a near-100% prefix cache hit.";
    }
    if (inFlight) {
      const prog = ls.golden_progress || {};
      badge = prog.phase === "restoring" ? "Restoring…" : prog.phase === "baking" ? "Baking…" : "Waiting…";
      badgeCls = "badge badge-amber";
      note = prog.detail || prog.error || note;
      if (progFill) progFill.style.width = `${Math.max(4, Math.min(98, Number(prog.pct || 5)))}%`;
      progWrap?.classList.remove("hidden");
    } else {
      progWrap?.classList.add("hidden");
    }
    if (stateEl) { stateEl.textContent = badge; stateEl.className = badgeCls; }
    if (noteEl) noteEl.textContent = note;
    if (regenBtn) regenBtn.disabled = inFlight || state.goldenPrefillBusy;
  }

  async function rebakeGoldenPrefill() {
    const btn = $("btn-golden-regen");
    if (btn) { btn.disabled = true; btn.textContent = "Re-baking…"; }
    try {
      // Force a fresh bake regardless of the warm-this-run marker: the manual
      // button exists precisely for "the prompt changed, redo it now".
      const res = await api("/api/llama-slots/bake", { method: "POST" });
      if (res && res.ok) {
        showToast(`Golden prefill re-baked (${res.n_saved ?? "?"} tokens)`, 3500);
      } else {
        showToast(`Golden re-bake: ${res?.error || res?.reason || "unavailable"}`, 5000);
      }
    } catch (e) {
      showToast(`Golden re-bake failed: ${e.message}`, 4500);
    } finally {
      if (btn) { btn.disabled = false; btn.textContent = "Re-bake Prefill Now"; }
      try { state.llamaSlots = await api("/api/llama-slots/status"); } catch {}
      refreshGoldenPrefillPanel();
    }
  }

  Object.assign(Agy, {
    MODEL_BRAND_RULES,
    resolveModelBrand,
    getSupportedReasoningLevels,
    formatReasoningLabel,
    resolveEffectiveReasoningLevel,
    renderReasoningSeg,
    setReasoningLevel,
    getActiveModelDisplay,
    syncComposerModelChip,
    syncUsageRings,
    populateWorkspaces,
    populatePersonas,
    renderTemplates,
    renderProfilesUi,
    activateProfile,
    applyConfigData,
    loadConfig,
    showModelSheetView,
    renderModelSheetList,
    refreshGoldenPrefillPanel,
    rebakeGoldenPrefill,
  });
})();
