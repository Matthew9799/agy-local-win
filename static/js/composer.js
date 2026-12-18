/* Composer prompt dispatch, slash commands, inline terminal output & autocomplete */
(() => {
  "use strict";
  const Agy = window.Agy;
  const {
    state,
    $,
    api,
    escapeHtml,
    SLASH_COMMANDS,
    showToast,
    notifyTurnDone,
    scrollToBottom,
    renderMessages,
    renderMessageNode,
    finalizeAssistantRow,
    renderAttachments,
    renderQueueBanner,
    createNewConversation,
    getSelectedWorkspace,
    syncActiveConvSettings,
    refreshStatus,
    updateContextPillFromMessages,
    refreshLiveContext,
    setStreamingUi,
    consumeSseResponse,
    reconnectLiveTurn,
  } = Agy;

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
      const reachable = st.desktop_reachable != null ? Boolean(st.desktop_reachable) : Boolean(st.healthy);
      const lines = [
        `Provider:  ${st.provider_label || st.engine || ptype} (${reachable ? "ONLINE" : "OFFLINE"})`,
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
      appendTerminalOutput("/status", lines.join("\n"), reachable ? "online" : "offline");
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
      const thresh = Number(state.compactionThreshold || state.connection?.compaction_token_threshold || 96000);
      const lines = [
        `Usage:      ${bar}`,
        `Prompt:     ${used.toLocaleString()} / ${ctx.toLocaleString()} tokens`,
        `KV Cache:   ${cache}`,
        `Speed:      ${speed}`,
        `Messages:   ${state.messages.length} in current conversation`,
        `Compaction: auto at ${thresh.toLocaleString()} tokens`,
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
      Agy.selectDrawerTab?.("subagents");
      const runs = Agy.getOrchRunsCache?.() || [];
      if (runs.length) Agy.inspectSubagentRun?.(runs[0].id);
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
      return { rewrittenPrompt: `[AGY_COMPACT]\nSummarize our entire conversation so far into a concise, durable State Snapshot preserving all exact file paths, identifiers, decisions, errors, and open work.${note}`, forceCompact: true };
    }

    appendTerminalOutput(trimmed, `Unknown slash command: ${cmd}\nType /help to see all available commands.`, "unknown");
    return true;
  }

  async function sendPrompt(rawPrompt) {
    let prompt = rawPrompt.trim();
    if (!prompt && !state.attachments.length && !state.contextConversations.length) return;

    // v2.7.0: golden-prefill gate. When the built-in engine has slot caching +
    // golden prefill ON and the blocking toggle is ON, hold the first message
    // until the golden slot is baked/restored (banner + progress bar) so the
    // turn never races a cold KV slot. Non-blocking toggles skip this.
    const ls = state.llamaSlots || {};
    if (ls.enabled && ls.golden_prefill && ls.golden_blocking && !ls.golden_ready_this_run && !state.goldenPrefillBusy) {
      const res = await Agy.runGoldenPrefillEnsure?.({ label: "Preparing cached system prompt…" });
      // Even on failure we proceed: the backend degrades to a normal prefill.
      void res;
    }

    let forceCompact = false;
    if (prompt) {
      const slashRes = await handleSlashCommand(prompt);
      if (slashRes === true) return;
      if (slashRes && typeof slashRes === "object") {
        if (slashRes.rewrittenPrompt) prompt = slashRes.rewrittenPrompt;
        if (slashRes.forceCompact) forceCompact = true;
      }
    }
    if (prompt.startsWith("[AGY_COMPACT]")) {
      prompt = prompt.slice("[AGY_COMPACT]".length).replace(/^\n+/, "");
    }

    const contextConvIds = state.contextConversations.map((c) => c.id);
    if (state.attachments.length) {
      const blocks = state.attachments.map((a) =>
        (a.text && a.text.trim())
          ? `[Attached file: ${a.name} (${a.path})]\n\`\`\`\n${a.text}\n\`\`\``
          : `[Attached binary file: ${a.name} saved at ${a.path}]`
      );
      prompt = (prompt ? prompt + "\n\n" : "") + blocks.join("\n\n");
      state.attachments = [];
    }
    if (contextConvIds.length) {
      state.contextConversations = [];
      if (!prompt) prompt = "Continue from the referenced conversation context.";
    }
    renderAttachments();

    if (!state.activeConvId) await createNewConversation();
    const cid = state.activeConvId;

    if (state.streaming) {
      try {
        const res = await api(`/api/conversations/${cid}/chat`, {
          method: "POST",
          body: JSON.stringify({ prompt, force_compact: forceCompact, context_conversation_ids: contextConvIds }),
        });
        if (res && res.queued) {
          state.queue = res.queue || [];
          if (res.gen != null) state.turnGen = Number(res.gen);
          renderQueueBanner();
          showToast("Follow-up queued");
        }
      } catch (e) {
        showToast(`Steer/queue failed: ${e.message}`, 4500);
      }
      return;
    }

    const userMsg = { id: "u-tmp", role: "user", content: prompt };
    const asstMsg = { id: "a-tmp", role: "assistant", content: "", thoughts: "", tools: [], segments: [], usage: {}, status: "streaming" };
    state.autoScroll = true;
    state.messages.push(userMsg, asstMsg);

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
        body: JSON.stringify({ prompt, force_compact: forceCompact, context_conversation_ids: contextConvIds }),
        signal: ac.signal,
      });
      if (res.status === 401) { Agy.showLogin(); return; }
      if (!res.ok || !res.body) throw new Error(`HTTP ${res.status}`);

      let term = null;
      let streamErr = null;
      try {
        term = await consumeSseResponse(res, cid, asstMsg, userMsg, asstRow);
      } catch (e) {
        if (e.name === "AbortError") throw e;
        streamErr = e;
      }

      if (!term && state.activeConvId === cid && !ac.signal.aborted) {
        for (let attempt = 1; attempt <= 3 && !term && !ac.signal.aborted; attempt++) {
          $("stream-banner-text").textContent = `Connection dropped — reconnecting (${attempt}/3)…`;
          await new Promise((r) => setTimeout(r, 900 * attempt));
          if (state.activeConvId !== cid || ac.signal.aborted) break;
          try {
            asstMsg.content = ""; asstMsg.thoughts = ""; asstMsg.tools = []; asstMsg.segments = [];
            const freshRow = renderMessageNode(asstMsg, state.messages.length - 1);
            if (asstRow && asstRow.isConnected) {
              asstRow.replaceWith(freshRow);
            } else if (state.activeConvId === cid) {
              $("empty-state")?.classList.add("hidden");
              $("messages")?.appendChild(freshRow);
            }
            asstRow = freshRow;
            asstRow.dataset.replaced = "1";
            const r2 = await fetch(`/api/conversations/${cid}/stream?gen=${encodeURIComponent(state.turnGen)}`, { credentials: "same-origin", signal: ac.signal });
            if (r2.status === 401) { Agy.showLogin(); return; }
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

  Object.assign(Agy, {
    appendTerminalOutput,
    hideSlashPopover,
    renderSlashPopover,
    handleSlashCommand,
    sendPrompt,
  });
})();
