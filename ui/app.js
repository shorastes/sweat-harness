(() => {
  const $ = (id) => document.getElementById(id);

  const state = {
    status: null,
    sessions: [],
    profiles: [],
    telemetry: [],
    images: [],
    probedRouters: {},
    latestSnapshot: null,
    latestContext: null,
  };

  const VIEW_TITLES = {
    deck: "Command Deck",
    swarm: "Universal Swarm",
    xray: "X-Ray & Telemetry",
    workers: "Workers & Routers",
    forge: "Instruction Forge (/harness)",
    multimodal: "Multimodal Bridge (sweat-mcp-image)",
  };

  function toast(title, detail = "", ok = true) {
    const el = document.createElement("div");
    el.className = `toast ${ok ? "ok" : ""}`;
    el.innerHTML = `<div class="toast-title">${esc(title)}</div>${detail ? `<div class="toast-detail mono">${esc(detail)}</div>` : ""}`;
    $("toast-root").appendChild(el);
    setTimeout(() => el.remove(), 4500);
  }

  function esc(s) {
    return String(s ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  async function api(path, opts = {}) {
    const init = {
      method: opts.method || "GET",
      headers: { "Content-Type": "application/json" },
    };
    if (opts.body !== undefined) init.body = JSON.stringify(opts.body);
    const resp = await fetch(path, init);
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok || data.ok === false) {
      throw new Error(data.error || `HTTP ${resp.status}`);
    }
    return data;
  }

  function switchView(name) {
    document.querySelectorAll(".nav-item").forEach((b) => {
      b.classList.toggle("active", b.dataset.view === name);
    });
    document.querySelectorAll(".view").forEach((v) => {
      v.classList.toggle("active", v.id === `view-${name}`);
    });
    $("view-title").textContent = VIEW_TITLES[name] || "Sweat Harness";
  }

  async function loadAll() {
    try {
      const [st, sess, prof, tel, imgs] = await Promise.all([
        api("/api/status"),
        api("/api/sessions"),
        api("/api/profiles"),
        api("/api/telemetry"),
        api("/api/images"),
      ]);
      state.status = st;
      state.sessions = sess.sessions || [];
      state.profiles = prof.profiles || [];
      state.telemetry = tel.telemetry || [];
      state.images = imgs.images || [];
      state.probedRouters = st.probed_routers || {};
      renderAll();
    } catch (err) {
      toast("Failed to load Sweat Harness state", err.message, false);
    }
  }

  function renderAll() {
    const st = state.status;
    if (!st) return;
    const m = st.manifest || {};

    $("workspace-meta").textContent = `${st.workdir} · manifest: ${st.manifest_path}`;
    $("proxy-endpoint").textContent = `${st.bind_url}/v1`;
    $("proxy-env-snippet").textContent =
      `# Route any CLI agent through Sweat Harness Local Proxy\n` +
      `export OPENAI_BASE_URL="${st.bind_url}/v1"\n` +
      `export ANTHROPIC_BASE_URL="${st.bind_url}"\n\n` +
      `# OpenAI SSE Streaming\n` +
      `curl -N ${st.bind_url}/v1/chat/completions -H "Content-Type: application/json" \\\n` +
      `  -d '{"model":"auto","stream":true,"messages":[{"role":"user","content":"git status summary"}]}'`;

    const chain = (m.routing && m.routing.default_chain) || [];
    $("active-chain-chip").textContent = `chain: ${chain.join(" → ") || "default"}`;

    const swarm = m.swarm || {};
    $("swarm-config-chip").textContent = `orchestrator: ${swarm.orchestrator || "auto"} · isolation: ${swarm.isolation || "git-worktree"}`;

    $("badge-sessions").textContent = String(state.sessions.length);
    $("badge-telemetry").textContent = String(state.telemetry.length);
    $("badge-workers").textContent = String(Object.keys(m.workers || {}).length);
    $("badge-profiles").textContent = String(state.profiles.length);
    $("badge-images").textContent = String(state.images.length);

    // Populate profile dropdown
    const profSel = $("run-profile");
    const prevProf = profSel.value;
    profSel.innerHTML = state.profiles
      .map((p) => `<option value="${esc(p.id)}">${esc(p.name)} (${esc(p.area)})</option>`)
      .join("");
    if (prevProf) profSel.value = prevProf;

    // Populate worker dropdown
    const workSel = $("run-worker");
    const prevW = workSel.value;
    const workerKeys = Object.keys(m.workers || {});
    workSel.innerHTML =
      `<option value="">Auto-Failover Chain (${esc(chain.join(" → "))})</option>` +
      workerKeys
        .map((k) => {
          const w = m.workers[k];
          return `<option value="${esc(k)}">${esc(k)} [${esc(w.type)}] ${esc(w.model || w.command || "")}</option>`;
        })
        .join("");
    if (prevW) workSel.value = prevW;

    // Populate image workers
    const imgSel = $("img-worker");
    const imgWorkers = (m.image_workers && Object.entries(m.image_workers).filter(([k]) => k !== "default")) || [];
    imgSel.innerHTML = imgWorkers
      .map(([k, w]) => `<option value="${esc(k)}">${esc(k)} (${esc(w.provider)} / ${esc(w.model)})</option>`)
      .join("");

    renderSessions();
    renderWorkers(m);
    renderProbedModels();
    renderProfiles();
    renderTelemetry();
    renderContextXRay();
    renderGallery();
  }

  function renderSessions() {
    const el = $("sessions-list");
    if (!state.sessions.length) {
      el.innerHTML = `<div class="muted">No durable sessions yet. Run a prompt above to start.</div>`;
      return;
    }
    el.innerHTML = state.sessions
      .slice(0, 15)
      .map((s) => {
        const snapBtn =
          s.snapshots && s.snapshots.length
            ? `<button class="btn btn-ghost btn-sm" data-rollback="${esc(s.snapshots[0])}">Rollback</button>`
            : "";
        return `<div class="item-row">
          <div>
            <div><strong>${esc(s.title || s.id)}</strong> <span class="chip mono">${esc(s.status)}</span></div>
            <div class="muted mono">${esc(s.id)} · ${esc(s.failover_timeline || "idle")} · ${s.total_prompt_tokens + s.total_completion_tokens} tok</div>
          </div>
          <div>${snapBtn}</div>
        </div>`;
      })
      .join("");

    el.querySelectorAll("[data-rollback]").forEach((btn) => {
      btn.addEventListener("click", () => performRollback(btn.dataset.rollback));
    });
  }

  function renderWorkers(m) {
    const el = $("workers-list");
    const workers = Object.entries(m.workers || {});
    if (!workers.length) {
      el.innerHTML = `<div class="muted">No workers configured in sweat.yaml.</div>`;
      return;
    }
    el.innerHTML = workers
      .map(([id, w]) => {
        const detail = w.type === "cli-bridge" ? `${w.command || ""} ${(w.args || []).join(" ")}` : `${w.model || "auto"} via ${w.router || w.base_url || "direct"}`;
        return `<div class="item-row">
          <div>
            <div><strong class="mono">${esc(id)}</strong> <span class="chip chip-blood mono">${esc(w.type)}</span> ${w.role ? `<span class="chip mono">${esc(w.role)}</span>` : ""}</div>
            <div class="muted mono">${esc(detail)}</div>
          </div>
          <span class="chip mono">${w.enabled === false ? "disabled" : "ready"}</span>
        </div>`;
      })
      .join("");
  }

  function renderProbedModels() {
    const el = $("probed-models-list");
    const q = ($("model-filter").value || "").trim().toLowerCase();
    const entries = Object.values(state.probedRouters || {});
    if (!entries.length) {
      el.innerHTML = `<div class="muted">Click "Smart Probe (0 Tokens)" to discover models from configured routers.</div>`;
      return;
    }
    el.innerHTML = entries
      .map((r) => {
        const filtered = (r.models || []).filter((m) => !q || m.toLowerCase().includes(q));
        const chips = filtered
          .slice(0, 40)
          .map((m) => `<span class="chip mono">${esc(m)}</span>`)
          .join(" ");
        return `<div class="item-row" style="flex-direction:column;align-items:stretch;">
          <div style="display:flex;justify-content:space-between;align-items:center;">
            <div><strong class="mono">${esc(r.router_id)}</strong> <span class="muted mono">${esc(r.base_url)}</span></div>
            <span class="chip mono">${esc(r.provider_format)} · ${(r.models || []).length} models · ${r.elapsed_ms} ms</span>
          </div>
          <div style="display:flex;flex-wrap:wrap;gap:6px;margin-top:8px;">${chips || `<span class="muted mono">${esc(r.error || "No matching models")}</span>`}</div>
        </div>`;
      })
      .join("");
  }

  function renderProfiles() {
    const el = $("profiles-list");
    el.innerHTML = state.profiles
      .map(
        (p) => `<div class="item-row" style="flex-direction:column;align-items:stretch;">
          <div style="display:flex;justify-content:space-between;">
            <strong>${esc(p.name)}</strong>
            <span class="chip ${p.source === "custom" ? "chip-blood" : ""} mono">${esc(p.source)} · ${esc(p.area)}</span>
          </div>
          <div class="muted">${esc(p.description)}</div>
          ${p.attribution ? `<div class="muted mono" style="font-size:10.5px;">${esc(p.attribution)}</div>` : ""}
        </div>`
      )
      .join("");
  }

  function renderTelemetry() {
    $("telemetry-count-label").textContent = `${state.telemetry.length} events`;
    const tb = $("telemetry-tbody");
    tb.innerHTML = state.telemetry
      .slice(0, 60)
      .map(
        (t) => `<tr>
          <td><span class="chip ${t.category === "failover" ? "chip-blood" : ""} mono">${esc(t.category)}</span></td>
          <td class="mono">${esc(t.name)}</td>
          <td class="mono">${esc(t.status)}</td>
          <td class="mono">${t.tokens}</td>
          <td class="mono">${t.elapsed_ms} ms</td>
          <td class="muted mono">${esc(t.detail)}</td>
        </tr>`
      )
      .join("");
  }

  function renderContextXRay() {
    const ctx = state.latestContext;
    const bar = $("context-bar");
    const list = $("context-buckets");
    const colors = ["#DC2626", "#E11D48", "#F97316", "#38BDF8", "#A855F7"];
    if (!ctx) {
      bar.innerHTML = `<div style="width:100%;background:#18181B;"></div>`;
      list.innerHTML = `<div class="muted">Run a session turn to inspect live per-bucket context token attribution.</div>`;
      return;
    }
    $("xray-window-label").textContent = `${ctx.total_tokens} / ${ctx.context_window} tokens (${ctx.utilization_pct.toFixed(1)}%)${ctx.needs_compaction ? " · COMPACTION DUE" : ""}`;
    const total = Math.max(ctx.total_tokens, 1);
    bar.innerHTML = (ctx.buckets || [])
      .map((b, i) => {
        const pct = Math.max((b.tokens / total) * 100, b.tokens > 0 ? 2 : 0);
        return `<div style="width:${pct}%;background:${colors[i % colors.length]};" title="${esc(b.label)}: ${b.tokens} tokens"></div>`;
      })
      .join("");
    list.innerHTML = (ctx.buckets || [])
      .map(
        (b, i) => `<div class="bucket-row mono">
          <span><span style="display:inline-block;width:8px;height:8px;border-radius:50%;background:${colors[i % colors.length]};margin-right:8px;"></span>${esc(b.label)} (${b.count})</span>
          <span>${b.tokens} tok</span>
        </div>`
      )
      .join("");
  }

  function renderGallery() {
    $("gallery-count").textContent = `${state.images.length} assets`;
    const el = $("images-gallery");
    if (!state.images.length) {
      el.innerHTML = `<div class="muted">No images generated yet. Use the form or connect sweat-mcp-image to Claude/Codex/OpenCode.</div>`;
      return;
    }
    el.innerHTML = state.images
      .map(
        (img) => `<div class="gallery-card">
          <img src="/api/image-file?path=${encodeURIComponent(img.output_path)}" alt="${esc(img.prompt)}" />
          <div class="cap">
            <div class="mono">${esc(img.provider)} · ${esc(img.aspect_ratio)}</div>
            <div>${esc(img.prompt.slice(0, 80))}</div>
          </div>
        </div>`
      )
      .join("");
  }

  async function performRollback(treeId) {
    try {
      const res = await api("/api/rollback", { method: "POST", body: { tree_id: treeId } });
      toast("Snapshot Rollback Complete", `Restored ${(res.restored || []).length} file(s) to ${treeId.slice(0, 10)}`);
      loadAll();
    } catch (err) {
      toast("Rollback Failed", err.message, false);
    }
  }

  function connectSSE() {
    const es = new EventSource("/api/events");
    es.addEventListener("connected", () => {
      $("sse-dot").classList.add("online");
      $("sse-status").textContent = "SSE: Live";
    });
    es.onerror = () => {
      $("sse-dot").classList.remove("online");
      $("sse-status").textContent = "SSE: Reconnecting...";
    };
    ["telemetry.recorded", "session.finished", "swarm.finished", "router.probed", "image.generated"].forEach((ev) => {
      es.addEventListener(ev, () => loadAll());
    });
  }

  // Event wiring
  document.querySelectorAll(".nav-item").forEach((b) => {
    b.addEventListener("click", () => switchView(b.dataset.view));
  });

  $("btn-refresh").addEventListener("click", loadAll);
  $("model-filter").addEventListener("input", renderProbedModels);

  $("btn-capture-snapshot").addEventListener("click", async () => {
    try {
      const res = await api("/api/snapshot", { method: "POST", body: {} });
      state.latestSnapshot = res.snapshot.tree_id;
      $("btn-rollback-latest").disabled = false;
      toast("Shadow Snapshot Captured", res.snapshot.tree_id.slice(0, 12));
    } catch (err) {
      toast("Snapshot Error", err.message, false);
    }
  });

  $("btn-rollback-latest").addEventListener("click", () => {
    if (state.latestSnapshot) performRollback(state.latestSnapshot);
  });

  $("btn-probe-all").addEventListener("click", async () => {
    try {
      const res = await api("/api/probe", { method: "POST", body: {} });
      const totalModels = (res.results || []).reduce((acc, r) => acc + (r.models || []).length, 0);
      toast("Zero-Cost Smart Probing Complete", `Probed ${(res.results || []).length} router(s), ${totalModels} model(s) discovered`);
      loadAll();
    } catch (err) {
      toast("Probe Failed", err.message, false);
    }
  });

  $("btn-run-session").addEventListener("click", async () => {
    const prompt = $("run-prompt").value.trim();
    if (!prompt) return toast("Enter a prompt first", "", false);
    const btn = $("btn-run-session");
    btn.disabled = true;
    btn.textContent = "Running...";
    try {
      const data = await api("/api/run", {
        method: "POST",
        body: {
          prompt,
          profile: $("run-profile").value || "default-coder",
          worker: $("run-worker").value || "",
          smart_route: $("run-smart-route").checked,
          auto_approve: $("run-auto-approve").checked,
        },
      });
      const r = data.result;
      $("latest-timeline").textContent = r.failover_timeline || r.status;
      $("latest-meta").textContent = `session: ${r.session_id} · winner: ${r.winner_worker || "none"} (${r.winner_model || "-"}) · snap: ${(r.snapshot_before || "-").slice(0, 10)}`;
      $("latest-output").textContent = r.output || "(empty output)";
      state.latestSnapshot = r.snapshot_before;
      state.latestContext = r.context_usage;
      $("btn-rollback-latest").disabled = !r.snapshot_before;
      renderContextXRay();
      toast(`Session ${r.status}`, r.failover_timeline, r.exit_code === 0);
      loadAll();
    } catch (err) {
      toast("Run Failed", err.message, false);
    } finally {
      btn.disabled = false;
      btn.textContent = "Run Session Turn";
    }
  });

  $("btn-run-swarm").addEventListener("click", async () => {
    const goal = $("swarm-goal").value.trim();
    if (!goal) return toast("Enter a Swarm objective", "", false);
    const btn = $("btn-run-swarm");
    btn.disabled = true;
    btn.textContent = "Orchestrating...";
    $("swarm-status-label").textContent = "Running parallel worktrees...";
    try {
      const data = await api("/api/swarm", {
        method: "POST",
        body: { goal, merge: $("swarm-merge").checked },
      });
      const sw = data.swarm;
      $("swarm-status-label").textContent = `${sw.swarm_id} · ${sw.status} · ${sw.merge_summary}`;
      $("swarm-lanes").innerHTML = (sw.workers || [])
        .map(
          (w) => `<div class="card">
            <div class="card-head">
              <strong class="mono">${esc(w.task_id)} — ${esc(w.title)}</strong>
              <span class="chip ${w.status === "completed" ? "" : "chip-blood"} mono">${esc(w.status)}</span>
            </div>
            <div class="muted mono">${esc(w.isolation_mode)} ${w.branch ? `(${esc(w.branch)})` : ""} · ${esc(w.failover_timeline)}</div>
            <pre class="output-box mono mt-12">${esc(w.output || w.git_diff || "(no output)")}</pre>
          </div>`
        )
        .join("");
      toast("Swarm Completed", sw.merge_summary);
      loadAll();
    } catch (err) {
      toast("Swarm Failed", err.message, false);
    } finally {
      btn.disabled = false;
      btn.textContent = "Launch Parallel Swarm";
    }
  });

  $("btn-save-probe-router").addEventListener("click", async () => {
    const id = $("router-id").value.trim();
    const base_url = $("router-url").value.trim();
    const api_key_env = $("router-key-env").value.trim();
    if (!id || !base_url) return toast("Router ID and Base URL are required", "", false);
    try {
      const res = await api("/api/config/router", {
        method: "POST",
        body: { id, base_url, api_key_env, auto_discover_models: true },
      });
      toast(`Router '${id}' Saved & Probed`, `${(res.probe.models || []).length} models found (${res.probe.provider_format})`);
      $("router-id").value = "";
      $("router-url").value = "";
      $("router-key-env").value = "";
      loadAll();
    } catch (err) {
      toast("Router Error", err.message, false);
    }
  });

  $("btn-forge-profile").addEventListener("click", async () => {
    const id = $("forge-id").value.trim();
    const area = $("forge-area").value;
    const goal = $("forge-goal").value.trim();
    if (!id || !goal) return toast("Profile ID and Mission are required", "", false);
    try {
      const res = await api("/api/forge", { method: "POST", body: { id, area, goal } });
      const out = $("forge-registry-output");
      out.hidden = false;
      out.textContent = `# Saved to ${res.profile.file_path}\n# sweat-registry PR Entry:\n${JSON.stringify(res.registry_entry, null, 2)}`;
      toast(`Forged '${res.profile.id}'`, "Saved to ~/.sweat/profiles/");
      loadAll();
    } catch (err) {
      toast("Forge Failed", err.message, false);
    }
  });

  $("btn-generate-image").addEventListener("click", async () => {
    const prompt = $("img-prompt").value.trim();
    if (!prompt) return toast("Enter an image prompt", "", false);
    const btn = $("btn-generate-image");
    btn.disabled = true;
    btn.textContent = "Generating...";
    try {
      const res = await api("/api/image", {
        method: "POST",
        body: {
          prompt,
          worker: $("img-worker").value,
          aspect_ratio: $("img-aspect").value,
          output_path: $("img-path").value.trim(),
        },
      });
      toast("Image Generated", res.image.output_path);
      loadAll();
    } catch (err) {
      toast("Image Generation Failed", err.message, false);
    } finally {
      btn.disabled = false;
      btn.textContent = "Generate Image";
    }
  });

  connectSSE();
  loadAll();
})();
