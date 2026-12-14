/* Context window occupancy meter with source trust ranking & visual hysteresis */
(() => {
  "use strict";
  const Agy = window.Agy;
  const { state, $, api } = Agy;

  const CTX_SRC_RANK = { none: 0, message: 1, sdk: 2, estimate: 3, usage_log: 4, engine: 5 };
  let _ctxPill = { cid: "", source: "none", rank: -1, used: 0, ctx: 0, ts: 0, band: "", width: -1 };
  let _ctxPillWasEstimated = false;
  let _ctxPillBandSet = false;

  function resetContextPillState(cid) {
    _ctxPill = { cid: cid || "", source: "none", rank: -1, used: 0, ctx: 0, ts: 0, band: "", width: -1 };
    _ctxPillWasEstimated = false;
    _ctxPillBandSet = false;
    const fill = $("context-bar-fill");
    const label = $("context-label");
    const meter = $("context-meter");
    if (fill) {
      fill.style.width = "0%";
      fill.classList.remove("ctx-green", "ctx-yellow", "ctx-red");
    }
    if (label) label.textContent = "0 / 256k (0%)";
    if (meter) meter.title = "Context window usage";
    Agy.syncUsageRings?.(0, "");
  }

  function ctxSourceOf(usage) {
    const src = String(usage && usage.source || "message");
    let rank = CTX_SRC_RANK[src];
    if (rank == null) rank = CTX_SRC_RANK.message;
    const estimated = Boolean(usage && usage.estimated);
    if (estimated) rank = Math.min(rank, CTX_SRC_RANK.estimate);
    return { source: src, rank, estimated };
  }

  function renderContextPill(usage) {
    const fill = $("context-bar-fill");
    const label = $("context-label");
    const meter = $("context-meter");
    if (!fill || !label || !meter || !usage) return;
    const used = Number(usage.prompt_tokens || 0);
    const ctx = Number(usage.context_native) || 262144;
    if (!(used > 0)) return;

    const { source, rank, estimated } = ctxSourceOf(usage);
    const sameConv = _ctxPill.cid === state.activeConvId;
    const stale = Date.now() - _ctxPill.ts > 15000;
    const fresh = sameConv && !stale && _ctxPill.rank >= 0;

    let shownUsed = used;
    const shownCtx = ctx;
    if (fresh) {
      const higherTrust = rank > _ctxPill.rank;
      const monotonic = used > _ctxPill.used;
      if (estimated) {
        const base = _ctxPill.used > 0 ? _ctxPill.used : used;
        const cap = base * 2 + 2000;
        if (used <= _ctxPill.used) return;
        shownUsed = Math.min(used, cap);
      } else if (!higherTrust) {
        if (!monotonic) return;
        shownUsed = used;
      } else {
        shownUsed = used;
      }
    } else if (estimated && _ctxPill.used > 0) {
      shownUsed = Math.min(used, _ctxPill.used * 2 + 2000);
    }

    _ctxPill = {
      cid: state.activeConvId || "",
      source,
      rank,
      used: shownUsed,
      ctx: shownCtx,
      ts: Date.now(),
      band: _ctxPill.band,
      width: _ctxPill.width,
    };
    _ctxPillWasEstimated = estimated;

    const pctRaw = shownCtx > 0 ? (shownUsed / shownCtx) * 100 : 0;
    const pctClamped = Math.max(0, Math.min(100, pctRaw));
    const widthPct = Math.max(2, pctClamped);

    const band = pctRaw >= 80 ? "ctx-red" : pctRaw >= 55 ? "ctx-yellow" : "ctx-green";
    if (!_ctxPillBandSet || band !== _ctxPill.band) {
      fill.classList.remove("ctx-green", "ctx-yellow", "ctx-red");
      fill.classList.add(band);
      _ctxPill.band = band;
      _ctxPillBandSet = true;
    }
    if (_ctxPill.width < 0 || Math.abs(widthPct - _ctxPill.width) >= 0.75) {
      fill.style.width = `${widthPct.toFixed(1)}%`;
      _ctxPill.width = widthPct;
    }

    const usedStr = shownUsed >= 1000 ? `${(shownUsed / 1000).toFixed(1)}k` : String(shownUsed);
    const ctxStr = `${Math.round(shownCtx / 1024)}k`;
    const pctStr = pctRaw < 10 ? pctRaw.toFixed(1) : String(Math.round(pctRaw));
    const estPrefix = estimated ? "~" : "";
    label.textContent = `${estPrefix}${usedStr} / ${ctxStr} (${pctStr}%)`;
    const cacheInfo = usage.cache_n && used ? ` · ${Math.round((usage.cache_n / used) * 100)}% KV cache` : "";
    const srcNote = source && source !== "message" ? ` · live: ${source}${estimated ? " (est)" : ""}` : "";
    meter.title = `Context: ${shownUsed.toLocaleString()} / ${shownCtx.toLocaleString()} tokens (${pctRaw.toFixed(1)}%)${cacheInfo}${srcNote}`;
    Agy.syncUsageRings?.(pctClamped, cacheInfo || (srcNote ? srcNote.replace(/^\s*·\s*/, "") : ""));
  }

  function updateContextPillFromMessages() {
    const last = [...state.messages].reverse().find((m) => m.usage && m.usage.prompt_tokens);
    if (!last) return;
    const msgRank = ctxSourceOf({ ...last.usage, source: last.usage.source || "message" }).rank;
    const isEst = Boolean(last.usage.estimated);
    if (!isEst && _ctxPill.cid === state.activeConvId && _ctxPill.rank > msgRank && Date.now() - _ctxPill.ts < 15000) return;
    renderContextPill({ ...last.usage, source: last.usage.source || "message" });
  }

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
      renderContextPill({ source: "none", ...u });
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

  Object.assign(Agy, {
    CTX_SRC_RANK,
    resetContextPillState,
    ctxSourceOf,
    renderContextPill,
    updateContextPillFromMessages,
    refreshLiveContext,
    startContextPolling,
    stopContextPolling,
    getContextPillEstimated: () => _ctxPillWasEstimated,
  });
})();
