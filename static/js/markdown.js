/* Markdown rendering & progressive enhancement (code copy, hljs, mermaid) */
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
      codeBlocks.push({ lang: (lang || "text").toLowerCase(), code });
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
      if (blk.lang === "mermaid") {
        return `<div class="mermaid-wrap"><div class="mermaid">${escapeHtml(blk.code)}</div></div>`;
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
  }

  Object.assign(Agy, {
    formatInline,
    stripMarkdownPreview,
    renderMarkdown,
    enhanceRenderedMarkdown,
  });
})();
