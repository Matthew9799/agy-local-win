/* Tool activity summaries, file icons, subagent cards, plan steps & diff review modal */
(() => {
  "use strict";
  const Agy = window.Agy;
  const {
    state,
    $,
    iconSvg,
    escapeHtml,
    renderMarkdown,
    stripMarkdownPreview,
    shortBaseName,
    formatCompactToks,
  } = Agy;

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

  function buildSubagentCardHtml(t, msgId = "", standalone = true) {
    const a = t.args || {};
    const roleRaw = String(a.Role || a.role || a.TypeName || "worker");
    const roleLower = roleRaw.toLowerCase();
    const typeName = String(
      a.TypeName ||
      a.role ||
      (roleLower.includes("research") ? "researcher"
        : (roleLower.includes("implement") || roleLower.includes("code") || roleLower.includes("edit")) ? "implementer"
        : (roleLower.includes("review") || roleLower.includes("audit") || roleLower.includes("verify")) ? "reviewer"
        : (roleLower.includes("plan") || roleLower.includes("architect")) ? "planner"
        : "worker")
    ).toLowerCase();
    const roleTitle = a.Role || a.title || (typeName.charAt(0).toUpperCase() + typeName.slice(1));
    const promptTxt = a.Prompt || a.prompt || "";
    const inspectId = t.subagent_run_id || t.id;
    const status = t.status || "done";
    const statusIcon = status === "done" ? "✓" : status === "error" ? "!" : status === "cancelled" ? "–" : "";
    const liveSub = status === "running"
      ? (t.stage || stripMarkdownPreview(promptTxt || "Working…", 90))
      : stripMarkdownPreview(promptTxt || t.result || "", 90);
    const metaItems = [];
    if (t.duration_s) metaItems.push(`${Math.max(1, Math.round(t.duration_s))}s`);
    if (t.tokens) metaItems.push(formatCompactToks(t.tokens));
    const metaHtml = metaItems.length ? `<span class="agent-card-meta">${escapeHtml(metaItems.join(" · "))}</span>` : "";
    const promptHtml = promptTxt
      ? `<div class="agent-task-callout"><div class="agent-task-label">Delegated Task</div>${escapeHtml(promptTxt)}</div>`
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
          <span class="agent-role-pill ${roleClass(roleRaw)}">${escapeHtml(typeName)}</span>
          <span class="agent-card-main">
            <span class="agent-card-name">${escapeHtml(roleTitle)}</span>
            <span class="agent-card-sub${status === "running" ? " live" : ""}">${escapeHtml(liveSub)}</span>
          </span>
          <span class="agent-card-right">
            ${metaHtml}
            <button type="button" class="agent-inspect-btn" data-sub-inspect="${escapeHtml(inspectId)}" title="Open in Agent Inspector">Inspect</button>
            <span class="agent-chevron">›</span>
          </span>
        </summary>
        <div class="agent-card-body">
          ${promptHtml}
          ${reportHtml}
          <div class="agent-card-footer">
            ${copyBtn}
            <button type="button" class="btn btn-ghost btn-xs" data-sub-inspect="${escapeHtml(inspectId)}">Open in Inspector ↗</button>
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

  /**
   * Dedicated slim-line subagent progress panel rendered directly underneath
   * the Plan steps table (.agy-steps-card) so each delegated subagent's live
   * stage, elapsed time, tokens, and controls stay visible at a glance.
   */
  function buildSubagentsProgressPanelHtml(subTools, runsById = null) {
    if (!Array.isArray(subTools) || !subTools.length) return "";
    const lookup = runsById instanceof Map
      ? runsById
      : new Map((Agy.getOrchRunsCache?.() || []).map((r) => [r.id, r]));

    const items = subTools.map((t) => {
      const a = t.args || {};
      const runId = t.subagent_run_id || t.id || "";
      const liveRun = lookup.get(runId) || null;
      const status = (liveRun && liveRun.status) || t.status || "done";
      const roleRaw = String((liveRun && liveRun.role) || a.Role || a.role || a.TypeName || "worker");
      const roleLower = roleRaw.toLowerCase();
      const pillLabel = String(
        a.TypeName ||
        a.role ||
        (roleLower.includes("research") ? "researcher"
          : (roleLower.includes("implement") || roleLower.includes("code") || roleLower.includes("edit")) ? "implementer"
          : (roleLower.includes("review") || roleLower.includes("audit") || roleLower.includes("verify")) ? "reviewer"
          : (roleLower.includes("plan") || roleLower.includes("architect")) ? "planner"
          : "worker")
      ).toLowerCase();
      const title = String((liveRun && liveRun.title) || a.Role || a.title || "Subagent");
      const rawStage = (liveRun && liveRun.stage) || t.stage || "";
      let stageText = "";
      if (status === "queued") {
        stageText = rawStage || "Waiting for worker slot…";
      } else if (status === "running") {
        stageText = (rawStage && rawStage !== "running")
          ? rawStage
          : stripMarkdownPreview(a.Prompt || a.prompt || "Working…", 72);
      } else if (status === "done") {
        stageText = stripMarkdownPreview((liveRun && liveRun.result) || t.result || "Completed", 72);
      } else if (status === "error") {
        stageText = stripMarkdownPreview((liveRun && liveRun.error) || t.error || "Failed", 72);
      } else if (status === "cancelled") {
        stageText = "Cancelled";
      }
      const tokens = Number((liveRun && liveRun.tokens) || t.tokens || 0);
      const createdAt = Number((liveRun && liveRun.created_at) || 0);
      const finishedAt = Number((liveRun && liveRun.finished_at) || 0);
      const durationS = Number(t.duration_s || (createdAt && finishedAt ? Math.max(0, finishedAt - createdAt) : 0));
      return { runId, status, roleRaw, pillLabel, title, stageText, tokens, createdAt, finishedAt, durationS };
    });

    const total = items.length;
    const activeCount = items.filter((i) => i.status === "running" || i.status === "queued").length;
    const doneCount = items.filter((i) => i.status === "done").length;
    const failedCount = items.filter((i) => i.status === "error" || i.status === "cancelled").length;
    const pct = total ? Math.round(((doneCount + failedCount) / total) * 100) : 0;
    const summaryLabel = activeCount > 0
      ? `${activeCount} active · ${doneCount}/${total} done`
      : `${doneCount}/${total} done`;

    const rowsHtml = items.map((item) => {
      const isActive = item.status === "running" || item.status === "queued";
      const dotIcon = item.status === "done" ? "✓" : item.status === "error" ? "!" : item.status === "cancelled" ? "–" : "";
      const timeHtml = isActive && item.createdAt
        ? `<span class="orch-elapsed" data-elapsed-start="${escapeHtml(String(item.createdAt))}">${escapeHtml(Agy.formatElapsed?.(item.createdAt, null) || "0s")}</span>`
        : (item.durationS ? `<span>${Math.max(1, Math.round(item.durationS))}s</span>` : "");
      const tokHtml = item.tokens ? `<span>${escapeHtml(formatCompactToks(item.tokens))}</span>` : "";
      const metaInner = [timeHtml, tokHtml].filter(Boolean).join(`<span class="agy-subagent-sep">·</span>`);
      const stopBtn = isActive
        ? `<button type="button" class="btn btn-ghost btn-xs agy-subagent-stop-btn" data-sub-stop="${escapeHtml(item.runId)}" title="Stop subagent">Stop</button>`
        : "";
      return `
        <div class="agy-subagent-line is-${escapeHtml(item.status)}" data-sub-line="${escapeHtml(item.runId)}" role="listitem">
          <span class="agent-state-dot ${escapeHtml(item.status)}">${dotIcon}</span>
          <span class="agent-role-pill ${roleClass(item.roleRaw)}">${escapeHtml(item.pillLabel)}</span>
          <span class="agy-subagent-title" title="${escapeHtml(item.title)}">${escapeHtml(item.title)}</span>
          <span class="agy-subagent-stage${isActive ? " is-live" : ""}" title="${escapeHtml(item.stageText)}">${escapeHtml(item.stageText)}</span>
          ${metaInner ? `<span class="agy-subagent-meta">${metaInner}</span>` : ""}
          <span class="agy-subagent-actions">
            ${stopBtn}
            <button type="button" class="agent-inspect-btn agy-subagent-inspect-btn" data-sub-inspect="${escapeHtml(item.runId)}" title="Inspect subagent">Inspect</button>
          </span>
        </div>
      `;
    }).join("");

    const barCls = activeCount === 0 && failedCount === 0 ? " is-complete" : "";
    return `
      <div class="agy-subagents-panel${activeCount > 0 ? " is-live" : ""}" role="list" aria-label="Subagent progress">
        <div class="agy-subagents-header">
          <span class="agy-subagents-heading">${iconSvg("git-branch", "agy-ic-xs")} Subagents</span>
          <span class="agy-subagents-count">${escapeHtml(summaryLabel)}</span>
        </div>
        <div class="agy-subagents-bar" aria-hidden="true"><div class="agy-subagents-bar-fill${barCls}" style="width:${activeCount > 0 ? Math.max(10, pct) : pct}%"></div></div>
        <div class="agy-subagents-rows">${rowsHtml}</div>
      </div>
    `;
  }

  function fileIconForPath(p) {
    const raw = String(p || "").trim();
    const base = raw.split("/").pop().toLowerCase();
    const ext = base.includes(".") ? base.split(".").pop() : "";
    const wrap = (cls, svgInner) =>
      `<svg class="ft-ic ${cls}" viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">${svgInner}</svg>`;

    if (base === "dockerfile" || base.startsWith("dockerfile.") || base === ".dockerignore" || base.startsWith("docker-compose")) {
      return wrap("ft-docker", '<rect x="2" y="6.5" width="3" height="2.6" rx="0.5" fill="#38BDF8"/><rect x="5.6" y="6.5" width="3" height="2.6" rx="0.5" fill="#38BDF8"/><rect x="9.2" y="6.5" width="3" height="2.6" rx="0.5" fill="#38BDF8"/><rect x="5.6" y="3.3" width="3" height="2.6" rx="0.5" fill="#0EA5E9"/><path d="M1.5 10.2h12.2c-.6 2.3-2.5 3.6-5.7 3.6-3.5 0-5.9-1.3-6.5-3.6Z" fill="#0284C7"/>');
    }
    if (ext === "py" || ext === "pyi" || ext === "pyx" || ext === "ipynb") {
      return wrap("ft-py", '<path d="M7.9 1.5c-2.5 0-2.4 1.1-2.4 1.1v1.2h2.5v.4H4.5S2.8 4 2.8 6.6c0 2.5 1.5 2.4 1.5 2.4h.9V7.8s-.1-1.5 1.4-1.5h2.4s1.4 0 1.4-1.3V2.8s.2-1.3-2.5-1.3Zm-1.3.8a.45.45 0 1 1 0 .9.45.45 0 0 1 0-.9Z" fill="#38BDF8"/><path d="M8.1 14.5c2.5 0 2.4-1.1 2.4-1.1v-1.2H8v-.4h3.5s1.7.2 1.7-2.4c0-2.5-1.5-2.4-1.5-2.4h-.9v1.2s.1 1.5-1.4 1.5H7s-1.4 0-1.4 1.3v2.2s-.2 1.3 2.5 1.3Zm1.3-.8a.45.45 0 1 1 0-.9.45.45 0 0 1 0 .9Z" fill="#2DD4BF"/>');
    }
    if (ext === "html" || ext === "htm" || ext === "xhtml" || ext === "xml") {
      return wrap("ft-html", '<path d="M5.4 4.4 2.2 8l3.2 3.6M10.6 4.4 13.8 8l-3.2 3.6M9.1 3.4 6.9 12.6" stroke="#F97316" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" fill="none"/>');
    }
    if (ext === "css" || ext === "scss" || ext === "sass" || ext === "less") {
      return wrap("ft-css", '<path d="M5.8 3.2C4.5 3.2 4.2 4 4.2 5v1.6c0 .8-.5 1.4-1.2 1.4.7 0 1.2.6 1.2 1.4V11c0 1 .3 1.8 1.6 1.8M10.2 3.2c1.3 0 1.6.8 1.6 1.8v1.6c0 .8.5 1.4 1.2 1.4-.7 0-1.2.6-1.2 1.4V11c0 1-.3 1.8-1.6 1.8" stroke="#38BDF8" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" fill="none"/>');
    }
    if (ext === "js" || ext === "mjs" || ext === "cjs" || ext === "jsx") {
      return wrap("ft-js", '<rect x="1.5" y="1.5" width="13" height="13" rx="2.5" fill="#FACC15"/><text x="8" y="11.3" text-anchor="middle" font-size="7.6" font-weight="800" font-family="system-ui,sans-serif" fill="#18181B">JS</text>');
    }
    if (ext === "ts" || ext === "tsx") {
      return wrap("ft-ts", '<rect x="1.5" y="1.5" width="13" height="13" rx="2.5" fill="#3B82F6"/><text x="8" y="11.3" text-anchor="middle" font-size="7.6" font-weight="800" font-family="system-ui,sans-serif" fill="#FFFFFF">TS</text>');
    }
    if (ext === "json" || ext === "jsonc" || ext === "jsonl") {
      return wrap("ft-json", '<path d="M5.8 3.2C4.5 3.2 4.2 4 4.2 5v1.6c0 .8-.5 1.4-1.2 1.4.7 0 1.2.6 1.2 1.4V11c0 1 .3 1.8 1.6 1.8M10.2 3.2c1.3 0 1.6.8 1.6 1.8v1.6c0 .8.5 1.4 1.2 1.4-.7 0-1.2.6-1.2 1.4V11c0 1-.3 1.8-1.6 1.8" stroke="#FBBF24" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" fill="none"/>');
    }
    if (ext === "sh" || ext === "bash" || ext === "zsh" || ext === "fish" || ext === "ps1") {
      return wrap("ft-sh", '<path d="M3 5l3.5 3L3 11M8.2 11.5h4.8" stroke="#34D399" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" fill="none"/>');
    }
    if (ext === "yml" || ext === "yaml" || ext === "toml" || ext === "ini" || ext === "cfg" || ext === "conf" || ext === "env" || base.startsWith(".env")) {
      return wrap("ft-cfg", '<circle cx="8" cy="8" r="2.5" stroke="#A78BFA" stroke-width="1.5" fill="none"/><path d="M8 2v2M8 12v2M2 8h2M12 8h2M3.8 3.8l1.4 1.4M10.8 10.8l1.4 1.4M12.2 3.8l-1.4 1.4M5.2 10.8l-1.4 1.4" stroke="#A78BFA" stroke-width="1.4" stroke-linecap="round"/>');
    }
    if (ext === "md" || ext === "mdx" || ext === "rst" || ext === "txt" || ext === "log") {
      return wrap("ft-md", '<rect x="2.2" y="2" width="11.6" height="12" rx="2" stroke="#94A3B8" stroke-width="1.4" fill="none"/><path d="M4.8 5.6h6.4M4.8 8.2h6.4M4.8 10.8h4.2" stroke="#94A3B8" stroke-width="1.3" stroke-linecap="round"/>');
    }
    if (ext === "sql" || ext === "db" || ext === "sqlite" || ext === "sqlite3") {
      return wrap("ft-sql", '<ellipse cx="8" cy="4.2" rx="4.8" ry="1.8" stroke="#22D3EE" stroke-width="1.4" fill="none"/><path d="M3.2 4.2v7.6c0 1 2.1 1.8 4.8 1.8s4.8-.8 4.8-1.8V4.2M3.2 8c0 1 2.1 1.8 4.8 1.8s4.8-.8 4.8-1.8" stroke="#22D3EE" stroke-width="1.4" fill="none"/>');
    }
    if (["png", "jpg", "jpeg", "webp", "gif", "svg", "ico", "bmp"].includes(ext)) {
      return wrap("ft-img", '<rect x="2" y="2.5" width="12" height="11" rx="2" stroke="#F472B6" stroke-width="1.4" fill="none"/><circle cx="5.6" cy="5.8" r="1.2" fill="#F472B6"/><path d="M2.6 11.4 6 8.2l2.6 2.4 2-1.8 2.8 2.6" stroke="#F472B6" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>');
    }
    if (base === "makefile" || base === "cmakelists.txt" || base === "cargo.toml" || base === "cargo.lock" || base === "package.json" || base === "package-lock.json") {
      return iconSvg("package", "agy-ic-xs agy-ic-amber");
    }
    if (["go", "rs", "c", "cpp", "cc", "h", "hpp", "java", "kt", "rb", "php", "swift"].includes(ext)) {
      const col = ext === "rs" ? "#FB923C" : ext === "go" ? "#38BDF8" : ext === "rb" ? "#F87171" : "#818CF8";
      return wrap("ft-code", `<path d="M5.4 4.4 2.2 8l3.2 3.6M10.6 4.4 13.8 8l-3.2 3.6" stroke="${col}" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" fill="none"/>`);
    }
    return wrap("ft-default", '<path d="M4 2h5.2L12.5 5.3V14H4V2Z" stroke="#9CA3AF" stroke-width="1.3" stroke-linejoin="round" fill="none"/><path d="M9 2v3.5h3.5" stroke="#9CA3AF" stroke-width="1.2" fill="none"/>');
  }

  function buildStepsCardHtml(steps, opts = {}) {
    if (!Array.isArray(steps) || !steps.length) return "";
    const isLive = opts.isLive !== false;
    const finalStatus = String(opts.finalStatus || "done").toLowerCase();
    let anyCancelled = finalStatus === "cancelled";
    let doneCount = 0;
    const rows = steps.map((s) => {
      let st = String(s.status || "pending").toLowerCase();
      if (!isLive && st === "in_progress") {
        st = finalStatus === "cancelled" ? "cancelled" : (finalStatus === "error" ? "failed" : "done");
      }
      if (st === "done") doneCount += 1;
      if (st === "cancelled") anyCancelled = true;
      const title = escapeHtml(String(s.title || ""));
      let icon = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/></svg>`;
      if (st === "in_progress") {
        icon = `<span class="agy-step-dots" aria-label="In progress"><span></span><span></span><span></span><span></span></span>`;
      } else if (st === "done") {
        icon = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/><path d="M5.2 8.2L7.1 10.1L10.9 6.2" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>`;
      } else if (st === "failed") {
        icon = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/><path d="M5.8 5.8L10.2 10.2M10.2 5.8L5.8 10.2" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>`;
      } else if (st === "cancelled") {
        icon = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/><path d="M4.5 4.5L11.5 11.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>`;
      } else if (st === "skipped") {
        icon = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/><path d="M5.5 8H10.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>`;
      }
      return `<div class="agy-steps-row is-${escapeHtml(st)}"><span class="agy-steps-icon">${icon}</span><span class="agy-steps-title" title="${title}">${title}</span></div>`;
    }).join("");
    const pct = Math.round((doneCount / steps.length) * 100);
    const header = `<div class="agy-steps-header"><span class="agy-steps-heading">Plan</span><span class="agy-steps-count">${doneCount}/${steps.length}</span></div><div class="agy-steps-bar" aria-hidden="true"><div class="agy-steps-bar-fill" style="width:${pct}%"></div></div>`;
    const cancelBar = (!isLive && anyCancelled)
      ? `<div class="agy-steps-cancelled">${iconSvg("slash", "agy-ic-xs")}<span>Cancelled</span></div>`
      : "";
    return `<div class="agy-steps-card${(!isLive && anyCancelled) ? " is-cancelled" : ""}" role="list" aria-label="Plan progress">${header}${rows}${cancelBar}</div>`;
  }

  function settleActiveCancelledUi() {
    const asstMsg = [...state.messages].reverse().find((m) => m.role === "assistant");
    const box = $("messages");
    const rows = box ? box.querySelectorAll(".msg-row.assistant") : [];
    const lastRow = rows.length ? rows[rows.length - 1] : null;
    const wrapEl = lastRow && lastRow.querySelector(".msg-assistant");
    if (asstMsg) {
      asstMsg.status = "cancelled";
      if (Array.isArray(asstMsg.tools)) {
        asstMsg.tools.forEach((t) => { if (t.status === "running") t.status = "cancelled"; });
      }
      const stepSeg = Array.isArray(asstMsg.segments) && asstMsg.segments.find((s) => s.type === "steps");
      if (stepSeg && Array.isArray(stepSeg.steps)) {
        stepSeg.steps = stepSeg.steps.map((s) => (
          s.status === "in_progress" ? { ...s, status: "cancelled" } : s
        ));
        if (wrapEl) {
          Agy.patchLiveStepsCard?.(wrapEl, stepSeg.steps, { isLive: false, finalStatus: "cancelled" });
        }
      }
    }
    if (wrapEl) {
      wrapEl.querySelectorAll(".agy-activity.is-live").forEach((el) => {
        el.classList.remove("is-live");
        const titleEl = el.querySelector(":scope > summary .agy-activity-title");
        if (titleEl && titleEl.textContent === "Working") titleEl.textContent = "Cancelled";
      });
      wrapEl.querySelectorAll(".agy-working-line, .agent-state-dot.running").forEach((el) => el.remove());
      const tl = wrapEl.querySelector(".msg-timeline");
      if (tl && !tl.querySelector(".agy-cancelled-note")) {
        const note = document.createElement("div");
        note.className = "agy-cancelled-note";
        note.innerHTML = `${iconSvg("slash", "agy-ic-xs")}<span>Generation cancelled</span>`;
        tl.appendChild(note);
      }
      if (lastRow && asstMsg) {
        Agy.finalizeAssistantRow?.(lastRow, asstMsg, state.messages.length - 1);
      }
    }
  }

  const SHELL_FILE_EXT_RE = /(?:^|[\s"'`=])([^\s"'`;|&<>]+\.(?:rs|py|pyi|js|mjs|cjs|jsx|ts|tsx|html|htm|xml|css|scss|less|json|jsonc|jsonl|ya?ml|toml|ini|cfg|conf|env|sh|bash|zsh|fish|ps1|md|txt|log|sql|sqlite3?|db|go|c|cpp|cc|h|hpp|java|kt|rb|php|swift|png|jpe?g|webp|gif|svg))(?=$|[\s"'`:;|&,])/i;
  const SHELL_SPECIAL_FILE_RE = /(?:^|[\s"'`=/])(Dockerfile(?:\.[^\s"'`]+)?|docker-compose(?:\.ya?ml)?|Cargo\.(?:toml|lock)|package(?:-lock)?\.json|Makefile|\.gitignore)(?=$|[\s"'`:;|&,])/i;

  function extractFileRefFromCommand(cmd) {
    const s = String(cmd || "");
    const sp = s.match(SHELL_SPECIAL_FILE_RE);
    if (sp && sp[1]) return sp[1];
    const m = s.match(SHELL_FILE_EXT_RE);
    if (m && m[1] && !/^https?:\/\//i.test(m[1]) && !m[1].startsWith("-")) {
      return m[1];
    }
    return "";
  }

  function unwrapShellSegment(raw) {
    const cur = String(raw || "").trim();
    const parts = cur.split(/\s*(?:&&|;)\s*/).filter(Boolean);
    for (const part of parts) {
      let p = part.trim();
      while (/^(?:export\s+[A-Za-z_][A-Za-z0-9_]*=[^\s]+|[A-Za-z_][A-Za-z0-9_]*=(?:"[^"]*"|'[^']*'|[^\s]*)|env|sudo|nohup|time)\s+/.test(p)) {
        p = p.replace(/^(?:export\s+[A-Za-z_][A-Za-z0-9_]*=[^\s]+|[A-Za-z_][A-Za-z0-9_]*=(?:"[^"]*"|'[^']*'|[^\s]*)|env|sudo|nohup|time)\s+/, "").trim();
      }
      if (/^(?:cd|pushd|set|ulimit)\b/.test(p)) continue;
      if (p) return p;
    }
    return cur;
  }

  const SHELL_OP_TABLE = [
    { re: /^git\s+status\b/i, runVerb: "Checking Git status", doneVerb: "Checked Git status", ico: () => iconSvg("git-branch", "agy-ic-xs agy-ic-amber"), desc: () => "working tree" },
    { re: /^git\s+diff\b/i, runVerb: "Reviewing Git diff", doneVerb: "Reviewed Git diff", ico: (f) => f ? fileIconForPath(f) : iconSvg("git-branch", "agy-ic-xs agy-ic-amber"), desc: (f) => f ? shortBaseName(f) : "changes" },
    { re: /^git\s+(?:log|show)\b/i, runVerb: "Inspecting Git history", doneVerb: "Inspected Git history", ico: () => iconSvg("git-branch", "agy-ic-xs agy-ic-blue"), desc: () => "commit history" },
    { re: /^git\s+(?:add|stage)\b/i, runVerb: "Staging Git changes", doneVerb: "Staged Git changes", ico: (f) => f ? fileIconForPath(f) : iconSvg("git-branch", "agy-ic-xs agy-ic-emerald"), desc: (f) => f ? shortBaseName(f) : "files" },
    { re: /^git\s+commit\b/i, runVerb: "Committing changes", doneVerb: "Committed changes", ico: () => iconSvg("git-branch", "agy-ic-xs agy-ic-emerald"), desc: () => "Git commit" },
    { re: /^git\s+push\b/i, runVerb: "Pushing branch", doneVerb: "Pushed branch", ico: () => iconSvg("git-branch", "agy-ic-xs agy-ic-emerald"), desc: () => "remote repository" },
    { re: /^git\s+(?:pull|fetch)\b/i, runVerb: "Syncing Git", doneVerb: "Synced Git", ico: () => iconSvg("git-branch", "agy-ic-xs agy-ic-blue"), desc: () => "remote repository" },
    { re: /^git\s+(?:checkout|switch|branch|merge|rebase)\b/i, runVerb: "Managing Git branch", doneVerb: "Managed Git branch", ico: () => iconSvg("git-branch", "agy-ic-xs agy-ic-accent"), desc: (f, seg) => seg.split(/\s+/).slice(1, 3).join(" ") },
    { re: /^git\s+clone\b/i, runVerb: "Cloning repository", doneVerb: "Cloned repository", ico: () => iconSvg("git-branch", "agy-ic-xs agy-ic-blue"), desc: () => "repository" },
    { re: /^git\b/i, runVerb: "Running Git", doneVerb: "Git", ico: (f) => f ? fileIconForPath(f) : iconSvg("git-branch", "agy-ic-xs agy-ic-amber") },

    { re: /^docker\s+(?:compose\s+)?(?:up|build|rebuild)\b/i, runVerb: "Deploying Docker", doneVerb: "Deployed Docker", ico: () => fileIconForPath("Dockerfile"), desc: () => "containers" },
    { re: /^docker\s+(?:compose\s+)?(?:ps|stats|top|inspect)\b/i, runVerb: "Inspecting containers", doneVerb: "Inspected containers", ico: () => fileIconForPath("Dockerfile"), desc: () => "Docker status" },
    { re: /^docker\s+(?:compose\s+)?logs\b/i, runVerb: "Reading container logs", doneVerb: "Read container logs", ico: () => fileIconForPath("Dockerfile"), desc: () => "Docker logs" },
    { re: /^docker\b/i, runVerb: "Running Docker", doneVerb: "Docker", ico: () => fileIconForPath("Dockerfile") },

    { re: /^cargo\s+test\b/i, runVerb: "Running Rust tests", doneVerb: "Ran Rust tests", ico: () => fileIconForPath("main.rs"), desc: () => "cargo test" },
    { re: /^cargo\s+(?:check|clippy)\b/i, runVerb: "Checking Rust code", doneVerb: "Checked Rust code", ico: () => fileIconForPath("main.rs"), desc: (f, seg) => seg.split(/\s+/).slice(0, 2).join(" ") },
    { re: /^cargo\s+(?:build|run)\b/i, runVerb: "Building Rust crate", doneVerb: "Built Rust crate", ico: () => fileIconForPath("main.rs"), desc: () => "cargo build" },
    { re: /^(?:py\.test|pytest)\b|^python3?\s+-m\s+pytest\b/i, runVerb: "Running Python tests", doneVerb: "Ran Python tests", ico: (f) => fileIconForPath(f || "test.py"), desc: (f) => f ? shortBaseName(f) : "pytest suite" },
    { re: /^(?:python3?|uv\s+run\s+python3?)\b/i, runVerb: "Running Python", doneVerb: "Ran Python", ico: (f) => fileIconForPath(f || "script.py"), desc: (f) => f ? shortBaseName(f) : "Python script" },
    { re: /^npm\s+test\b|^node\s+--test\b/i, runVerb: "Running JS tests", doneVerb: "Ran JS tests", ico: (f) => fileIconForPath(f || "app.js"), desc: (f) => f ? shortBaseName(f) : "test suite" },
    { re: /^(?:npm|pnpm|yarn|bun|npx)\b/i, runVerb: "Running Node task", doneVerb: "Ran Node task", ico: (f) => fileIconForPath(f || "package.json") },
    { re: /^(?:pip3?|uv\s+pip)\b/i, runVerb: "Managing packages", doneVerb: "Managed packages", ico: () => iconSvg("package", "agy-ic-xs agy-ic-blue") },
    { re: /^(?:make|cmake|ninja)\b/i, runVerb: "Building project", doneVerb: "Built project", ico: () => iconSvg("package", "agy-ic-xs agy-ic-amber") },

    { re: /^(?:cat|head|tail|less|bat|nl|view)\b/i, runVerb: "Inspecting file", doneVerb: "Inspected file", ico: (f) => f ? fileIconForPath(f) : iconSvg("file-text", "agy-ic-xs agy-ic-muted"), desc: (f) => shortBaseName(f) },
    { re: /^(?:sed\s+-i|awk|tee)\b/i, runVerb: "Updating file", doneVerb: "Updated file", ico: (f) => f ? fileIconForPath(f) : iconSvg("file-edit", "agy-ic-xs agy-ic-amber"), desc: (f) => shortBaseName(f) },
    { re: /^(?:grep|rg|ag|ack)\b/i, runVerb: "Searching files", doneVerb: "Searched files", ico: (f) => f ? fileIconForPath(f) : iconSvg("search", "agy-ic-xs agy-ic-blue"), desc: (f) => shortBaseName(f) },
    { re: /^(?:ls|ll|la|tree|stat|du|wc|file)\b/i, runVerb: "Inspecting directory", doneVerb: "Inspected directory", ico: (f) => f ? fileIconForPath(f) : iconSvg("folder", "agy-ic-xs agy-ic-amber"), desc: (f) => shortBaseName(f) },
    { re: /^(?:find|fd)\b/i, runVerb: "Scanning files", doneVerb: "Scanned files", ico: (f) => f ? fileIconForPath(f) : iconSvg("search", "agy-ic-xs agy-ic-blue") },
    { re: /^(?:cp|rsync)\b/i, runVerb: "Copying files", doneVerb: "Copied files", ico: (f) => f ? fileIconForPath(f) : iconSvg("folder", "agy-ic-xs agy-ic-blue"), desc: (f) => shortBaseName(f) },
    { re: /^mv\b/i, runVerb: "Moving file", doneVerb: "Moved file", ico: (f) => f ? fileIconForPath(f) : iconSvg("folder", "agy-ic-xs agy-ic-amber"), desc: (f) => shortBaseName(f) },
    { re: /^rm(?:dir)?\b/i, runVerb: "Deleting file", doneVerb: "Deleted file", ico: (f) => f ? fileIconForPath(f) : iconSvg("trash", "agy-ic-xs agy-ic-red"), desc: (f) => shortBaseName(f) },
    { re: /^(?:mkdir|touch)\b/i, runVerb: "Creating path", doneVerb: "Created path", ico: (f) => f ? fileIconForPath(f) : iconSvg("folder", "agy-ic-xs agy-ic-emerald"), desc: (f) => shortBaseName(f) },
    { re: /^(?:chmod|chown)\b/i, runVerb: "Updating permissions", doneVerb: "Updated permissions", ico: () => iconSvg("lock", "agy-ic-xs agy-ic-amber") },
    { re: /^(?:tar|unzip|zip|gzip|gunzip)\b/i, runVerb: "Archiving files", doneVerb: "Archived files", ico: () => iconSvg("package", "agy-ic-xs agy-ic-amber") },

    { re: /^(?:systemctl|service|journalctl)\b/i, runVerb: "Checking service", doneVerb: "Checked service", ico: () => iconSvg("activity", "agy-ic-xs agy-ic-blue") },
    { re: /^(?:curl|wget|http)\b/i, runVerb: "Fetching endpoint", doneVerb: "Fetched endpoint", ico: (f) => f ? fileIconForPath(f) : iconSvg("globe", "agy-ic-xs agy-ic-blue") },
    { re: /^(?:sqlite3|psql|mysql)\b/i, runVerb: "Querying database", doneVerb: "Queried database", ico: () => fileIconForPath("db.sqlite") },
    { re: /^(?:ps|top|htop|free|df|uptime|uname|nvidia-smi|rocm-smi|pgrep|ss|lsof)\b/i, runVerb: "Checking system", doneVerb: "Checked system", ico: () => iconSvg("cpu", "agy-ic-xs agy-ic-blue") },
    { re: /^(?:ssh|scp)\b/i, runVerb: "Remote command", doneVerb: "Remote command", ico: () => iconSvg("terminal", "agy-ic-xs agy-ic-emerald") },
  ];

  function describeShellCommand(rawCmd, running, explicitSummary = "") {
    const clean = String(rawCmd || "").trim().replace(/\s+/g, " ");
    const seg = unwrapShellSegment(clean);
    const fileRef = extractFileRefFromCommand(clean);
    const shortCmd = clean ? (clean.length > 68 ? clean.slice(0, 65) + "…" : clean) : "shell command";
    const summaryText = String(explicitSummary || "").trim();

    for (const rule of SHELL_OP_TABLE) {
      if (rule.re.test(seg)) {
        const verb = running ? rule.runVerb : rule.doneVerb;
        const icon = rule.ico(fileRef, seg);
        const derived = rule.desc ? rule.desc(fileRef, seg) : "";
        const target = (summaryText || derived || shortCmd).slice(0, 72);
        return { verb, icon, target, lineRange: "" };
      }
    }

    return {
      verb: running ? "Running" : "Ran",
      icon: fileRef ? fileIconForPath(fileRef) : iconSvg("terminal", "agy-ic-xs agy-ic-emerald"),
      target: (summaryText || (fileRef ? shortBaseName(fileRef) : "") || shortCmd).slice(0, 72),
      lineRange: "",
    };
  }

  function inferFallbackIcon(name, args, rawPath) {
    if (rawPath) return fileIconForPath(rawPath);
    const low = String(name || "").toLowerCase();
    const url = String(args?.url || args?.Url || args?.URL || "");
    if (url || low.includes("web") || low.includes("http") || low.includes("fetch") || low.includes("url")) {
      return iconSvg("globe", "agy-ic-xs agy-ic-blue");
    }
    if (low.includes("search") || low.includes("find") || low.includes("grep") || low.includes("lookup")) {
      return iconSvg("search", "agy-ic-xs agy-ic-blue");
    }
    if (low.includes("sql") || low.includes("db") || low.includes("sqlite") || low.includes("query")) {
      return iconSvg("database", "agy-ic-xs agy-ic-blue");
    }
    if (low.includes("cmd") || low.includes("command") || low.includes("shell") || low.includes("exec") || low.includes("bash")) {
      return iconSvg("terminal", "agy-ic-xs agy-ic-emerald");
    }
    if (low.includes("git")) return iconSvg("git-branch", "agy-ic-xs agy-ic-amber");
    if (low.includes("step") || low.includes("plan")) return iconSvg("list-checks", "agy-ic-xs agy-ic-blue");
    if (low.includes("mail") || low.includes("email") || low.includes("msg") || low.includes("chat")) {
      return iconSvg("message", "agy-ic-xs agy-ic-accent");
    }
    if (low.includes("image") || low.includes("img") || low.includes("paint") || low.includes("draw")) {
      return iconSvg("palette", "agy-ic-xs agy-ic-accent");
    }
    return iconSvg("bolt", "agy-ic-xs agy-ic-accent");
  }

  function describeActivityTool(t) {
    const n = String(t.name || "").toLowerCase();
    const a = t.args || {};
    const running = (t.status || "done") === "running";
    const rawPath = String(a.Path || a.path || a.file_path || a.AbsolutePath || a.TargetFile || a.DirectoryPath || a.SearchPath || a.SearchDirectory || "");
    const baseName = rawPath ? rawPath.replace(/\/+$/, "").split("/").pop() : "";
    const sl = a.StartLine ?? a.start_line;
    const el = a.EndLine ?? a.end_line;
    const lineRange = (sl != null && el != null) ? `#L${sl}-${el}` : (sl != null ? `#L${sl}` : "");

    if (n === "view_file" || n === "read_file" || n === "view_file_outline" || n === "view_code_item") {
      return { verb: running ? "Analyzing" : "Analyzed", icon: fileIconForPath(rawPath), target: baseName || rawPath || "file", lineRange };
    }
    if (n === "edit_file" || n === "replace_file_content" || n === "multi_replace_file_content" || n === "patch_file" || n === "apply_patch") {
      return { verb: running ? "Editing" : "Edited", icon: fileIconForPath(rawPath), target: baseName || rawPath || "file", lineRange };
    }
    if (n === "create_file" || n === "write_file" || n === "write_to_file") {
      return { verb: running ? "Creating" : "Created", icon: fileIconForPath(rawPath), target: baseName || rawPath || "file", lineRange: "" };
    }
    if (n === "delete_file" || n === "remove_file") {
      return { verb: running ? "Deleting" : "Deleted", icon: fileIconForPath(rawPath), target: baseName || rawPath || "file", lineRange: "" };
    }
    if (n === "run_command" || n === "shell" || n === "bash" || n === "execute_command") {
      return describeShellCommand(a.CommandLine || a.command || a.cmd, running, a.toolSummary);
    }
    if (n === "command_status") {
      return {
        verb: running ? "Checking command" : "Checked command",
        icon: iconSvg("activity", "agy-ic-xs agy-ic-blue"),
        target: String(a.CommandId || a.command_id || "background process").slice(0, 72),
        lineRange: "",
      };
    }
    if (n === "send_command_input") {
      const term = Boolean(a.Terminate || a.terminate);
      return {
        verb: term ? (running ? "Terminating command" : "Terminated command") : (running ? "Sending input" : "Sent input"),
        icon: iconSvg("terminal", "agy-ic-xs agy-ic-emerald"),
        target: String(a.CommandId || a.command_id || "process").slice(0, 72),
        lineRange: "",
      };
    }
    if (n === "grep_search" || n === "search_directory" || n === "search_dir" || n === "ripgrep" || n === "search_files") {
      const q = String(a.Query || a.query || a.pattern || "").trim();
      const scope = baseName ? ` in ${baseName}` : "";
      const hasExt = baseName.includes(".");
      return {
        verb: running ? "Searching" : "Searched",
        icon: hasExt ? fileIconForPath(rawPath) : iconSvg("search", "agy-ic-xs agy-ic-blue"),
        target: (q ? `"${q}"${scope}` : (baseName || "workspace")).slice(0, 72),
        lineRange: "",
      };
    }
    if (n === "list_dir" || n === "list_directory") {
      const target = String(baseName || rawPath || "workspace");
      return { verb: running ? "Listing" : "Listed", icon: iconSvg("folder", "agy-ic-xs agy-ic-amber"), target: target.slice(0, 72), lineRange: "" };
    }
    if (n === "find_file" || n === "find_by_name" || n === "glob") {
      const pat = String(a.Pattern || a.pattern || "").trim();
      const patExt = pat.includes(".") && !pat.endsWith(".");
      const target = String(pat || baseName || rawPath || "workspace");
      return {
        verb: running ? "Finding" : "Found",
        icon: patExt ? fileIconForPath(pat.replace(/\*/g, "a")) : iconSvg("search", "agy-ic-xs agy-ic-blue"),
        target: target.slice(0, 72),
        lineRange: "",
      };
    }
    if (n === "update_steps") {
      const ops = Array.isArray(a.operations) ? a.operations : (Array.isArray(a.ops) ? a.ops : null);
      const count = ops
        ? `${ops.length} ${ops.length === 1 ? "update" : "updates"}`
        : (Array.isArray(a.steps) ? `${a.steps.length} steps` : "task plan");
      return { verb: running ? "Updating plan" : "Updated plan", icon: iconSvg("list-checks", "agy-ic-xs agy-ic-blue"), target: count, lineRange: "" };
    }
    if (n === "ask_user") {
      const firstQ = Array.isArray(a.questions) && a.questions[0]
        ? (a.questions[0].question || a.questions[0])
        : (a.question || a.title || "user input");
      const label = String(a.title || firstQ || "user input").trim();
      return {
        verb: running ? "Asking user" : "Asked user",
        icon: iconSvg("help-circle", "agy-ic-xs agy-ic-accent"),
        target: label.slice(0, 72),
        lineRange: "",
      };
    }
    if (n === "share_file") {
      const targetName = String(a.filename || a.name || a.path || a.Path || "file").trim().split("/").pop();
      return {
        verb: running ? "Sharing" : "Shared",
        icon: iconSvg("download", "agy-ic-xs agy-ic-blue"),
        target: targetName.slice(0, 72),
        lineRange: "",
      };
    }
    if (n.includes("search_web") || n.includes("web_search") || n.includes("searxng")) {
      const q = String(a.query || a.Query || a.q || "").trim();
      return { verb: running ? "Searching web" : "Searched web", icon: iconSvg("globe", "agy-ic-xs agy-ic-blue"), target: (q || "web").slice(0, 72), lineRange: "" };
    }
    if (n.includes("fetch_url") || n.includes("read_url") || n.includes("read_webpage") || n.includes("curl")) {
      const url = String(a.url || a.Url || a.URL || "").trim();
      let host = url;
      try { host = new URL(url).hostname; } catch {}
      return { verb: running ? "Fetching" : "Fetched", icon: iconSvg("globe", "agy-ic-xs agy-ic-blue"), target: (host || url || "page").slice(0, 72), lineRange: "" };
    }
    if (n.includes("note_search") || n.includes("memory_search")) {
      const q = String(a.query || a.q || "").trim();
      return { verb: running ? "Checking notes" : "Checked notes", icon: iconSvg("file-text", "agy-ic-xs agy-ic-amber"), target: (q || "memory").slice(0, 72), lineRange: "" };
    }
    if (n.includes("note_store") || n.includes("secret_store")) {
      const k = String(a.title || a.key || a.name || "note").trim();
      return { verb: running ? "Saving note" : "Saved note", icon: iconSvg("lock", "agy-ic-xs agy-ic-amber"), target: k.slice(0, 72), lineRange: "" };
    }
    if (n.includes("docker")) {
      const act = n.replace(/^docker[_-]?/, "").replace(/_/g, " ") || "containers";
      return { verb: running ? "Running Docker" : "Docker", icon: fileIconForPath("Dockerfile"), target: `${act} ${a.name || a.container || ""}`.trim().slice(0, 72), lineRange: "" };
    }
    if (n.includes("git")) {
      const act = n.replace(/^git[_-]?/, "").replace(/_/g, " ") || "status";
      return { verb: running ? "Running Git" : "Git", icon: iconSvg("git-branch", "agy-ic-xs agy-ic-amber"), target: `${act} ${summarizeToolArgs(t.name, a)}`.trim().slice(0, 72), lineRange: "" };
    }
    if (n.includes("email") || n.includes("mail")) {
      return { verb: running ? "Sending email" : "Email", icon: iconSvg("message", "agy-ic-xs agy-ic-accent"), target: String(a.subject || a.to || "message").slice(0, 72), lineRange: "" };
    }
    if (n.includes("schedule")) {
      return { verb: running ? "Scheduling" : "Scheduled", icon: iconSvg("clock", "agy-ic-xs agy-ic-muted"), target: String(a.Prompt || a.name || "task").slice(0, 72), lineRange: "" };
    }
    const humanVerb = n.replace(/^[a-z0-9_-]+__/, "").replace(/[_-]+/g, " ").replace(/^\w/, (c) => c.toUpperCase());
    return {
      verb: humanVerb || t.name || "Tool",
      icon: inferFallbackIcon(n, a, rawPath),
      target: (baseName || summarizeToolArgs(t.name, a) || "operation").slice(0, 72),
      lineRange,
    };
  }

  function formatAskUserDetailHtml(t) {
    let parsed = null;
    try { parsed = t.result ? JSON.parse(t.result) : null; } catch {}
    if (!parsed || typeof parsed !== "object" || !parsed.status) return "";
    if (parsed.status === "answered" && Array.isArray(parsed.answers)) {
      const rows = parsed.answers.map((ans) => {
        const qTxt = escapeHtml(String(ans.question || ans.id || "Question"));
        const aTxt = escapeHtml(String(ans.answer || "(no answer)"));
        return `<div class="question-record-row"><div class="question-record-q">${qTxt}</div><div class="question-record-a">${aTxt}</div></div>`;
      }).join("");
      return `<div class="question-record-list">${rows}</div>`;
    }
    return `<div class="muted tiny" style="margin-top:4px;">Status: ${escapeHtml(String(parsed.status))}${parsed.note ? ` — ${escapeHtml(String(parsed.note))}` : ""}</div>`;
  }

  function formatActivityToolRowHtml(t, msgId = "") {
    if (isSubagentTool(t)) return buildSubagentCardHtml(t, msgId, true);
    const a = t.args || {};
    const status = t.status || "done";
    const { verb, icon, target, lineRange } = describeActivityTool(t);
    const isAskUser = String(t.name || "").toLowerCase() === "ask_user";
    const askHtml = isAskUser ? formatAskUserDetailHtml(t) : "";
    const argsJson = JSON.stringify(a, null, 2);
    const truncNote = t.truncated ? ` <span class="muted tiny">(preview of ${Math.round((t.full_size || 0) / 1024)} KB)</span>` : "";
    const resHtml = (!askHtml && t.result) ? `<div class="muted tiny" style="margin-top:6px;">Output${truncNote}</div><pre class="tool-pre tool-result-pre">${escapeHtml(t.result)}</pre>` : "";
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
          ${askHtml || `<div class="muted tiny">Arguments</div><pre class="tool-pre">${escapeHtml(argsJson)}</pre>`}
          ${resHtml}${errHtml}
        </div>
      </details>
    `;
  }

  function buildToolCardHtml(t, msgId = "") {
    return formatActivityToolRowHtml(t, msgId);
  }

  function fileIconBadge(ext) {
    const e = String(ext || "").toLowerCase();
    if (e === "html" || e === "htm" || e === "xml" || e === "svg") return { text: "</>", cls: "fc-icon-html" };
    if (e === "js" || e === "mjs" || e === "cjs" || e === "jsx") return { text: "JS", cls: "fc-icon-js" };
    if (e === "ts" || e === "tsx") return { text: "TS", cls: "fc-icon-ts" };
    if (e === "py" || e === "pyi") return { text: "Py", cls: "fc-icon-py" };
    if (e === "css" || e === "scss" || e === "less") return { text: "{}", cls: "fc-icon-css" };
    if (e === "json" || e === "yaml" || e === "yml" || e === "toml") return { text: "{}", cls: "fc-icon-json" };
    if (e === "rs") return { text: "RS", cls: "fc-icon-rs" };
    if (e === "sh" || e === "bash" || e === "zsh") return { text: "$_", cls: "fc-icon-sh" };
    if (e === "md" || e === "txt") return { text: "MD", cls: "fc-icon-md" };
    return { text: "TXT", cls: "fc-icon-default" };
  }

  function formatShortDir(dir) {
    const raw = String(dir || "").trim();
    if (!raw || raw === ".") return "";
    if (raw.length <= 36) return raw;
    return "…" + raw.slice(-34);
  }

  function computeInlineWordDiff(oldStr, newStr) {
    const a = String(oldStr ?? "");
    const b = String(newStr ?? "");
    if (!a || !b || a === b) {
      return { oldHtml: escapeHtml(a), newHtml: escapeHtml(b) };
    }
    let start = 0;
    const minLen = Math.min(a.length, b.length);
    while (start < minLen && a.charCodeAt(start) === b.charCodeAt(start)) start += 1;
    let endA = a.length;
    let endB = b.length;
    while (endA > start && endB > start && a.charCodeAt(endA - 1) === b.charCodeAt(endB - 1)) {
      endA -= 1;
      endB -= 1;
    }
    const isWord = (ch) => /[A-Za-z0-9_]/.test(ch);
    while (start > 0 && isWord(a[start - 1]) && ((start < endA && isWord(a[start])) || (start < endB && isWord(b[start])))) {
      start -= 1;
    }
    while (endA < a.length && isWord(a[endA]) && endA > start && isWord(a[endA - 1])) endA += 1;
    while (endB < b.length && isWord(b[endB]) && endB > start && isWord(b[endB - 1])) endB += 1;
    const oldMid = a.slice(start, endA);
    const newMid = b.slice(start, endB);
    const oldHtml = escapeHtml(a.slice(0, start))
      + (oldMid ? `<mark class="dr-hl-del">${escapeHtml(oldMid)}</mark>` : "")
      + escapeHtml(a.slice(endA));
    const newHtml = escapeHtml(b.slice(0, start))
      + (newMid ? `<mark class="dr-hl-add">${escapeHtml(newMid)}</mark>` : "")
      + escapeHtml(b.slice(endB));
    return { oldHtml, newHtml };
  }

  function buildHunkLinesHtml(lines) {
    const out = [];
    let i = 0;
    while (i < lines.length) {
      const cur = lines[i];
      if (cur.type === "del") {
        const dels = [];
        while (i < lines.length && lines[i].type === "del") { dels.push(lines[i]); i += 1; }
        const adds = [];
        while (i < lines.length && lines[i].type === "add") { adds.push(lines[i]); i += 1; }
        const pairCount = Math.min(dels.length, adds.length);
        const paired = [];
        for (let k = 0; k < pairCount; k++) {
          paired.push(computeInlineWordDiff(dels[k].text, adds[k].text));
        }
        for (let k = 0; k < dels.length; k++) {
          const ln = dels[k].old != null ? String(dels[k].old) : "";
          const html = k < pairCount ? paired[k].oldHtml : escapeHtml(dels[k].text || "");
          out.push(`<div class="dr-line del"><span class="dr-ln">${ln}</span><span class="dr-text">${html || " "}</span></div>`);
        }
        for (let k = 0; k < adds.length; k++) {
          const ln = adds[k].new != null ? String(adds[k].new) : "";
          const html = k < pairCount ? paired[k].newHtml : escapeHtml(adds[k].text || "");
          out.push(`<div class="dr-line add"><span class="dr-ln">${ln}</span><span class="dr-text">${html || " "}</span></div>`);
        }
      } else if (cur.type === "add") {
        const ln = cur.new != null ? String(cur.new) : "";
        out.push(`<div class="dr-line add"><span class="dr-ln">${ln}</span><span class="dr-text">${escapeHtml(cur.text || "") || " "}</span></div>`);
        i += 1;
      } else {
        const ln = cur.new != null ? String(cur.new) : (cur.old != null ? String(cur.old) : "");
        out.push(`<div class="dr-line ctx"><span class="dr-ln">${ln}</span><span class="dr-text">${escapeHtml(cur.text || "") || " "}</span></div>`);
        i += 1;
      }
    }
    return out.join("");
  }

  function closeDiffReviewModal() {
    $("diff-review-modal")?.classList.add("hidden");
  }

  function openDiffReviewModal(fcSeg, focusPath = null) {
    const modal = $("diff-review-modal");
    const body = $("diff-review-body");
    const promptEl = $("diff-review-prompt");
    const totalsEl = $("diff-review-totals");
    if (!modal || !body || !fcSeg || !Array.isArray(fcSeg.files) || !fcSeg.files.length) return;

    const files = fcSeg.files;
    const totalAdded = Number(fcSeg.total_added ?? files.reduce((a, f) => a + Number(f.added || 0), 0));
    const totalRemoved = Number(fcSeg.total_removed ?? files.reduce((a, f) => a + Number(f.removed || 0), 0));
    if (totalsEl) {
      totalsEl.innerHTML = `${files.length} file${files.length === 1 ? "" : "s"} <span class="fc-add">+${totalAdded}</span> <span class="fc-del">-${totalRemoved}</span>`;
    }
    if (promptEl) {
      promptEl.textContent = fcSeg.prompt || "Changes in this turn";
      promptEl.title = fcSeg.prompt || "";
    }

    body.innerHTML = "";
    let focusEl = null;
    for (const f of files) {
      const icon = fileIconBadge(f.ext);
      const sec = document.createElement("section");
      sec.className = "dr-file";
      sec.dataset.filePath = f.path || f.rel_path || f.name || "";

      const head = document.createElement("button");
      head.type = "button";
      head.className = "dr-file-head";
      head.innerHTML = `
        <span class="fc-icon ${icon.cls}">${escapeHtml(icon.text)}</span>
        <span class="fc-name">${escapeHtml(f.name || f.rel_path || "file")}</span>
        <span class="fc-dir" title="${escapeHtml(f.dir || "")}">${escapeHtml(formatShortDir(f.dir))}</span>
        <span class="fc-counts">
          <span class="fc-add">+${Number(f.added || 0)}</span>
          <span class="fc-del">-${Number(f.removed || 0)}</span>
        </span>
        <span class="dr-file-chev">⌄</span>
      `;
      head.addEventListener("click", () => sec.classList.toggle("is-collapsed"));

      const fBody = document.createElement("div");
      fBody.className = "dr-file-body";
      const codeDiv = document.createElement("div");
      codeDiv.className = "dr-code";
      const hunks = Array.isArray(f.hunks) ? f.hunks : [];
      if (!hunks.length) {
        codeDiv.innerHTML = `<div class="dr-trunc-note">No textual diff preview available (${escapeHtml(f.status || "changed")}).</div>`;
      } else {
        const hunkHtml = [];
        for (const h of hunks) {
          const gap = Number(h.gap_before || 0);
          if (gap > 0) {
            hunkHtml.push(`<div class="dr-gap"><span>+${gap} more lines</span></div>`);
          }
          hunkHtml.push(buildHunkLinesHtml(h.lines || []));
        }
        codeDiv.innerHTML = hunkHtml.join("");
      }
      fBody.appendChild(codeDiv);
      if (f.truncated) {
        const note = document.createElement("div");
        note.className = "dr-trunc-note";
        note.textContent = "Diff truncated for large file — inspect full file in the Files/Git tab.";
        fBody.appendChild(note);
      }

      sec.appendChild(head);
      sec.appendChild(fBody);
      body.appendChild(sec);
      if (focusPath && (f.path === focusPath || f.rel_path === focusPath || f.name === focusPath)) {
        focusEl = sec;
      }
    }

    modal.classList.remove("hidden");
    body.scrollTop = 0;
    if (focusEl && typeof focusEl.scrollIntoView === "function") {
      try { focusEl.scrollIntoView({ block: "start" }); } catch {}
    }
  }

  function fcStateKey(cid, msgId) {
    return `agy_fc_${cid || "none"}_${msgId || "live"}`;
  }
  function fcCardCollapsed(cid, msgId) {
    try { return localStorage.getItem(fcStateKey(cid, msgId)) === "1"; } catch { return false; }
  }
  function fcCardSetCollapsed(cid, msgId, collapsed) {
    try { localStorage.setItem(fcStateKey(cid, msgId), collapsed ? "1" : "0"); } catch {}
  }

  function buildFileChangesCardEl(fcSeg, opts = {}) {
    const files = Array.isArray(fcSeg?.files) ? fcSeg.files : [];
    const totalAdded = Number(fcSeg?.total_added ?? files.reduce((a, f) => a + Number(f.added || 0), 0));
    const totalRemoved = Number(fcSeg?.total_removed ?? files.reduce((a, f) => a + Number(f.removed || 0), 0));

    const card = document.createElement("div");
    card.className = "fc-card";

    const fcCid = opts.cid || state.activeConvId || "";
    const fcMsgId = opts.msgId || "";
    if (fcCardCollapsed(fcCid, fcMsgId)) card.classList.add("is-collapsed");

    const head = document.createElement("div");
    head.className = "fc-head";

    const toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "fc-toggle";
    toggle.innerHTML = `
      <span>${files.length} file${files.length === 1 ? "" : "s"} changed</span>
      <span class="fc-add">+${totalAdded}</span>
      <span class="fc-del">-${totalRemoved}</span>
      <span class="fc-chev">⌄</span>
    `;
    toggle.addEventListener("click", () => {
      const nowCollapsed = card.classList.toggle("is-collapsed");
      fcCardSetCollapsed(fcCid, fcMsgId, nowCollapsed);
    });

    const revBtn = document.createElement("button");
    revBtn.type = "button";
    revBtn.className = "fc-review-btn";
    revBtn.innerHTML = `${iconSvg("file-diff")}<span>Review</span>`;
    revBtn.addEventListener("click", () => openDiffReviewModal(fcSeg));

    head.appendChild(toggle);
    head.appendChild(revBtn);
    card.appendChild(head);

    const list = document.createElement("div");
    list.className = "fc-list";
    for (const f of files) {
      const icon = fileIconBadge(f.ext);
      const rowBtn = document.createElement("button");
      rowBtn.type = "button";
      rowBtn.className = "fc-row";
      rowBtn.innerHTML = `
        <span class="fc-icon ${icon.cls}">${escapeHtml(icon.text)}</span>
        <span class="fc-name">${escapeHtml(f.name || f.rel_path || "file")}</span>
        <span class="fc-dir" title="${escapeHtml(f.dir || "")}">${escapeHtml(formatShortDir(f.dir))}</span>
        <span class="fc-counts">
          <span class="fc-add">+${Number(f.added || 0)}</span>
          <span class="fc-del">-${Number(f.removed || 0)}</span>
        </span>
      `;
      rowBtn.addEventListener("click", () => openDiffReviewModal(fcSeg, f.path || f.rel_path || f.name));
      list.appendChild(rowBtn);
    }
    card.appendChild(list);
    return card;
  }

  Object.assign(Agy, {
    summarizeToolArgs,
    isSubagentTool,
    roleClass,
    buildSubagentCardHtml,
    buildSubagentGroupHtml,
    buildSubagentsProgressPanelHtml,
    fileIconForPath,
    buildStepsCardHtml,
    settleActiveCancelledUi,
    extractFileRefFromCommand,
    unwrapShellSegment,
    SHELL_OP_TABLE,
    describeShellCommand,
    inferFallbackIcon,
    describeActivityTool,
    formatActivityToolRowHtml,
    buildToolCardHtml,
    fileIconBadge,
    formatShortDir,
    computeInlineWordDiff,
    buildHunkLinesHtml,
    closeDiffReviewModal,
    openDiffReviewModal,
    fcStateKey,
    fcCardCollapsed,
    fcCardSetCollapsed,
    buildFileChangesCardEl,
  });
})();
