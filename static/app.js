/* Antigravity Local Web UI — Application bootstrap & event wiring */
(() => {
  "use strict";
  const Agy = window.Agy;
  const {
    state,
    $,
    api,
    showToast,
    showLogin,
    showApp,
    openSidebar,
    closeSidebar,
    teardownApp,
    startAppPolls,
    refreshPushSubscriptionState,
    syncPushUiState,
    enableWebPush,
    disableWebPush,
    updateNotifyButton,
    registerPasskey,
    loginWithPasskey,
    refreshStatus,
    populatePersonas,
    renderTemplates,
    renderProfilesUi,
    activateProfile,
    applyConfigData,
    renderApprovalModePill,
    syncComposerModelChip,
    showModelSheetView,
    renderModelSheetList,
    setReasoningLevel,
    refreshLiveContext,
    addContextConversation,
    downloadActiveUpload,
    uploadAttachments,
    renderConversations,
    loadConversations,
    createNewConversation,
    getInitialConvId,
    clearActiveConversationState,
    saveBootCache,
    restoreBootCache,
    saveDraft,
    downloadViaFetch,
    selectConversation,
    syncActiveConvSettings,
    getSelectConvSeq,
    openParentConversation,
    settleActiveCancelledUi,
    closeDiffReviewModal,
    updateJumpButton,
    scrollToBottom,
    getProgrammaticScrollUntil,
    setUserScrolledUp,
    getLastSseByteMs,
    getActiveStreamReader,
    syncPendingApprovals,
    setDrawerMaximized,
    reconnectLiveTurn,
    hideSlashPopover,
    renderSlashPopover,
    sendPrompt,
    initPtyTerminal,
    selectDrawerTab,
    loadAutomationsHub,
    loadOpsPanel,
    loadDockerContainers,
    loadFiles,
    setFileEditMode,
    saveEditedFile,
    openFilePreview,
    loadGitDiff,
    stopLogStream,
    toggleLogStream,
    loadArtifacts,
    renderPalette,
    openPalette,
    closePalette,
    loadSubagentSettings,
    loadSubagentRuns,
    saveSubagentSettings,
    refreshOrchBoard,
    inspectSubagentRun,
    launchSubagentFromChat,
    refreshSubagentsEnabled,
    getOrchRunsCache,
    getInspectedRunId,
    isOrchCollapsed,
    setOrchCollapsed,
    renderWorkflowList,
    openWorkflowModal,
    wfRow,
    launchWorkflow,
    workflowListAction,
    refreshWorkflowTemplates,
    templateBarAction,
    wfTemplateListAction,
    renderMcpList,
    renderMcpTable,
    loadMcpSettings,
    switchSettingsTab,
    applyConnectionTypeUI,
    collectConnectionPayload,
    runConnectionTest,
    saveConnectionSettings,
    openSecurityModal,
    updateSecurityBadges,
    loadSessions,
    loadAutoResumeSetting,
    loadSharedSkills,
  } = Agy;

  function wireEvents() {
    // ---- Sidebar resize: drag the edge handle to set width, persisted per browser ----
    const SIDEBAR_W_KEY = "agy_sidebar_w";
    const SIDEBAR_W_MIN = 220;
    const SIDEBAR_W_MAX = 560;
    const applySidebarWidth = (px) => {
      const w = Math.max(SIDEBAR_W_MIN, Math.min(SIDEBAR_W_MAX, Math.round(px)));
      document.documentElement.style.setProperty("--sidebar-w", `${w}px`);
      $("sidebar").classList.toggle("is-narrow", w < 260);
      return w;
    };
    try {
      const savedW = parseInt(localStorage.getItem(SIDEBAR_W_KEY) || "", 10);
      if (Number.isFinite(savedW) && savedW > 0) applySidebarWidth(savedW);
    } catch {}
    const resizer = $("sidebar-resizer");
    if (resizer) {
      let dragStartX = 0;
      let dragStartW = 0;
      let dragging = false;
      resizer.addEventListener("pointerdown", (ev) => {
        if (window.matchMedia("(max-width: 900px)").matches) return;
        ev.preventDefault();
        dragging = true;
        dragStartX = ev.clientX;
        dragStartW = $("sidebar").getBoundingClientRect().width;
        resizer.classList.add("dragging");
        document.body.classList.add("sidebar-resizing");
        resizer.setPointerCapture(ev.pointerId);
      });
      resizer.addEventListener("pointermove", (ev) => {
        if (!dragging) return;
        applySidebarWidth(dragStartW + (ev.clientX - dragStartX));
      });
      const endDrag = (ev) => {
        if (!dragging) return;
        dragging = false;
        resizer.classList.remove("dragging");
        document.body.classList.remove("sidebar-resizing");
        try { if (ev.pointerId != null) resizer.releasePointerCapture(ev.pointerId); } catch {}
        const cur = parseInt(document.documentElement.style.getPropertyValue("--sidebar-w"), 10) || 292;
        try { localStorage.setItem(SIDEBAR_W_KEY, String(cur)); } catch {}
      };
      resizer.addEventListener("pointerup", endDrag);
      resizer.addEventListener("pointercancel", endDrag);
      resizer.addEventListener("dblclick", () => {
        const w = applySidebarWidth(292);
        try { localStorage.setItem(SIDEBAR_W_KEY, String(w)); } catch {}
      });
    }

    document.addEventListener("keydown", (ev) => {
      if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "k") {
        if (!state.user || $("app-view")?.classList.contains("hidden")) return;
        ev.preventDefault();
        if ($("cmd-palette").classList.contains("hidden")) openPalette();
        else closePalette();
      } else if (ev.key === "Escape") {
        const slashPop = $("slash-popover");
        if (slashPop && !slashPop.classList.contains("hidden")) { hideSlashPopover(); return; }
        const diffModal = $("diff-review-modal");
        if (diffModal && !diffModal.classList.contains("hidden")) { closeDiffReviewModal(); return; }
        const uvModal = $("upload-viewer-modal");
        if (uvModal && !uvModal.classList.contains("hidden")) { uvModal.classList.add("hidden"); return; }
        const palette = $("cmd-palette");
        if (palette && !palette.classList.contains("hidden")) { closePalette(); return; }
        const modelSheet = $("model-sheet-modal");
        if (modelSheet && !modelSheet.classList.contains("hidden")) { modelSheet.classList.add("hidden"); return; }
        const wfModal = $("workflow-modal");
        if (wfModal && !wfModal.classList.contains("hidden")) { wfModal.classList.add("hidden"); return; }
        const subModal = $("subagent-spawn-modal");
        if (subModal && !subModal.classList.contains("hidden")) { subModal.classList.add("hidden"); return; }
        const secModal = $("security-modal");
        if (secModal && !secModal.classList.contains("hidden")) { secModal.classList.add("hidden"); return; }
        const wfPop = $("workflow-list-pop");
        if (wfPop && !wfPop.classList.contains("hidden")) { wfPop.classList.add("hidden"); return; }
        const tplPop = $("templates-popover");
        if (tplPop && !tplPop.classList.contains("hidden")) { tplPop.classList.add("hidden"); return; }
        const orchPop = $("orch-batch-pop");
        if (orchPop && !orchPop.classList.contains("hidden")) { orchPop.classList.add("hidden"); return; }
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
        state.user = res.username || $("login-user").value.trim() || "admin";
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
        setUserScrolledUp(true);
        state.autoScroll = false;
        updateJumpButton();
      }
    }, { passive: true });
    msgBox.addEventListener("touchstart", (ev) => {
      if (ev.touches.length) touchStartY = ev.touches[0].clientY;
    }, { passive: true });
    msgBox.addEventListener("touchmove", (ev) => {
      if (ev.touches.length && ev.touches[0].clientY > touchStartY + 8) {
        setUserScrolledUp(true);
        state.autoScroll = false;
        updateJumpButton();
      }
    }, { passive: true });
    msgBox.addEventListener("toggle", (ev) => {
      const det = ev.target;
      if (det && det.tagName === "DETAILS" && (det.classList.contains("agy-activity") || det.classList.contains("tool-card"))) {
        if (det.open) {
          setUserScrolledUp(true);
          state.autoScroll = false;
          updateJumpButton();
        }
      }
    }, true);
    msgBox.addEventListener("scroll", () => {
      if (Date.now() < getProgrammaticScrollUntil()) return;
      const gap = msgBox.scrollHeight - msgBox.scrollTop - msgBox.clientHeight;
      if (gap > 8) {
        setUserScrolledUp(true);
        state.autoScroll = false;
      } else {
        setUserScrolledUp(false);
        state.autoScroll = true;
      }
      updateJumpButton();
    }, { passive: true });
    $("btn-jump-bottom").addEventListener("click", () => scrollToBottom(true));

    $("btn-passkey-login").addEventListener("click", loginWithPasskey);
    $("btn-passkey-register").addEventListener("click", registerPasskey);
    $("btn-download-backup").addEventListener("click", () => { downloadViaFetch("/api/backup/export", "agy-backup.zip"); });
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
    $("toggle-allow-all").addEventListener("change", () => {
      syncActiveConvSettings();
      // Keep the topbar Auto/Review pill in lockstep with the approval toggle
      // even while no turn is streaming (the SSE approval_mode event only
      // fires at turn start otherwise).
      const allow = $("toggle-allow-all").checked;
      const reviewEdits = !$("toggle-review-edits").checked;
      renderApprovalModePill(allow && reviewEdits ? "yolo" : "standard", {
        allow_all_tools: allow,
        review_file_edits: reviewEdits,
      });
    });

    $("idle-unload-select").addEventListener("change", async () => {
      const mins = Number($("idle-unload-select").value);
      await api("/api/settings", { method: "PATCH", body: JSON.stringify({ idle_unload_minutes: mins }) });
      showToast(mins ? `Auto-unload set to ${mins} min` : "Auto-unload disabled");
    });

    // v2.6.0: mandatory-notes injection toggle (low-spec llama.cpp devices can
    // disable it to shrink the shared static system prefix for faster caching).
    const mandatoryNotesToggle = $("toggle-mandatory-notes");
    if (mandatoryNotesToggle) {
      mandatoryNotesToggle.addEventListener("change", async () => {
        const on = mandatoryNotesToggle.checked;
        try {
          await api("/api/settings", { method: "PATCH", body: JSON.stringify({ mandatory_notes_enabled: on }) });
          showToast(on
            ? "Mandatory notes injection ON — standing rules load into every prompt (larger cached prefix)"
            : "Mandatory notes injection OFF — smaller static prefix for low-spec devices; re-enable to restore rule injection");
        } catch (e) { showToast(e.message, 4500); }
      });
    }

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

    $("btn-attach").addEventListener("click", () => $("file-upload-input").click());
    $("file-upload-input").addEventListener("change", (ev) => { if (ev.target.files?.length) uploadAttachments(ev.target.files); ev.target.value = ""; });
    const dropZone = $("chat-drop-zone");
    dropZone.addEventListener("dragover", (ev) => {
      ev.preventDefault();
      const types = Array.from(ev.dataTransfer?.types || []);
      if (types.includes("application/x-agy-conv")) {
        dropZone.classList.add("is-conv-drop-target");
      } else {
        dropZone.classList.add("drag-over");
      }
    });
    dropZone.addEventListener("dragleave", () => {
      dropZone.classList.remove("drag-over");
      dropZone.classList.remove("is-conv-drop-target");
    });
    dropZone.addEventListener("drop", (ev) => {
      ev.preventDefault();
      dropZone.classList.remove("drag-over");
      dropZone.classList.remove("is-conv-drop-target");
      const convPayload = typeof ev.dataTransfer?.getData === "function" ? ev.dataTransfer.getData("application/x-agy-conv") : "";
      if (convPayload) {
        try {
          addContextConversation(JSON.parse(convPayload));
        } catch {}
        return;
      }
      if (ev.dataTransfer?.files?.length) uploadAttachments(ev.dataTransfer.files);
    });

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
      Agy.renderQueueBanner();
    });

    $("btn-terminal").addEventListener("click", () => {
      $("tools-drawer").classList.toggle("hidden");
      if ($("tools-drawer").classList.contains("hidden")) stopLogStream();
      else {
        const activeTab = document.querySelector(".tab-btn.active")?.dataset.tab || "terminal";
        selectDrawerTab(activeTab);
      }
    });
    $("btn-close-tools").addEventListener("click", () => {
      setDrawerMaximized(false);
      $("tools-drawer").classList.add("hidden");
      stopLogStream();
    });
    $("btn-drawer-maximize")?.addEventListener("click", () => setDrawerMaximized(!state.drawerMaximized));
    $("btn-refresh-automations")?.addEventListener("click", loadAutomationsHub);
    $("btn-file-load-more")?.addEventListener("click", () => {
      if (state.previewChunk && state.previewChunk.hasMore) {
        openFilePreview(state.previewChunk.path, state.previewChunk.endLine + 1, true);
      }
    });
    $("btn-pill-return-chat")?.addEventListener("click", () => {
      setDrawerMaximized(false);
      $("prompt-input")?.focus();
    });
    $("btn-pill-stop")?.addEventListener("click", () => { cancelActiveTurn(); });
    (() => {
      const pill = $("floating-agent-pill");
      if (!pill) return;
      let dragging = false, startX = 0, startY = 0, origLeft = 0, origTop = 0;
      pill.addEventListener("pointerdown", (ev) => {
        if (ev.target.closest("button")) return;
        dragging = true;
        const rect = pill.getBoundingClientRect();
        startX = ev.clientX;
        startY = ev.clientY;
        origLeft = rect.left;
        origTop = rect.top;
        pill.setPointerCapture?.(ev.pointerId);
      });
      pill.addEventListener("pointermove", (ev) => {
        if (!dragging) return;
        const dx = ev.clientX - startX;
        const dy = ev.clientY - startY;
        const x = Math.max(8, Math.min(window.innerWidth - pill.offsetWidth - 8, origLeft + dx));
        const y = Math.max(8, Math.min(window.innerHeight - pill.offsetHeight - 8, origTop + dy));
        pill.style.left = `${x}px`;
        pill.style.top = `${y}px`;
        pill.style.right = "auto";
        pill.style.bottom = "auto";
      });
      pill.addEventListener("pointerup", () => { dragging = false; });
      pill.addEventListener("pointercancel", () => { dragging = false; });
    })();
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

    $("btn-model-picker")?.addEventListener("click", () => {
      syncComposerModelChip();
      renderModelSheetList();
      showModelSheetView("model");
      $("model-sheet-modal")?.classList.remove("hidden");
      refreshLiveContext(true);
    });
    $("btn-close-model-sheet")?.addEventListener("click", () => $("model-sheet-modal")?.classList.add("hidden"));
    $("model-sheet-modal")?.addEventListener("click", (ev) => {
      if (ev.target === $("model-sheet-modal")) $("model-sheet-modal").classList.add("hidden");
    });
    $("btn-open-usage-view")?.addEventListener("click", () => {
      syncComposerModelChip();
      showModelSheetView("usage");
      refreshLiveContext(true);
    });
    $("btn-open-model-manager")?.addEventListener("click", () => {
      $("model-sheet-modal")?.classList.add("hidden");
      openSecurityModal("conn");
      Agy.loadDesktopEnginePanel?.().then(() => {
        $("desktop-engine-block")?.scrollIntoView({ behavior: "smooth", block: "start" });
      });
    });
    $("btn-usage-back")?.addEventListener("click", () => showModelSheetView("model"));
    $("btn-usage-compact")?.addEventListener("click", () => {
      $("model-sheet-modal")?.classList.add("hidden");
      sendPrompt("/compact");
    });
    document.querySelectorAll(".reasoning-opt").forEach((b) => {
      b.addEventListener("click", () => setReasoningLevel(b.dataset.reasoning));
    });

    $("btn-close-upload-viewer")?.addEventListener("click", () => $("upload-viewer-modal")?.classList.add("hidden"));
    $("upload-viewer-modal")?.addEventListener("click", (ev) => {
      if (ev.target === $("upload-viewer-modal")) $("upload-viewer-modal").classList.add("hidden");
    });
    $("btn-uv-download")?.addEventListener("click", downloadActiveUpload);

    $("btn-security").addEventListener("click", () => { closeSidebar(); openSecurityModal("conn"); Agy.loadDesktopEnginePanel?.(); });
    $("btn-open-mcp-settings")?.addEventListener("click", () => { closeSidebar(); openSecurityModal("mcp"); Agy.loadDesktopEnginePanel?.(); });
    // v2.7.0: manual golden-prefill re-bake (sidebar panel under MCP Servers).
    $("btn-golden-regen")?.addEventListener("click", () => Agy.rebakeGoldenPrefill?.());
    function openMcpSettingsShortcut() {
      closeSidebar();
      openSecurityModal("mcp");
      Agy.loadDesktopEnginePanel?.();
      const fold = document.querySelector(".sidebar-config-fold");
      if (fold && !fold.open) fold.open = true;
    }
    if (location.hash === "#mcp") openMcpSettingsShortcut();
    window.addEventListener("hashchange", () => { if (location.hash === "#mcp") openMcpSettingsShortcut(); });
    $("btn-close-security").addEventListener("click", () => $("security-modal").classList.add("hidden"));
    $("security-modal").addEventListener("click", (ev) => { if (ev.target === $("security-modal")) $("security-modal").classList.add("hidden"); });
    document.querySelectorAll(".settings-tab").forEach((btn) => {
      btn.addEventListener("click", () => {
        switchSettingsTab(btn.dataset.stab);
        if (btn.dataset.stab === "mcp") loadMcpSettings(true);
        if (btn.dataset.stab === "subagents") loadSubagentSettings();
        if (btn.dataset.stab === "general") {
          loadAutoResumeSetting();
          loadSharedSkills();
        }
      });
    });

    $("toggle-auto-resume")?.addEventListener("change", async (ev) => {
      const enabled = Boolean(ev.target.checked);
      try {
        await api("/api/settings/auto-resume", { method: "PATCH", body: JSON.stringify({ enabled }) });
        const badge = $("auto-resume-badge");
        if (badge) badge.textContent = enabled ? "On" : "Off";
        showToast(enabled ? "Auto Resume enabled" : "Auto Resume disabled");
      } catch (e) { showToast(e.message); }
    });

    $("skill-form")?.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const name = $("skill-name")?.value.trim() || "";
      if (!name) return;
      const description = $("skill-desc")?.value.trim() || "";
      const content = $("skill-content")?.value || "";
      try {
        await api("/api/skills", {
          method: "POST",
          body: JSON.stringify({ name, description, content, enabled: true }),
        });
        $("skill-name").value = "";
        $("skill-desc").value = "";
        $("skill-content").value = "";
        await loadSharedSkills();
        showToast(`Saved shared skill: ${name}`);
      } catch (e) { showToast(e.message); }
    });
    $("mcp-search")?.addEventListener("input", renderMcpTable);
    $("mcp-filter")?.addEventListener("change", renderMcpTable);
    $("btn-subagents-launch")?.addEventListener("click", launchSubagentFromChat);
    $("btn-subagents-save")?.addEventListener("click", saveSubagentSettings);
    $("btn-subagents-refresh")?.addEventListener("click", loadSubagentRuns);
    $("orch-head")?.addEventListener("click", (ev) => {
      if (ev.target.closest("button")) return;
      const next = !isOrchCollapsed();
      setOrchCollapsed(next);
      $("orch-board")?.classList.toggle("collapsed", next);
    });
    $("btn-orch-toggle")?.addEventListener("click", () => {
      const next = !isOrchCollapsed();
      setOrchCollapsed(next);
      $("orch-board")?.classList.toggle("collapsed", next);
    });
    $("btn-live-agents")?.addEventListener("click", () => {
      const runs = getOrchRunsCache();
      const runningRun = runs.find((r) => r.status === "running" || r.status === "queued") || runs[0];
      if (runningRun) inspectSubagentRun(runningRun.id);
      else { $("tools-drawer")?.classList.remove("hidden"); selectDrawerTab("subagents"); }
    });
    $("messages")?.addEventListener("click", async (ev) => {
      const stopSubBtn = ev.target.closest("[data-sub-stop]");
      if (stopSubBtn) {
        ev.preventDefault();
        ev.stopPropagation();
        const rid = stopSubBtn.dataset.subStop;
        if (rid) {
          try {
            await api(`/api/subagents/${encodeURIComponent(rid)}/cancel`, { method: "POST" });
            showToast("Subagent stopped");
            refreshOrchBoard();
          } catch (e) { showToast(`Stop failed: ${e.message}`); }
        }
        return;
      }
      const inspBtn = ev.target.closest("[data-sub-inspect]");
      if (inspBtn) {
        ev.preventDefault();
        ev.stopPropagation();
        const tid = inspBtn.dataset.subInspect;
        const match = getOrchRunsCache().find((r) => r.id === tid);
        if (match) { inspectSubagentRun(match.id); return; }
        for (const m of state.messages) {
          const t = (m.tools || []).find((x) => x.subagent_run_id === tid || x.id === tid);
          if (t) {
            inspectSubagentRun(t.subagent_run_id || t.id);
            return;
          }
        }
        inspectSubagentRun(tid);
        return;
      }
      const subLine = ev.target.closest(".agy-subagent-line[data-sub-line]");
      if (subLine && !ev.target.closest("button")) {
        ev.preventDefault();
        ev.stopPropagation();
        const rid = subLine.dataset.subLine;
        if (rid) inspectSubagentRun(rid);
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
    $("btn-back-to-parent")?.addEventListener("click", openParentConversation);
    $("btn-sub-insp-open")?.addEventListener("click", () => {
      const rid = getInspectedRunId();
      const cur = Agy.getInspectedRun?.();
      const r = (cur && cur.id === rid ? cur : null) || getOrchRunsCache().find((x) => x.id === rid);
      if (r?.child_conversation_id) selectConversation(r.child_conversation_id, null, state.activeConvId);
    });
    $("btn-sub-insp-synth")?.addEventListener("click", async () => {
      const rid = getInspectedRunId();
      if (!rid) return;
      try { await api(`/api/subagents/${rid}/synthesize`, { method: "POST" }); showToast("↙ Inserted result into parent chat"); }
      catch (e) { showToast(`Insert failed: ${e.message}`); }
    });
    $("btn-sub-insp-retry")?.addEventListener("click", async () => {
      const rid = getInspectedRunId();
      if (!rid) return;
      try {
        const res = await api(`/api/subagents/${rid}/retry`, { method: "POST" });
        showToast("↻ Retrying subagent…");
        refreshOrchBoard();
        if (res?.run?.id) inspectSubagentRun(res.run.id);
      } catch (e) { showToast(`Retry failed: ${e.message}`); }
    });
    $("btn-sub-insp-cancel")?.addEventListener("click", async () => {
      const rid = getInspectedRunId();
      if (!rid) return;
      try { await api(`/api/subagents/${rid}/cancel`, { method: "POST" }); showToast("Subagent cancelled"); }
      catch (e) { showToast(`Cancel failed: ${e.message}`); }
      refreshOrchBoard();
    });
    $("sub-insp-steer-form")?.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const rid = getInspectedRunId();
      if (!rid) return;
      const inp = $("sub-insp-steer-input");
      const text = (inp?.value || "").trim();
      if (!text) return;
      try {
        const res = await api(`/api/subagents/${rid}/steer`, { method: "POST", body: JSON.stringify({ text }) });
        inp.value = "";
        Agy.renderInspectorThread(res.messages || []);
        showToast("Steering instruction sent");
      } catch (e) { showToast(`Steer failed: ${e.message}`); }
    });
    $("btn-workflow-new")?.addEventListener("click", openWorkflowModal);
    $("btn-close-workflow")?.addEventListener("click", () => $("workflow-modal")?.classList.add("hidden"));
    $("btn-wf-cancel")?.addEventListener("click", () => $("workflow-modal")?.classList.add("hidden"));
    $("btn-close-diff-review")?.addEventListener("click", closeDiffReviewModal);
    $("diff-review-modal")?.addEventListener("click", (ev) => {
      if (ev.target === $("diff-review-modal")) closeDiffReviewModal();
    });
    $("btn-diff-review-toggle-all")?.addEventListener("click", () => {
      const files = Array.from(document.querySelectorAll("#diff-review-body .dr-file"));
      if (!files.length) return;
      const anyExpanded = files.some((el) => !el.classList.contains("is-collapsed"));
      files.forEach((el) => el.classList.toggle("is-collapsed", anyExpanded));
    });
    $("btn-wf-add")?.addEventListener("click", () => wfRow());
    $("btn-wf-launch")?.addEventListener("click", launchWorkflow);
    $("btn-workflows")?.addEventListener("click", () => {
      const pop = $("workflow-list-pop");
      if (!pop) return;
      pop.classList.toggle("hidden");
      if (!pop.classList.contains("hidden")) { renderWorkflowList(); refreshWorkflowTemplates(); }
    });
    $("btn-wf-list-close")?.addEventListener("click", () => $("workflow-list-pop")?.classList.add("hidden"));
    $("wf-list-body")?.addEventListener("click", workflowListAction);
    $("wf-tpl-list")?.addEventListener("click", (ev) => { workflowListAction(ev); wfTemplateListAction(ev); });
    $("btn-wf-tpl-new")?.addEventListener("click", () => templateBarAction({ target: $("btn-wf-tpl-new") }));
    document.querySelector(".wf-tpl-bar")?.addEventListener("click", templateBarAction);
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
        $("mcp-new-stdio-fields")?.classList.remove("hidden");
        $("mcp-new-http-fields")?.classList.add("hidden");
        $("mcp-add-panel").classList.add("hidden");
        showToast(`Saved MCP server "${body.name}"`);
        Agy.refreshGoldenPrefillPanel?.();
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
        Agy.refreshGoldenPrefillPanel?.();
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

    document.querySelectorAll(".chip").forEach((chip) => chip.addEventListener("click", () => sendPrompt(chip.dataset.prompt)));
    const input = $("prompt-input");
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
          const reader = getActiveStreamReader();
          const lastMs = getLastSseByteMs();
          if (reader && lastMs && Date.now() - lastMs > 6000) {
            try { reader.cancel(); } catch {}
          }
        } else {
          const visCid = state.activeConvId;
          api(`/api/conversations/${visCid}/approvals`).then((d) => {
            if (state.activeConvId === visCid && d && d.running && !state.streaming) reconnectLiveTurn(visCid);
          }).catch(() => {});
        }
      }
    });

    $("btn-stop").addEventListener("click", () => { cancelActiveTurn(); });
    window.addEventListener("beforeunload", () => {
      try { if (state.user) saveBootCache(); } catch {}
      teardownApp();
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
    Agy.wireDesktopEngineEvents?.();
  }

  async function cancelActiveTurn() {
    settleActiveCancelledUi();
    const cid = state.activeConvId;
    if (cid) {
      await api(`/api/conversations/${cid}/cancel`, { method: "POST" }).catch(() => {});
      if (state.activeConvId === cid) {
        state.turnGen += 1;
        refreshLiveContext(true);
      }
    }
    if (state.abortController) state.abortController.abort();
    showToast("Generation cancelled");
  }

  async function bootApp() {
    showApp();
    updateNotifyButton();
    $("user-label").textContent = state.user || "admin";

    restoreBootCache();

    const bootSeq = getSelectConvSeq();
    const lastCid = getInitialConvId();
    const [cfgData, convsData, prefetchedConv] = await Promise.all([
      api("/api/config").catch(() => null),
      api("/api/conversations").catch(() => ({ conversations: [] })),
      lastCid ? api(`/api/conversations/${encodeURIComponent(lastCid)}?limit=25`).catch(() => null) : Promise.resolve(null),
      refreshSubagentsEnabled(),
    ]);

    applyConfigData(cfgData);
    refreshWorkflowTemplates();

    state.conversations = convsData?.conversations || [];
    renderConversations();

    if (getSelectConvSeq() === bootSeq) {
      if (prefetchedConv?.conversation) {
        await selectConversation(prefetchedConv.conversation.id, prefetchedConv);
      } else if (lastCid && state.conversations.some((c) => c.id === lastCid)) {
        await selectConversation(lastCid);
      } else if (state.conversations.length > 0) {
        await selectConversation(state.conversations[0].id);
      } else {
        clearActiveConversationState();
      }
    }

    if (cfgData?.needs_setup) {
      openSecurityModal("conn");
      showToast("Welcome! Configure your LLM endpoint to get started.", 5000);
    }

    refreshStatus();
    startAppPolls();
    refreshPushSubscriptionState();
    // v2.7.0: golden-prefill startup gate. When the built-in engine has slot
    // caching + golden prefill + blocking ON, kick the bake/restore pre-flight
    // immediately (banner + progress bar show while it runs) and keep the
    // sidebar panel + poller in sync so a stale prefix hash (MCP list / persona
    // / notes edit) surfaces as "Stale — re-bake" instead of silently
    // re-prefilling.
    //
    // v2.7.3: only kick the boot-time pre-flight when the engine is actually
    // healthy (loaded). With lazy_load:true the engine is NOT running at boot,
    // so the ensure endpoint would poll /slots for 90s and fail — showing a
    // premature "Waiting for llama-server…" banner before the user even sends.
    // The sendPrompt gate handles the lazy-load case: it calls ensure_loaded()
    // first, then the blocking golden gate runs with the engine confirmed up.
    Agy.refreshGoldenPrefillPanel?.();
    api("/api/llama-slots/status")
      .then((ls) => {
        state.llamaSlots = ls;
        Agy.refreshGoldenPrefillPanel?.();
        // Only pre-flight at boot if the engine is already running (not lazy).
        const engineHealthy = state.engineHealthy || false;
        if (ls?.enabled && ls.golden_prefill && ls.golden_blocking && !ls.golden_ready_this_run && engineHealthy) {
          Agy.runGoldenPrefillEnsure?.({ silent: true });
        }
      })
      .catch(() => {});
    setInterval(() => {
      if (state.streaming) return;
      api("/api/llama-slots/status")
        .then((ls) => { state.llamaSlots = ls; Agy.refreshGoldenPrefillPanel?.(); })
        .catch(() => {});
    }, 20000);
  }

  async function init() {
    wireEvents();
    try {
      const me = await api("/api/auth/me");
      if (me && me.authenticated === false) {
        showLogin();
        return;
      }
      state.user = me.username || me.user?.username || "admin";
      state.totpEnabled = Boolean(me.totp_enabled);
      state.geminiConfigured = Boolean(me.gemini_configured);
      await bootApp();
    } catch { showLogin(); }
  }

  Agy.cancelActiveTurn = cancelActiveTurn;
  Agy.bootApp = bootApp;
  init();
})();
