/* Markdown rendering & progressive enhancement (code copy, hljs, mermaid, inline charts) */
(() => {
  "use strict";
  const Agy = window.Agy;
  const { iconSvg, escapeHtml, showToast, loadScriptOnce, scheduleIdle } = Agy;

  function formatInline(s) {
    const clean = String(s ?? "").replace(/\u0000/g, "");
    let t = escapeHtml(clean);
    const inlineCodes = [];
    const inlineLinks = [];
    t = t.replace(/`([^`\n]+)`/g, (_, code) => {
      const idx = inlineCodes.length;
      inlineCodes.push(`<code>${code}</code>`);
      return `\u0000ICODE${idx}\u0000`;
    });
    t = t.replace(/\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/g, (_, label, url) => {
      const idx = inlineLinks.length;
      inlineLinks.push({ label, url });
      return `\u0000ILINK${idx}\u0000`;
    });
    const formatEmphasis = (input) => {
      let res = input.replace(/\*\*([^*\n]+)\*\*/g, "<strong>$1</strong>");
      res = res.replace(/~~([^~\n]+)~~/g, "<del>$1</del>");
      res = res.replace(/(^|[^*])\*([^*\n]+)\*/g, "$1<em>$2</em>");
      res = res.replace(/(^|[^a-zA-Z0-9_])_([^_\n]+)_(?=[^a-zA-Z0-9_]|$)/g, "$1<em>$2</em>");
      return res;
    };
    t = formatEmphasis(t);
    t = t.replace(/\u0000ILINK(\d+)\u0000/g, (_, idx) => {
      const item = inlineLinks[Number(idx)];
      if (!item) return "";
      const renderedLabel = formatEmphasis(item.label).replace(/\u0000ICODE(\d+)\u0000/g, (__, cIdx) => inlineCodes[Number(cIdx)] ?? "");
      return `<a href="${item.url}" target="_blank" rel="noopener noreferrer">${renderedLabel}</a>`;
    });
    t = t.replace(/\u0000ICODE(\d+)\u0000/g, (_, idx) => inlineCodes[Number(idx)] ?? "");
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

  function isChartLang(lang) {
    return lang === "chart" || lang === "charts" || lang === "chartjs";
  }

  function isMermaidSource(code) {
    return /^\s*(graph\s+|flowchart\s+|sequenceDiagram|classDiagram|stateDiagram|erDiagram|gantt|pie\b|journey|gitGraph|mindmap|timeline|quadrantChart|xychart|C4Context|sankey|block-beta|architecture-beta|packet-beta|radar-beta|treemap|zenuml|mermaid)/im.test(code);
  }

  function renderMarkdown(md, streaming = false) {
    if (!md) return "";
    const codeBlocks = [];
    const leakedToolBlocks = [];
    let raw = String(md).replace(/\u0000/g, "").replace(/\r\n/g, "\n");
    if (streaming) {
      // Auto-close trailing unclosed fenced code block so streaming code doesn't flicker as headings/lists
      const fenceCount = (raw.match(/^```/gm) || []).length;
      if (fenceCount % 2 === 1) raw += "\n```";
    }
    let text = raw.replace(/```([a-zA-Z0-9_+-]*)[^\n]*\n([\s\S]*?)```/g, (_, lang, code) => {
      const idx = codeBlocks.length;
      codeBlocks.push({ lang: (lang || "").toLowerCase(), code });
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
      return `<details class="leaked-tool-card"><summary><span>${iconSvg("alert", "agy-ic-amber")} Truncated / unparsed tool call: <code class="mono">${escapeHtml(b.fn)}</code></span><span class="muted tiny">unparsed tool call</span></summary><pre class="tool-pre">${escapeHtml(b.raw)}</pre></details>`;
    });
    html = html.replace(/\u0000CODE(\d+)\u0000/g, (_, idxStr) => {
      const blk = codeBlocks[Number(idxStr)];
      if (blk.lang === "mermaid" || (blk.lang !== "text" && isMermaidSource(blk.code))) {
        return `<div class="mermaid-wrap"><div class="mermaid">${escapeHtml(blk.code)}</div></div>`;
      }
      if (isChartLang(blk.lang)) {
        return `<div class="md-chart-block" data-chart-src="${escapeHtml(blk.code)}"><div class="chart-empty muted small">Preparing chart…</div></div>`;
      }
      const cls = blk.lang && blk.lang !== "text" ? `language-${escapeHtml(blk.lang)}` : "";
      return `<div class="code-block"><div class="code-header"><span>${escapeHtml(blk.lang)}</span><button type="button" class="code-copy">Copy</button></div><pre><code class="${cls}">${escapeHtml(blk.code)}</code></pre></div>`;
    });
    return html;
  }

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
        const liveNodes = mermaidNodes.filter((n) => n.isConnected && !n.dataset.processed);
        if (!liveNodes.length) return;
        if (!window.__mermaidInit) {
          window.mermaid.initialize({ startOnLoad: false, theme: "dark", securityLevel: "strict" });
          window.__mermaidInit = true;
        }
        window.mermaid.run({ nodes: liveNodes }).catch(() => {});
      };
      if (window.mermaid) runMermaid();
      else loadScriptOnce("/static/vendor/mermaid.min.js").then(runMermaid).catch(() => {});
    }
    renderChartBlocks(container);
  }

  // ---------- Inline chart blocks (Chart.js) ----------
  // Fenced ```chart blocks render as real charts instead of code. Two shapes are
  // supported: (1) JSON Chart.js config {type, data, options}, (2) compact
  // {kind, title, labels, series:[{label, data}]}. The latter is normalized to
  // a Chart.js config, and JSON.parse is only attempted on strict JSON (keys
  // must be double-quoted) so bare-identifier models never throw.

  const CHART_PALETTE = ["#60a5fa", "#34d399", "#f59e0b", "#f472b6", "#a78bfa", "#22d3ee", "#fb923c", "#f87171"];

  function strictJsonParse(s) {
    const trimmed = String(s || "").trim();
    if (!trimmed.startsWith("{") || !trimmed.includes('"')) return null;
    try { return JSON.parse(trimmed); } catch { return null; }
  }

  function extractFirstJsonObject(s) {
    const start = String(s || "").indexOf("{");
    if (start < 0) return null;
    let depth = 0;
    let inStr = false;
    let esc = false;
    for (let i = start; i < String(s).length; i++) {
      const c = String(s)[i];
      if (inStr) {
        if (esc) esc = false;
        else if (c === "\\") esc = true;
        else if (c === '"') inStr = false;
        continue;
      }
      if (c === '"') inStr = true;
      else if (c === "{") depth++;
      else if (c === "}") { depth--; if (depth === 0) { try { return JSON.parse(String(s).slice(start, i + 1)); } catch { return null; } } }
    }
    return null;
  }

  function parseChartData(rawCode) {
    const src = String(rawCode || "").trim();
    if (!src) return null;
    const parsed = strictJsonParse(src) || extractFirstJsonObject(src);
    if (!parsed || typeof parsed !== "object") return null;
    if (parsed.type && parsed.data) return { config: parsed, title: parsed.title || "" };
    const kind = String(parsed.kind || parsed.chart || "").toLowerCase();
    const labels = Array.isArray(parsed.labels) ? parsed.labels.map((l) => String(l)) : [];
    const seriesRaw = Array.isArray(parsed.series) ? parsed.series : Array.isArray(parsed.datasets) ? parsed.datasets : [];
    const series = seriesRaw
      .filter((s) => s && typeof s === "object" && Array.isArray(s.data))
      .map((s, i) => ({ label: String(s.label ?? `Series ${i + 1}`), data: s.data, kind: s.kind }));
    if (!series.length || !series.some((s) => s.data.length)) return null;
    const kindToType = { bar: "bar", column: "bar", line: "line", area: "line", pie: "pie", doughnut: "doughnut", donut: "doughnut", radar: "radar", polararea: "polarArea", scatter: "scatter" };
    const type = kindToType[kind] || (kind === "" ? "bar" : null);
    if (!type) return null;
    const datasets = series.map((s, i) => ({
      label: s.label,
      data: s.data,
      kind: s.kind,
      borderColor: CHART_PALETTE[i % CHART_PALETTE.length],
      backgroundColor: type === "line" ? "transparent" : CHART_PALETTE[i % CHART_PALETTE.length] + "B3",
      tension: 0.3,
      fill: type === "line" && kind === "area",
    }));
    return { config: { type, data: { labels, datasets } }, title: String(parsed.title || "") };
  }

  function chartConfigFor(type, config, title) {
    const cfg = JSON.parse(JSON.stringify(config || {}));
    if (!cfg.type) cfg.type = "bar";
    if (cfg.type === "scatter") {
      cfg.options = cfg.options || {};
      cfg.options.scales = { x: { type: "linear", position: "bottom" }, y: { type: "linear" } };
    }
    const opts = cfg.options && typeof cfg.options === "object" ? cfg.options : (cfg.options = {});
    opts.responsive = true;
    opts.maintainAspectRatio = false;
    if (!opts.plugins) opts.plugins = {};
    opts.plugins.legend = { display: true, labels: { color: "#9aa4b2", boxWidth: 12 } };
    if (!opts.scales && cfg.type !== "pie" && cfg.type !== "doughnut" && cfg.type !== "polarArea" && cfg.type !== "radar") {
      opts.scales = { x: { ticks: { color: "#9aa4b2" }, grid: { color: "rgba(255,255,255,0.06)" } }, y: { ticks: { color: "#9aa4b2" }, grid: { color: "rgba(255,255,255,0.06)" }, beginAtZero: true } };
    }
    if (title && !(opts.plugins.title && opts.plugins.title.display)) {
      opts.plugins.title = { display: true, text: String(title), color: "#e6edf3" };
    }
    return cfg;
  }

  let _chartInstances = [];

  function renderChartBlocks(container) {
    const nodes = [...container.querySelectorAll(".md-chart-block:not([data-chart-done])")];
    if (!nodes.length) return;
    const run = () => {
      const live = nodes.filter((n) => !n.dataset.chartDone);
      if (!live.length) return;
      live.forEach((node) => {
        node.dataset.chartDone = "1";
        try {
          const parsed = parseChartData(node.dataset.chartSrc || "");
          if (!parsed || !window.Chart) { node.innerHTML = `<div class="chart-fallback muted small">Chart could not be rendered.</div>`; return; }
          const canvas = document.createElement("canvas");
          node.innerHTML = "";
          node.appendChild(canvas);
          const chart = new window.Chart(canvas, chartConfigFor(parsed.config.type, parsed.config, parsed.title));
          _chartInstances.push(chart);
        } catch {
          node.innerHTML = `<div class="chart-fallback muted small">Chart could not be rendered.</div>`;
        }
      });
    };
    if (window.Chart) run();
    else loadScriptOnce("/static/vendor/chart.umd.min.js").then(run).catch(() => {});
  }

  Object.assign(Agy, {
    formatInline,
    stripMarkdownPreview,
    renderMarkdown,
    enhanceRenderedMarkdown,
    parseChartData,
    chartConfigFor,
  });
})();
