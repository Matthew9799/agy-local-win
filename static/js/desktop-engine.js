/* Built-in local llama.cpp engine panel, Hugging Face GGUF manager, and probed model pills */
(() => {
  "use strict";
  const Agy = (window.Agy = window.Agy || {});

  let _dlPollTimer = null;

  function cleanModelDisplayName(raw) {
    const t = String(raw || "").trim();
    if (!t) return "";
    const isFilePath =
      t.includes("\\") ||
      t.startsWith("/") ||
      (t.length >= 3 && t[1] === ":") ||
      t.toLowerCase().endsWith(".gguf");
    if (!isFilePath) return t;
    const base = t.split(/[/\\]/).pop() || t;
    return base.replace(/\.gguf$/i, "");
  }

  function renderProbedModelPills(models) {
    const { $ } = Agy;
    const wrap = $("conn-probed-models");
    if (!wrap) return;
    wrap.innerHTML = "";
    const list = Array.isArray(models)
      ? models.map((m) => String(m || "").trim()).filter(Boolean)
      : [];
    if (!list.length) {
      wrap.classList.add("hidden");
      return;
    }
    wrap.classList.remove("hidden");
    const curVal = ($("conn-model")?.value || "").trim();
    for (const m of list.slice(0, 12)) {
      const btn = document.createElement("button");
      btn.type = "button";
      const clean = cleanModelDisplayName(m);
      const isSelected =
        curVal === m ||
        (curVal && curVal !== "auto" && cleanModelDisplayName(curVal) === clean);
      btn.className = `btn btn-xs ${isSelected ? "btn-primary" : "btn-ghost"}`;
      btn.title = m;
      btn.textContent = clean;
      btn.addEventListener("click", () => {
        if ($("conn-model")) $("conn-model").value = m;
        renderProbedModelPills(list);
      });
      wrap.appendChild(btn);
    }
  }

  /* Render the REAL llama.cpp --device choices via the installed server's
     --list-devices. Windows positional indexes are NOT valid device names. */
  function renderGpuList(status) {
    const { $, api, escapeHtml } = Agy;
    const wrap = $("eng-gpu-list");
    if (!wrap) return;
    const cur = (status?.device || "").trim();
    const curId = cur.split(",")[0]?.trim() || "";
    api("/api/engine/devices")
      .then((res) => {
        if (!res.ok) {
          wrap.innerHTML = `<div class="muted tiny">${escapeHtml(res.error || "No devices available — install the engine first.")}</div>`;
          return;
        }
        const devices = Array.isArray(res.devices) ? res.devices : [];
        if (!devices.length) {
          wrap.innerHTML = '<div class="muted tiny">No devices reported by llama-server.</div>';
          return;
        }
        wrap.innerHTML = "";
        const addRow = (devId, label, isSel, onUse) => {
          const row = document.createElement("div");
          row.className = "ops-row";
          row.innerHTML = `<span class="truncate" title="${escapeHtml(label)}"><strong>${escapeHtml(label)}</strong>${isSel ? ' <span class="pill-badge">Active</span>' : ""}</span><button type="button" class="btn ${isSel ? "btn-primary" : "btn-ghost"} btn-xs">Use</button>`;
          row.querySelector("button").addEventListener("click", onUse);
          wrap.appendChild(row);
        };
        for (const entry of devices) {
          const devId = String(entry).split(",")[0].trim();
          const isSel = curId !== "" && devId === curId;
          addRow(devId, String(entry), isSel, () => {
            if ($("eng-device-input")) $("eng-device-input").value = devId;
            loadDesktopEnginePanel();
          });
        }
        addRow("", "All devices (offload everywhere)", curId === "", () => {
          if ($("eng-device-input")) $("eng-device-input").value = "";
          loadDesktopEnginePanel();
        });
      })
      .catch((e) => {
        wrap.innerHTML = `<div class="muted tiny">Device probe failed: ${escapeHtml(e.message || "unavailable")}</div>`;
      });
  }

  function renderDesktopModels(modelsData, presetsData, activePath) {
    const { $, api, escapeHtml, showToast, refreshStatus } = Agy;
    const activeLbl = $("models-active-label");
    if (activeLbl) {
      activeLbl.textContent = activePath
        ? `Selected GGUF: ${activePath}`
        : "No local GGUF model selected yet — download a preset or search Hugging Face below.";
    }

    const listEl = $("local-models-list");
    if (listEl) {
      const models = modelsData?.models || [];
      listEl.innerHTML = "";
      if (!models.length) {
        listEl.innerHTML =
          '<div class="muted tiny">No .gguf files found in local models directory yet.</div>';
      } else {
        for (const m of models) {
          const isSel =
            activePath && (activePath === m.path || activePath.endsWith(m.filename));
          const row = document.createElement("div");
          row.className = "ops-row";
          row.innerHTML = `<span class="truncate" title="${escapeHtml(m.path)}"><strong>${escapeHtml(m.filename)}</strong> <span class="muted tiny">(${m.size_gib} GiB)</span>${isSel ? ' <span class="pill-badge">Selected</span>' : ""}</span><div class="inline-row" style="gap:4px;"><button type="button" class="btn btn-ghost btn-xs btn-m-sel">Select</button><button type="button" class="btn btn-primary btn-xs btn-m-load">Load</button></div>`;
          row.querySelector(".btn-m-sel").addEventListener("click", async () => {
            await api("/api/models/select", {
              method: "POST",
              body: JSON.stringify({ path: m.path, load: false }),
            });
            showToast(`Selected ${m.filename}`);
            loadDesktopEnginePanel();
            refreshStatus?.();
          });
          row.querySelector(".btn-m-load").addEventListener("click", async () => {
            try {
              showToast(`Loading ${m.filename}…`, 5000);
              await api("/api/models/select", {
                method: "POST",
                body: JSON.stringify({ path: m.path, load: true }),
              });
              showToast(`Loaded ${m.filename}`);
              loadDesktopEnginePanel();
              refreshStatus?.();
            } catch (e) {
              showToast(e.message, 5000);
            }
          });
          listEl.appendChild(row);
        }
      }
    }

    const dlEl = $("model-downloads-list");
    const downloads = modelsData?.downloads || [];
    if (dlEl) {
      if (!downloads.length) {
        dlEl.classList.add("hidden");
      } else {
        dlEl.classList.remove("hidden");
        dlEl.innerHTML = "";
        let anyActive = false;
        for (const d of downloads) {
          if (d.status === "downloading") anyActive = true;
          const row = document.createElement("div");
          row.className = "ops-row";
          const mb = (d.downloaded_bytes / (1024 * 1024)).toFixed(1);
          const totMb = d.total_bytes
            ? ` / ${(d.total_bytes / (1024 * 1024)).toFixed(1)} MB`
            : "";
          row.innerHTML = `<span class="truncate">${escapeHtml(d.filename)} · <span class="muted tiny">${escapeHtml(d.status)} (${d.percent}% · ${mb}${totMb})</span>${d.error ? ` <span class="error-text tiny">${escapeHtml(d.error)}</span>` : ""}</span>`;
          dlEl.appendChild(row);
        }
        if (anyActive && !_dlPollTimer) {
          _dlPollTimer = setTimeout(async () => {
            _dlPollTimer = null;
            try {
              const fresh = await api("/api/models");
              const eng = await api("/api/engine/status");
              renderDesktopModels(fresh, presetsData, eng.model_path || "");
            } catch {}
          }, 1200);
        }
      }
    }

    const preEl = $("model-presets-list");
    if (preEl && presetsData?.presets) {
      preEl.innerHTML = "";
      for (const p of presetsData.presets) {
        const row = document.createElement("div");
        row.className = "ops-row";
        row.innerHTML = `<span class="truncate"><strong>${escapeHtml(p.name)}</strong> <span class="muted tiny">${p.size_gib} GiB · ${escapeHtml(p.quant)}</span></span><button type="button" class="btn btn-ghost btn-xs btn-pre-dl">Download</button>`;
        row.querySelector(".btn-pre-dl").addEventListener("click", async () => {
          await startModelDownload(p.repo_id, p.filename);
        });
        preEl.appendChild(row);
      }
    }
  }

  async function startModelDownload(repoId, filename) {
    const { api, showToast } = Agy;
    if (!repoId || !filename) {
      showToast("Enter both Hugging Face repo ID and GGUF filename", 3500);
      return;
    }
    try {
      await api("/api/models/download", {
        method: "POST",
        body: JSON.stringify({ repo_id: repoId, filename }),
      });
      showToast(`Downloading ${filename}…`, 4500);
      loadDesktopEnginePanel();
    } catch (e) {
      showToast(e.message, 4500);
    }
  }

  async function loadDesktopEnginePanel() {
    const { $, api } = Agy;
    const blk = $("desktop-engine-block");
    if (!blk) return;
    try {
      const [res, modelsRes, presetsRes] = await Promise.all([
        api("/api/engine/status"),
        api("/api/models").catch(() => ({ models: [], downloads: [] })),
        api("/api/models/presets").catch(() => ({ presets: [] })),
      ]);
      blk.classList.remove("hidden");
      const badge = $("eng-status-badge");
      if (badge) {
        badge.textContent = res.healthy
          ? `Running (PID ${res.pid || "ext"})`
          : res.installed
          ? "Installed · Standby"
          : "Not Installed";
      }
      const info = $("eng-dir-info");
      if (info) {
        info.textContent = `Config: ${res.config_path || "config.json"} · Binary: ${res.binary_path || "(auto-install ready)"}`;
      }
      if ($("eng-backend-select") && res.backend) {
        $("eng-backend-select").value = res.backend;
      }
      if ($("eng-ctx-size") && res.ctx_size) {
        $("eng-ctx-size").value = String(res.ctx_size);
      }
      if ($("eng-idle-unload") && res.idle_unload_minutes != null) {
        $("eng-idle-unload").value = String(res.idle_unload_minutes);
      }
      if ($("eng-lazy-load") && res.lazy_load != null) {
        $("eng-lazy-load").checked = Boolean(res.lazy_load);
      }
      if ($("eng-device-input")) {
        $("eng-device-input").value = res.device || "";
      }
      renderGpuList(res);
      // v2.6.0: slot-caching / golden-prefill / cram controls mirror the
      // engine config fields surfaced on /api/engine/status.
      if ($("eng-cram-mib")) {
        $("eng-cram-mib").value = String(res.cache_ram_mib ?? 4096);
      }
      if ($("eng-golden-prefill")) {
        $("eng-golden-prefill").checked = Boolean(res.golden_prefill ?? true);
      }
      if ($("eng-golden-blocking")) {
        $("eng-golden-blocking").checked = Boolean(res.golden_blocking ?? true);
      }
      if ($("eng-slot-caching")) {
        $("eng-slot-caching").checked = Boolean(res.slot_caching ?? true);
      }
      renderDesktopModels(modelsRes, presetsRes, res.model_path || "");
    } catch {
      blk.classList.add("hidden");
    }
  }

  function wireDesktopEngineEvents() {
    const { $, api, escapeHtml, showToast, refreshStatus } = Agy;

    $("btn-models-refresh")?.addEventListener("click", loadDesktopEnginePanel);
    $("btn-hf-search")?.addEventListener("click", async () => {
      const q = $("hf-search-input")?.value.trim() || "qwen3 gguf";
      const resBox = $("hf-search-results");
      try {
        const data = await api(`/api/models/search?q=${encodeURIComponent(q)}`);
        if (!resBox) return;
        resBox.classList.remove("hidden");
        resBox.innerHTML = "";
        for (const r of (data.repos || []).slice(0, 8)) {
          const row = document.createElement("div");
          row.className = "ops-row";
          row.innerHTML = `<span class="truncate">${escapeHtml(r.id)} <span class="muted tiny">(${r.downloads || 0} dl)</span></span><button type="button" class="btn btn-ghost btn-xs">Browse GGUFs</button>`;
          row.querySelector("button").addEventListener("click", () => {
            if ($("hf-repo-input")) $("hf-repo-input").value = r.id;
            $("btn-hf-browse-files")?.click();
          });
          resBox.appendChild(row);
        }
        if (!(data.repos || []).length) {
          resBox.innerHTML = '<div class="muted tiny">No repositories found.</div>';
        }
      } catch (e) {
        showToast(e.message, 4500);
      }
    });

    $("btn-hf-browse-files")?.addEventListener("click", async () => {
      const repo = $("hf-repo-input")?.value.trim();
      if (!repo) {
        showToast("Enter a Hugging Face repo ID first", 3000);
        return;
      }
      const resBox = $("hf-search-results");
      try {
        const data = await api(`/api/models/repo-files?repo=${encodeURIComponent(repo)}`);
        if (!resBox) return;
        resBox.classList.remove("hidden");
        resBox.innerHTML = "";
        for (const f of (data.files || []).slice(0, 12)) {
          const row = document.createElement("div");
          row.className = "ops-row";
          row.innerHTML = `<span class="truncate">${escapeHtml(f.filename)} <span class="muted tiny">(${f.size_gib} GiB)</span></span><button type="button" class="btn btn-primary btn-xs">Download</button>`;
          row.querySelector("button").addEventListener("click", () => {
            if ($("hf-file-input")) $("hf-file-input").value = f.filename;
            startModelDownload(repo, f.filename);
          });
          resBox.appendChild(row);
        }
        if (!(data.files || []).length) {
          resBox.innerHTML = '<div class="muted tiny">No .gguf files in repository.</div>';
        }
      } catch (e) {
        showToast(e.message, 4500);
      }
    });

    $("btn-hf-download")?.addEventListener("click", () => {
      startModelDownload(
        $("hf-repo-input")?.value.trim(),
        $("hf-file-input")?.value.trim()
      );
    });

    $("btn-eng-start")?.addEventListener("click", async () => {
      try {
        showToast("Loading llama-server…", 5000);
        await api("/api/engine/start", { method: "POST" });
        showToast("Engine loaded & ready");
        loadDesktopEnginePanel();
        refreshStatus?.();
      } catch (e) {
        showToast(e.message, 5000);
      }
    });

    $("btn-eng-save")?.addEventListener("click", async () => {
      try {
        const cfgRes = await api("/api/engine/config");
        const eng = cfgRes.engine || {};
        eng.backend = $("eng-backend-select")?.value || "auto";
        eng.device = ($("eng-device-input")?.value || "").trim();
        eng.ctx_size = parseInt($("eng-ctx-size")?.value || "65536", 10) || 65536;
        eng.idle_unload_minutes =
          parseInt($("eng-idle-unload")?.value || "30", 10) || 0;
        eng.lazy_load = Boolean($("eng-lazy-load")?.checked);
        // v2.6.0: persist the slot-caching toggles + cram budget into config.json.
        eng.slot_caching = Boolean($("eng-slot-caching")?.checked);
        eng.golden_prefill = Boolean($("eng-golden-prefill")?.checked);
        // v2.7.0: block-send-until-prefill-ready toggle.
        eng.golden_blocking = Boolean($("eng-golden-blocking")?.checked);
        eng.cache_ram_mib = parseInt($("eng-cram-mib")?.value || "4096", 10) || 0;
        const r = await api("/api/engine/config", {
          method: "PUT",
          body: JSON.stringify({ engine: eng }),
        });
        showToast(
          r.restarted
            ? "Saved config.json & restarted llama-server"
            : "Saved config.json"
        );
        loadDesktopEnginePanel();
      } catch (e) {
        showToast(e.message, 4500);
      }
    });

    $("btn-eng-restart")?.addEventListener("click", async () => {
      try {
        await api("/api/engine/restart", { method: "POST" });
        showToast("Engine restarted");
        loadDesktopEnginePanel();
      } catch (e) {
        showToast(e.message, 4500);
      }
    });

    $("btn-eng-stop")?.addEventListener("click", async () => {
      try {
        await api("/api/engine/stop", { method: "POST" });
        showToast("Engine unloaded");
        loadDesktopEnginePanel();
        refreshStatus?.();
      } catch (e) {
        showToast(e.message, 4500);
      }
    });

    $("btn-eng-optimize")?.addEventListener("click", async () => {
      try {
        const r = await api("/api/optimize", { method: "POST" });
        showToast(
          `Applied ${r.recommended?.backend || "optimal"} profile (${r.recommended?.ctx_size || 65536} ctx)`
        );
        loadDesktopEnginePanel();
      } catch (e) {
        showToast(e.message, 4500);
      }
    });

    $("btn-eng-install")?.addEventListener("click", async () => {
      try {
        showToast("Downloading latest llama.cpp + dependencies…", 6000);
        const r = await api("/api/engine/install", {
          method: "POST",
          body: JSON.stringify({
            backend: $("eng-backend-select")?.value || "auto",
          }),
        });
        showToast(`Installed llama-server at ${r.binary_path}`);
        loadDesktopEnginePanel();
      } catch (e) {
        showToast(e.message, 5000);
      }
    });
  }

  Object.assign(Agy, {
    renderProbedModelPills,
    loadDesktopEnginePanel,
    wireDesktopEngineEvents,
  });
})();
