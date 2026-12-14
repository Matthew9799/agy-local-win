/* Message list rendering, steps placement, pagination & auto-scroll state */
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
    renderMarkdown,
    enhanceRenderedMarkdown,
    parseUserMessageAttachments,
    getUploadBadgeInfo,
    openUploadViewer,
    isSubagentTool,
    buildSubagentGroupHtml,
    buildSubagentsProgressPanelHtml,
    buildToolCardHtml,
    buildStepsCardHtml,
    buildFileChangesCardEl,
    buildSharedFilesCardEl,
  } = Agy;

  function renderMessageNode(m, index) {
    const row = document.createElement("div");
    row.className = `msg-row ${m.role}`;
    row.dataset.msgId = m.id || "";

    if (m.role === "user") {
      const parsed = parseUserMessageAttachments(m.content);
      const cardsHtml = parsed.files.length
        ? `<div class="user-upload-cards">${parsed.files.map((f, fIdx) => {
            const info = getUploadBadgeInfo(f.name);
            const badgeHtml = info.isImage && f.url
              ? `<img class="upload-card-thumb" src="${escapeHtml(f.url)}" alt="" />`
              : `<span class="upload-badge ${info.cls}">${escapeHtml(info.label)}</span>`;
            return `<button type="button" class="chat-upload-card" data-upload-idx="${fIdx}" title="View ${escapeHtml(f.name)}">${badgeHtml}<span class="upload-card-name">${escapeHtml(f.name)}</span></button>`;
          }).join("")}</div>`
        : "";
      const bubbleHtml = parsed.cleanText ? `<div class="msg-bubble user">${escapeHtml(parsed.cleanText)}</div>` : "";
      row.innerHTML = `${cardsHtml}${bubbleHtml}<div class="msg-actions"><button type="button" class="btn btn-ghost btn-xs act-fork">⑂ Edit &amp; Fork</button></div>`;
      row.querySelectorAll(".chat-upload-card").forEach((btn) => {
        btn.addEventListener("click", () => {
          const f = parsed.files[Number(btn.dataset.uploadIdx)];
          if (f) openUploadViewer(f);
        });
      });
      row.querySelector(".act-fork").addEventListener("click", async () => {
        if (state.streaming || !state.activeConvId) return;
        const data = await api(`/api/conversations/${state.activeConvId}/fork`, { method: "POST", body: JSON.stringify({ up_to_message_id: m.id }) });
        state.conversations.unshift(data.conversation);
        await Agy.selectConversation(data.conversation.id);
        $("prompt-input").value = parsed.cleanText || m.content;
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
    let latestFileChanges = null;
    let latestSharedFiles = null;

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
        if (seg.type === "file_changes" && Array.isArray(seg.files) && seg.files.length) {
          latestFileChanges = seg;
          continue;
        }
        if (seg.type === "shared_files" && Array.isArray(seg.files) && seg.files.length) {
          latestSharedFiles = seg.files;
          continue;
        }
        if (seg.type === "tools" && Array.isArray(seg.tools)) {
          for (const t of seg.tools) {
            if (!t) continue;
            if (String(t.name || "").toLowerCase() === "update_steps") continue;
            if (isSubagentTool(t)) {
              pendingSubs.push(t);
              continue;
            }
            flushSubGroup();
            toolCount += 1;
            if (t.status === "running") anyActive = true;
            const tmp = document.createElement("div");
            tmp.innerHTML = buildToolCardHtml(t, m.id || "").trim();
            if (tmp.firstElementChild) actList.appendChild(tmp.firstElementChild);
          }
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
            ? `${iconSvg("file-edit", "agy-ic-sm")} File Save: <code class="mono">${escapeHtml(seg.name || "edit")}</code>${targetPath ? ` · <code class="mono">${escapeHtml(targetPath)}</code>` : ""}`
            : `${iconSvg("lock", "agy-ic-sm")} Tool Approval: <code class="mono">${escapeHtml(seg.name || "tool")}</code>`;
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

    // Steps card sits ABOVE actList & timeline for immediate plan visibility.
    if (latestSteps && latestSteps.length) {
      const stTmp = document.createElement("div");
      stTmp.innerHTML = buildStepsCardHtml(latestSteps, {
        isLive: m.status === "streaming",
        finalStatus: m.status || "done",
      }).trim();
      if (stTmp.firstElementChild) wrap.appendChild(stTmp.firstElementChild);
    }

    // Dedicated slim-line subagents progress panel sits directly under the Plan table.
    const allSubTools = (m.tools || []).filter((t) => isSubagentTool(t));
    if (allSubTools.length) {
      const subTmp = document.createElement("div");
      subTmp.innerHTML = buildSubagentsProgressPanelHtml(allSubTools).trim();
      if (subTmp.firstElementChild) wrap.appendChild(subTmp.firstElementChild);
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

    if (m.status !== "streaming" && latestFileChanges && Array.isArray(latestFileChanges.files) && latestFileChanges.files.length) {
      wrap.appendChild(buildFileChangesCardEl(latestFileChanges, { cid: state.activeConvId, msgId: m.id || "" }));
    }

    if (latestSharedFiles && latestSharedFiles.length) {
      wrap.appendChild(buildSharedFilesCardEl(latestSharedFiles));
    }

    if (m.status !== "streaming") {
      wrap.appendChild(buildAssistantFooter(m, index));
    }

    row.appendChild(wrap);
    return row;
  }

  function buildAssistantFooter(m, index) {
    const footer = document.createElement("div");
    footer.className = "msg-footer";
    const isLast = index === state.messages.length - 1;
    const isErr = m.status === "error";
    footer.innerHTML = `
      <div class="msg-actions">
        <button type="button" class="btn btn-ghost btn-xs act-copy">Copy MD</button>
        <button type="button" class="btn btn-ghost btn-xs act-artifact">${iconSvg("star", "agy-ic-xs")}Save Artifact</button>
        ${isLast ? `<button type="button" class="btn btn-ghost btn-xs act-regen">${isErr ? "↻ Retry" : "↻ Regenerate"}</button>` : ""}
      </div>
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
      Agy.loadArtifacts?.();
    });
    const regenBtn = footer.querySelector(".act-regen");
    if (regenBtn) {
      regenBtn.addEventListener("click", async () => {
        if (state.streaming || !state.activeConvId) return;
        const res = await api(`/api/conversations/${state.activeConvId}/regenerate`, { method: "POST" });
        state.messages = res.messages || [];
        renderMessages();
        await Agy.sendPrompt?.(res.prompt);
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

    wrap.querySelectorAll(".md-body").forEach((el) => {
      if (!el.dataset.enhanced) {
        enhanceRenderedMarkdown(el);
        el.dataset.enhanced = "1";
      }
    });

    const tl = wrap.querySelector(".msg-timeline");
    if (tl && !tl.children.length && !m.content && (!m.tools || !m.tools.length)) {
      const mdDiv = document.createElement("div");
      mdDiv.className = "md-body";
      mdDiv.innerHTML = renderMarkdown("_(empty response)_");
      tl.appendChild(mdDiv);
    }

    const box = $("messages");
    box?.querySelectorAll(".msg-row.assistant .act-regen").forEach((b) => {
      if (!row.contains(b)) b.remove();
    });

    wrap.querySelector(".msg-footer")?.remove();
    wrap.appendChild(buildAssistantFooter(m, index));

    if (m.status !== "streaming") {
      const fcSeg = [...(m.segments || [])].reverse().find((s) => s.type === "file_changes" && Array.isArray(s.files) && s.files.length);
      if (fcSeg) mountFileChangesCard(wrap, fcSeg, state.activeConvId, m.id || "");
    }
  }

  function mountFileChangesCard(wrap, fcSeg, cid, msgId) {
    if (!wrap) return null;
    const old = wrap.querySelector(":scope > .fc-card");
    if (!fcSeg || !Array.isArray(fcSeg.files) || !fcSeg.files.length) {
      if (old) old.remove();
      return null;
    }
    const fresh = buildFileChangesCardEl(fcSeg, { cid: cid || state.activeConvId, msgId: msgId || "" });
    if (old && old.classList.contains("is-collapsed")) fresh.classList.add("is-collapsed");
    if (old) old.replaceWith(fresh);
    else {
      const anchor = wrap.querySelector(":scope > .shared-files-tray") || wrap.querySelector(":scope > .msg-footer");
      if (anchor) wrap.insertBefore(fresh, anchor);
      else wrap.appendChild(fresh);
    }
    return fresh;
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

  let _programmaticScrollUntil = 0;
  let _userScrolledUp = false;
  let _lastSseByteMs = 0;
  let _activeStreamReader = null;

  function updateJumpButton() {
    const box = $("messages");
    const btn = $("btn-jump-bottom");
    if (!box || !btn) return;
    const hasOverflow = box.scrollHeight > box.clientHeight + 40;
    const hide = !hasOverflow || state.autoScroll || isNearBottom(box, 60);
    btn.classList.toggle("hidden", hide);
  }

  let _scrollRaf = null;
  function scrollToBottom(force = false) {
    const box = $("messages");
    if (!box) return;
    if (force) {
      _userScrolledUp = false;
      state.autoScroll = true;
      _programmaticScrollUntil = Date.now() + 250;
      box.scrollTop = box.scrollHeight;
      updateJumpButton();
    }
    if (!state.autoScroll) {
      updateJumpButton();
      return;
    }
    if (_scrollRaf) return;
    _scrollRaf = requestAnimationFrame(() => {
      _scrollRaf = null;
      if (state.autoScroll && box) {
        _programmaticScrollUntil = Date.now() + 200;
        box.scrollTop = box.scrollHeight;
      }
      updateJumpButton();
    });
  }

  Object.assign(Agy, {
    INITIAL_RENDER_WINDOW,
    renderMessageNode,
    buildAssistantFooter,
    mountFileChangesCard,
    finalizeAssistantRow,
    renderMessages,
    isNearBottom,
    updateJumpButton,
    scrollToBottom,
    getProgrammaticScrollUntil: () => _programmaticScrollUntil,
    setProgrammaticScrollUntil: (v) => { _programmaticScrollUntil = v; },
    getUserScrolledUp: () => _userScrolledUp,
    setUserScrolledUp: (v) => { _userScrolledUp = v; },
    getLastSseByteMs: () => _lastSseByteMs,
    setLastSseByteMs: (v) => { _lastSseByteMs = v; },
    getActiveStreamReader: () => _activeStreamReader,
    setActiveStreamReader: (r) => { _activeStreamReader = r; },
  });
})();
