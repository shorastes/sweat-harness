(() => {
  const $ = (id) => document.getElementById(id);

  const SLASH_COMMANDS = [
    { name: "/new", desc: "Iniciar uma nova conversa limpa" },
    { name: "/swarm", desc: "Executar tarefa em paralelo via Universal Swarm (git worktree)", args: true },
    { name: "/harness", desc: "Abrir Instruction Forge para forjar perfil de instruções" },
    { name: "/probe", desc: "Smart Probing (0 tokens) em todos os routers configurados" },
    { name: "/undo", desc: "Rollback instantâneo para o último shadow-git snapshot" },
    { name: "/compact", desc: "Compactar histórico da conversa atual" },
    { name: "/image", desc: "Gerar imagem no workspace via sweat-mcp-image", args: true },
    { name: "/cd", desc: "Trocar diretório/projeto ativo do workspace", args: true },
    { name: "/diff", desc: "Abrir painel de Revisão (git diff)" },
    { name: "/files", desc: "Abrir explorador de Arquivos do projeto" },
    { name: "/terminal", desc: "Abrir Terminal integrado do workspace" },
    { name: "/models", desc: "Gerenciar Workers, Routers e modelos descobertos" },
  ];

  const state = {
    status: null,
    sessions: [],
    activeSessionId: null,
    profiles: [],
    telemetry: [],
    images: [],
    files: [],
    diff: null,
    swarmRuns: [],
    latestContext: null,
    running: false,
    swarmMode: false,
    activePanel: "overview",
    previewFilePath: null,
    slashItems: [],
    slashIndex: 0,
  };

  function esc(s) {
    return String(s ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function relTime(ms) {
    if (!ms) return "";
    const diff = Math.max(0, Date.now() - ms);
    const sec = Math.floor(diff / 1000);
    if (sec < 60) return "agora";
    const min = Math.floor(sec / 60);
    if (min < 60) return `${min}m`;
    const hr = Math.floor(min / 60);
    if (hr < 24) return `${hr}h`;
    return `${Math.floor(hr / 24)}d`;
  }

  function toast(title, detail = "", ok = true) {
    const el = document.createElement("div");
    el.className = `toast ${ok ? "ok" : ""}`;
    el.innerHTML = `<div class="toast-title">${esc(title)}</div>${
      detail ? `<div class="toast-detail mono">${esc(detail)}</div>` : ""
    }`;
    $("toast-root").appendChild(el);
    setTimeout(() => el.remove(), 4200);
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

  // Lightweight GitHub-Flavored Markdown renderer (code blocks, inline code, headings, lists, bold)
  function renderMarkdown(raw) {
    const text = String(raw || "");
    const blocks = [];
    const placeholder = text.replace(/```([\w-]*)\n([\s\S]*?)```/g, (_, lang, code) => {
      const idx = blocks.length;
      blocks.push(`<pre><code class="lang-${esc(lang)}">${esc(code.trimEnd())}</code></pre>`);
      return `\u0000CODEBLOCK_${idx}\u0000`;
    });

    const lines = placeholder.split("\n");
    let html = "";
    let inList = false;
    for (const line of lines) {
      const trimmed = line.trim();
      if (trimmed.startsWith("\u0000CODEBLOCK_")) {
        if (inList) { html += "</ul>"; inList = false; }
        const idx = Number(trimmed.replace(/\u0000CODEBLOCK_(\d+)\u0000/, "$1"));
        html += blocks[idx] || "";
        continue;
      }
      if (/^#{1,3}\s+/.test(trimmed)) {
        if (inList) { html += "</ul>"; inList = false; }
        const lvl = trimmed.match(/^(#+)/)[1].length;
        html += `<h${lvl}>${inlineMd(trimmed.slice(lvl + 1))}</h${lvl}>`;
        continue;
      }
      if (/^[-*]\s+/.test(trimmed)) {
        if (!inList) { html += "<ul>"; inList = true; }
        html += `<li>${inlineMd(trimmed.slice(2))}</li>`;
        continue;
      }
      if (inList && trimmed === "") {
        html += "</ul>";
        inList = false;
        continue;
      }
      if (trimmed !== "") {
        html += `<p>${inlineMd(line)}</p>`;
      }
    }
    if (inList) html += "</ul>";
    return html || `<p class="muted-xs">(vazio)</p>`;
  }

  function inlineMd(s) {
    return esc(s)
      .replace(/`([^`]+)`/g, "<code>$1</code>")
      .replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>")
      .replace(/\*([^*]+)\*/g, "<em>$1</em>");
  }

  function activeSession() {
    return state.sessions.find((s) => s.id === state.activeSessionId) || null;
  }

  // ---- DATA LOADERS ----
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
      if (!state.activeSessionId && state.sessions.length > 0) {
        state.activeSessionId = state.sessions[0].id;
      }
      renderWorkspace();
      loadFilesAndDiff();
    } catch (err) {
      toast("Erro ao conectar ao Sweat Harness", err.message, false);
    }
  }

  async function loadFilesAndDiff() {
    const [filesRes, diffRes] = await Promise.allSettled([api("/api/files"), api("/api/diff")]);
    if (filesRes.status === "fulfilled") {
      state.files = filesRes.value.files || [];
      $("insp-files-badge").textContent = String(state.files.filter((f) => !f.is_dir).length);
      renderFilesTree();
    }
    if (diffRes.status === "fulfilled") {
      state.diff = diffRes.value;
      $("insp-diff-badge").textContent = String((state.diff.changed || []).length);
      renderDiffPanel();
    }
  }

  // ---- RENDERING ----
  function renderWorkspace() {
    const st = state.status;
    if (!st) return;
    const m = st.manifest || {};
    const sess = activeSession();

    $("crumb-project-name").textContent = st.project_name || "workspace";
    $("crumb-thread-title").textContent = sess ? sess.title || "Nova conversa" : "Nova conversa";
    $("proxy-short").textContent = `Proxy ${st.bind_url.replace("http://", "")}/v1`;

    $("left-profiles-count").textContent = String(state.profiles.length);
    $("left-workers-count").textContent = String(Object.keys(m.workers || {}).length);
    $("left-images-count").textContent = String(state.images.length);
    $("left-swarm-badge").textContent = (m.swarm && m.swarm.isolation === "git-worktree") ? "WT" : "DIR";
    $("insp-tasks-badge").textContent = String(state.telemetry.length);
    $("insp-swarm-badge").textContent = String(state.swarmRuns.length);

    // Populate Composer worker selector
    const workerSel = $("composer-worker");
    const prevW = workerSel.value;
    const chain = (m.routing && m.routing.default_chain) || [];
    const workerOpts = [
      `<option value="">Auto-Failover (${esc(chain.slice(0, 2).join(" → ") || "chain")})</option>`,
    ];
    Object.entries(m.workers || {}).forEach(([id, w]) => {
      workerOpts.push(`<option value="${esc(id)}">${esc(id)} · ${esc(w.model || w.command || w.type)}</option>`);
    });
    workerSel.innerHTML = workerOpts.join("");
    if (prevW) workerSel.value = prevW;

    // Populate Composer profile selector
    const profSel = $("composer-profile");
    const prevP = profSel.value;
    profSel.innerHTML = state.profiles
      .map((p) => `<option value="${esc(p.id)}">${esc(p.id)}</option>`)
      .join("");
    if (prevP) profSel.value = prevP;

    renderThreadsSidebar();
    renderTimeline();
    renderOverviewPanel();
    renderTelemetryPanel();
    renderSwarmPanel();
  }

  function renderThreadsSidebar() {
    const running = state.sessions.filter((s) => s.status === "running");
    const idle = state.sessions.filter((s) => s.status !== "running");

    $("group-running-wrap").hidden = running.length === 0;
    $("threads-running").innerHTML = running.map((s) => threadItemHtml(s, true)).join("");
    $("threads-idle").innerHTML = idle.length
      ? idle.map((s) => threadItemHtml(s, false)).join("")
      : `<div class="muted-xs" style="padding:6px 9px;">Nenhuma conversa ainda.</div>`;

    document.querySelectorAll(".thread-item").forEach((el) => {
      el.addEventListener("click", (ev) => {
        if (ev.target.closest(".thread-del")) return;
        state.activeSessionId = el.dataset.id;
        renderWorkspace();
      });
    });
    document.querySelectorAll(".thread-del").forEach((btn) => {
      btn.addEventListener("click", async (ev) => {
        ev.stopPropagation();
        await api("/api/sessions/delete", { method: "POST", body: { session_id: btn.dataset.id } });
        if (state.activeSessionId === btn.dataset.id) state.activeSessionId = null;
        loadAll();
      });
    });
  }

  function threadItemHtml(s, isRunning) {
    const active = s.id === state.activeSessionId ? "active" : "";
    return `<div class="thread-item ${active}" data-id="${esc(s.id)}">
      ${isRunning ? `<span class="thread-running-dot"></span>` : ""}
      <span class="thread-title">${esc(s.title || "Nova conversa")}</span>
      <span class="thread-time mono">${relTime(s.updated_at_ms)}</span>
      <button class="thread-del" data-id="${esc(s.id)}" title="Excluir conversa">✕</button>
    </div>`;
  }

  function renderTimeline() {
    const sess = activeSession();
    const msgs = (sess && sess.messages) || [];
    $("empty-stage").hidden = msgs.length > 0 || state.running;
    const list = $("messages-list");
    const dots = $("turn-dots");

    let html = "";
    let dotCount = 0;

    for (let i = 0; i < msgs.length; i++) {
      const m = msgs[i];
      if (m.role === "user") {
        dotCount++;
        html += `<div class="msg-user-wrap" id="turn-${dotCount}">
          <div class="msg-user-pill">${esc(m.content)}</div>
        </div>`;
      } else if (m.role === "assistant") {
        const isLast = i === msgs.length - 1;
        const timeline = sess.failover_timeline || "completed";
        const snap = sess.snapshots && sess.snapshots.length ? sess.snapshots[0] : "";
        const attemptsHtml = (sess.attempts || [])
          .map(
            (a) => `<div class="mono">• [${esc(a.status)}] ${esc(a.worker_id)} (${esc(a.model)}) · ${a.elapsed_ms}ms · ${a.prompt_tokens + a.completion_tokens} tok${a.error_message ? ` — ${esc(a.error_message)}` : ""}</div>`
          )
          .join("");
        html += `<div class="msg-assistant">
          ${isLast && (sess.attempts || []).length ? `<details class="turn-trace">
            <summary>▸ Executado via <span class="mono">${esc(timeline)}</span> · ${(sess.total_prompt_tokens || 0) + (sess.total_completion_tokens || 0)} tok</summary>
            <div class="turn-trace-body">${attemptsHtml}</div>
          </details>` : ""}
          <div class="md-body">${renderMarkdown(m.content)}</div>
          <div class="msg-actions">
            <button class="msg-act-btn" data-copy-idx="${i}">Copiar</button>
            ${snap ? `<button class="msg-act-btn danger" data-undo-snap="${esc(snap)}">Desfazer snapshot</button>` : ""}
            <button class="msg-act-btn" data-open-xray="1">Raio-X</button>
            <span class="mono">${relTime(m.created_at_ms)}</span>
          </div>
        </div>`;
      } else if (m.role === "tool" || m.role === "system") {
        html += `<details class="turn-trace">
          <summary>▸ ${m.role === "tool" ? `Ferramenta: ${esc(m.tool_name || "tool")}` : "Atualização do Harness"}</summary>
          <div class="turn-trace-body mono">${esc(m.content.slice(0, 1200))}</div>
        </details>`;
      }
    }

    if (state.running) {
      html += `<div class="working-line">
        <span class="spinner-dot"></span>
        <span>${state.swarmMode ? "Orquestrando Universal Swarm em worktrees paralelos..." : "Trabalhando com Auto-Failover & Snapshot ativo..."}</span>
      </div>`;
    }

    list.innerHTML = html;

    // Render subtle vertical turn dots (like Antigravity print)
    dots.innerHTML = Array.from({ length: Math.min(dotCount, 18) }, (_, idx) => {
      const n = idx + 1;
      return `<div class="turn-dot ${n === dotCount ? "active" : ""}" data-jump="turn-${n}" title="Ir para turno ${n}"></div>`;
    }).join("");
    dots.querySelectorAll("[data-jump]").forEach((d) => {
      d.addEventListener("click", () => {
        const target = $(d.dataset.jump);
        if (target) target.scrollIntoView({ behavior: "smooth", block: "start" });
      });
    });

    list.querySelectorAll("[data-copy-idx]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const msg = msgs[Number(btn.dataset.copyIdx)];
        if (msg && navigator.clipboard) {
          navigator.clipboard.writeText(msg.content);
          toast("Copiado para a área de transferência");
        }
      });
    });
    list.querySelectorAll("[data-undo-snap]").forEach((btn) => {
      btn.addEventListener("click", () => rollbackSnapshot(btn.dataset.undoSnap));
    });
    list.querySelectorAll("[data-open-xray]").forEach((btn) => {
      btn.addEventListener("click", () => selectInspectorPanel("overview"));
    });

    const sc = $("timeline-scroll");
    sc.scrollTop = sc.scrollHeight;
  }

  function renderOverviewPanel() {
    const m = (state.status && state.status.manifest) || {};
    const chain = (m.routing && m.routing.default_chain) || [];
    $("overview-chain").innerHTML = chain.length
      ? chain.map((w) => `<span class="chain-pill">${esc(w)}</span>`).join("<span>→</span>")
      : `<span class="muted-xs">Sem cadeia configurada</span>`;

    const sess = activeSession();
    const snaps = (sess && sess.snapshots) || [];
    $("overview-snapshots").innerHTML = snaps.length
      ? snaps.slice(-3).reverse().map((s) => `<div>• ${esc(s.slice(0, 12))}</div>`).join("")
      : "Nenhum snapshot capturado ainda.";

    const ctx = state.latestContext;
    const colors = ["#DC2626", "#E11D48", "#F97316", "#38BDF8", "#A855F7"];
    if (!ctx) {
      $("insp-tokens-badge").textContent = sess
        ? String((sess.total_prompt_tokens || 0) + (sess.total_completion_tokens || 0))
        : "0";
      $("xray-pct").textContent = "pronto";
      $("xray-bar").innerHTML = `<div style="width:100%;background:#18181D;"></div>`;
      $("xray-buckets").innerHTML = `<div class="muted-xs">Envie uma mensagem para medir tokens por categoria.</div>`;
      return;
    }
    $("insp-tokens-badge").textContent = String(ctx.total_tokens);
    $("xray-pct").textContent = `${ctx.utilization_pct.toFixed(1)}%`;
    const total = Math.max(ctx.total_tokens, 1);
    $("xray-bar").innerHTML = (ctx.buckets || [])
      .map((b, i) => `<div style="width:${Math.max((b.tokens / total) * 100, b.tokens ? 3 : 0)}%;background:${colors[i % colors.length]};"></div>`)
      .join("");
    $("xray-buckets").innerHTML = (ctx.buckets || [])
      .map((b, i) => `<div class="ctx-bucket-row mono">
        <span><span style="display:inline-block;width:6px;height:6px;border-radius:50%;background:${colors[i % colors.length]};margin-right:6px;"></span>${esc(b.label)}</span>
        <span>${b.tokens}</span>
      </div>`)
      .join("");
  }

  function renderDiffPanel() {
    if (!state.diff) return;
    $("diff-branch").textContent = `git · ${state.diff.branch || "no-git"}`;
    const changed = state.diff.changed || [];
    $("diff-files-list").innerHTML = changed.length
      ? changed.map((c) => `<div class="file-row mono"><span style="color:#FCA5A5;">${esc(c.code)}</span> ${esc(c.path)}</div>`).join("")
      : `<div class="muted-xs">Working tree limpo.</div>`;

    const raw = state.diff.diff || "";
    if (!raw.trim()) {
      $("diff-viewer").textContent = "Sem alterações pendentes no workspace.";
      return;
    }
    $("diff-viewer").innerHTML = raw
      .split("\n")
      .map((line) => {
        if (line.startsWith("+") && !line.startsWith("+++")) return `<span class="diff-add">${esc(line)}</span>`;
        if (line.startsWith("-") && !line.startsWith("---")) return `<span class="diff-del">${esc(line)}</span>`;
        if (line.startsWith("@@")) return `<span class="diff-hunk">${esc(line)}</span>`;
        return esc(line);
      })
      .join("\n");
  }

  function renderFilesTree() {
    const q = ($("files-filter").value || "").trim().toLowerCase();
    const list = state.files
      .filter((f) => !f.is_dir && (!q || f.path.toLowerCase().includes(q)))
      .slice(0, 140);
    $("files-tree").innerHTML = list.length
      ? list.map((f) => `<button class="file-row mono" data-open-file="${esc(f.path)}">${esc(f.path)}</button>`).join("")
      : `<div class="muted-xs">Nenhum arquivo encontrado.</div>`;
    $("files-tree").querySelectorAll("[data-open-file]").forEach((btn) => {
      btn.addEventListener("click", () => openFilePreview(btn.dataset.openFile));
    });
  }

  async function openFilePreview(path) {
    try {
      const res = await api(`/api/file?path=${encodeURIComponent(path)}`);
      state.previewFilePath = path;
      $("file-preview-wrap").hidden = false;
      $("file-preview-name").textContent = path;
      $("file-preview-content").textContent = res.content;
    } catch (err) {
      toast("Erro ao ler arquivo", err.message, false);
    }
  }

  function renderSwarmPanel() {
    const el = $("insp-swarm-lanes");
    if (!state.swarmRuns.length) {
      el.innerHTML = `<div class="muted-xs">Nenhum Swarm executado nesta sessão. Ative ⚡ Swarm no compositor ou digite /swarm.</div>`;
      return;
    }
    const latest = state.swarmRuns[0];
    el.innerHTML = (latest.workers || [])
      .map(
        (w) => `<div class="modal-card">
          <div class="panel-title">
            <span class="mono">${esc(w.task_id)}</span>
            <span class="muted-xs mono">${esc(w.status)}</span>
          </div>
          <div class="muted-xs">${esc(w.title)}</div>
          <div class="muted-xs mono">${esc(w.isolation_mode)} · ${esc(w.failover_timeline)}</div>
        </div>`
      )
      .join("");
  }

  function renderTelemetryPanel() {
    const el = $("insp-telemetry-feed");
    if (!state.telemetry.length) {
      el.innerHTML = `<div class="muted-xs">Sem eventos recentes.</div>`;
      return;
    }
    el.innerHTML = state.telemetry
      .slice(0, 25)
      .map(
        (t) => `<div class="file-row mono" title="${esc(t.detail)}">
          <span style="color:${t.category === "failover" ? "#FCA5A5" : "#A1A1AA"};">[${esc(t.category)}]</span> ${esc(t.name)} · ${t.elapsed_ms}ms
        </div>`
      )
      .join("");
  }

  // ---- ACTIONS ----
  function selectInspectorPanel(name) {
    state.activePanel = name;
    $("right-rail").classList.remove("collapsed");
    document.querySelectorAll(".insp-row").forEach((r) => r.classList.toggle("active", r.dataset.panel === name));
    document.querySelectorAll(".insp-panel").forEach((p) => p.classList.toggle("active", p.id === `panel-${name}`));
    if (name === "review" || name === "files") loadFilesAndDiff();
  }

  async function createNewThread() {
    try {
      const res = await api("/api/sessions/new", {
        method: "POST",
        body: { profile: $("composer-profile").value || "default-coder" },
      });
      state.activeSessionId = res.session.id;
      await loadAll();
      $("composer-input").focus();
    } catch (err) {
      toast("Erro ao criar conversa", err.message, false);
    }
  }

  async function rollbackSnapshot(treeId) {
    try {
      const res = await api("/api/rollback", { method: "POST", body: { tree_id: treeId } });
      toast("Rollback concluído", `${(res.restored || []).length} arquivo(s) restaurado(s)`);
      loadFilesAndDiff();
    } catch (err) {
      toast("Falha no rollback", err.message, false);
    }
  }

  async function sendComposer() {
    const input = $("composer-input");
    const raw = input.value.trim();
    if (!raw || state.running) return;
    hideSlashPopover();

    // Handle slash commands directly (OpenCode style!)
    if (raw.startsWith("/")) {
      const [cmd, ...rest] = raw.split(/\s+/);
      const argText = rest.join(" ").trim();
      input.value = "";
      autoResizeComposer();
      switch (cmd.toLowerCase()) {
        case "/new": return createNewThread();
        case "/harness": return openForgeModal();
        case "/models": return openWorkersModal();
        case "/diff": return selectInspectorPanel("review");
        case "/files": return selectInspectorPanel("files");
        case "/terminal": return selectInspectorPanel("terminal");
        case "/probe": return runSmartProbe();
        case "/cd":
          if (argText) return switchWorkdir(argText);
          return openWorkdirModal();
        case "/undo": {
          const s = activeSession();
          const snap = s && s.snapshots && s.snapshots[0];
          if (!snap) return toast("Nenhum snapshot disponível nesta conversa", "", false);
          return rollbackSnapshot(snap);
        }
        case "/compact": {
          if (!state.activeSessionId) return toast("Nenhuma conversa ativa", "", false);
          const res = await api("/api/sessions/compact", {
            method: "POST",
            body: { session_id: state.activeSessionId },
          });
          toast("Conversa compactada", `${res.before} → ${res.after} mensagens`);
          return loadAll();
        }
        case "/image":
          if (argText) return generateImageQuick(argText);
          return openImagesModal();
        case "/swarm":
          if (argText) return launchSwarm(argText, false);
          return openSwarmModal();
        default:
          break;
      }
    }

    input.value = "";
    autoResizeComposer();

    if (state.swarmMode) {
      return launchSwarm(raw, false);
    }

    state.running = true;
    $("btn-send").disabled = true;
    renderTimeline();

    try {
      const data = await api("/api/run", {
        method: "POST",
        body: {
          session_id: state.activeSessionId || "",
          prompt: raw,
          profile: $("composer-profile").value || "default-coder",
          worker: $("composer-worker").value || "",
          smart_route: true,
          auto_approve: $("composer-mode").value === "turbo",
        },
      });
      const r = data.result;
      state.activeSessionId = r.session_id;
      state.latestContext = r.context_usage;
      if (r.exit_code === 2) {
        toast("Limite de cota atingido em toda a cadeia", r.failover_timeline, false);
      } else if (r.exit_code !== 0) {
        toast("Turno finalizado com alerta", r.failover_timeline, false);
      }
    } catch (err) {
      toast("Erro na execução", err.message, false);
    } finally {
      state.running = false;
      $("btn-send").disabled = false;
      await loadAll();
    }
  }

  async function launchSwarm(goal, merge) {
    state.running = true;
    $("btn-send").disabled = true;
    selectInspectorPanel("swarm");
    renderTimeline();
    try {
      const data = await api("/api/swarm", { method: "POST", body: { goal, merge } });
      state.swarmRuns.unshift(data.swarm);
      toast("Universal Swarm concluído", data.swarm.merge_summary);
    } catch (err) {
      toast("Falha no Swarm", err.message, false);
    } finally {
      state.running = false;
      $("btn-send").disabled = false;
      await loadAll();
    }
  }

  async function runSmartProbe() {
    try {
      const res = await api("/api/probe", { method: "POST", body: {} });
      const total = (res.results || []).reduce((acc, r) => acc + (r.models || []).length, 0);
      toast("Smart Probing concluído (0 tokens)", `${total} modelo(s) descoberto(s)`);
      loadAll();
    } catch (err) {
      toast("Erro no Smart Probing", err.message, false);
    }
  }

  async function switchWorkdir(path) {
    try {
      await api("/api/workdir", { method: "POST", body: { path } });
      toast("Workspace atualizado", path);
      closeModal();
      loadAll();
    } catch (err) {
      toast("Pasta inválida", err.message, false);
    }
  }

  async function generateImageQuick(prompt) {
    toast("Gerando imagem via sweat-mcp-image...", prompt.slice(0, 60));
    try {
      const res = await api("/api/image", { method: "POST", body: { prompt, aspect_ratio: "1:1" } });
      toast("Imagem salva no workspace", res.image.output_path);
      loadAll();
    } catch (err) {
      toast("Falha na geração de imagem", err.message, false);
    }
  }

  // ---- SLASH & @MENTION POPOVER ----
  function updateSlashPopover() {
    const val = $("composer-input").value;
    if (val.startsWith("/") && !val.includes("\n") && !val.includes(" ")) {
      const q = val.toLowerCase();
      state.slashItems = SLASH_COMMANDS.filter((c) => c.name.startsWith(q)).map((c) => ({
        kind: "slash",
        label: c.name,
        desc: c.desc,
        insert: c.args ? `${c.name} ` : c.name,
      }));
      state.slashIndex = 0;
      renderSlashPopover();
      return;
    }
    const atMatch = val.match(/@([\w./-]*)$/);
    if (atMatch) {
      const q = atMatch[1].toLowerCase();
      state.slashItems = state.files
        .filter((f) => !f.is_dir && (!q || f.path.toLowerCase().includes(q)))
        .slice(0, 12)
        .map((f) => ({
          kind: "file",
          label: `@${f.path}`,
          desc: `${f.size} B`,
          insert: `@${f.path} `,
        }));
      state.slashIndex = 0;
      renderSlashPopover();
      return;
    }
    hideSlashPopover();
  }

  function renderSlashPopover() {
    const pop = $("slash-popover");
    if (!state.slashItems.length) {
      pop.hidden = true;
      return;
    }
    pop.hidden = false;
    pop.innerHTML = state.slashItems
      .map(
        (it, idx) => `<button class="slash-item ${idx === state.slashIndex ? "selected" : ""}" data-sidx="${idx}">
          <span class="slash-name">${esc(it.label)}</span>
          <span class="muted-xs">${esc(it.desc)}</span>
        </button>`
      )
      .join("");
    pop.querySelectorAll("[data-sidx]").forEach((btn) => {
      btn.addEventListener("click", () => applySlashItem(Number(btn.dataset.sidx)));
    });
  }

  function applySlashItem(idx) {
    const it = state.slashItems[idx];
    if (!it) return;
    const inp = $("composer-input");
    if (it.kind === "slash") {
      inp.value = it.insert;
      hideSlashPopover();
      if (!it.insert.endsWith(" ")) sendComposer();
      else inp.focus();
    } else {
      inp.value = inp.value.replace(/@[\w./-]*$/, it.insert);
      hideSlashPopover();
      inp.focus();
    }
    autoResizeComposer();
  }

  function hideSlashPopover() {
    state.slashItems = [];
    $("slash-popover").hidden = true;
  }

  function autoResizeComposer() {
    const inp = $("composer-input");
    inp.style.height = "auto";
    inp.style.height = `${Math.min(inp.scrollHeight, 180)}px`;
  }

  // ---- MODALS (Power features kept clean out of the main canvas) ----
  function openModal(title, html) {
    $("modal-title").textContent = title;
    $("modal-body").innerHTML = html;
    $("modal-backdrop").hidden = false;
  }
  function closeModal() {
    $("modal-backdrop").hidden = true;
  }

  function openWorkdirModal() {
    const cur = (state.status && state.status.workdir) || "";
    openModal(
      "Abrir Pasta / Trocar Projeto",
      `<div class="field">
        <label>Caminho absoluto do projeto (carrega automaticamente sweat.yaml se existir)</label>
        <input id="m-workdir-path" class="mono" value="${esc(cur)}" />
      </div>
      <div class="btn-row">
        <button class="btn btn-ghost" id="m-cancel">Cancelar</button>
        <button class="btn btn-primary" id="m-workdir-go">Abrir Pasta</button>
      </div>`
    );
    $("m-cancel").onclick = closeModal;
    $("m-workdir-go").onclick = () => switchWorkdir($("m-workdir-path").value.trim());
  }

  function openWorkersModal() {
    const m = (state.status && state.status.manifest) || {};
    const probed = (state.status && state.status.probed_routers) || {};
    const workersHtml = Object.entries(m.workers || {})
      .map(
        ([id, w]) => `<div class="modal-card">
          <div class="panel-title">
            <span class="mono">${esc(id)}</span>
            <span class="muted-xs mono">${esc(w.type)} · ${esc(w.role || "general")}</span>
          </div>
          <div class="muted-xs mono">${esc(w.type === "cli-bridge" ? `${w.command || ""} ${(w.args || []).join(" ")}` : `${w.model || "auto"} @ ${w.router || w.base_url || ""}`)}</div>
        </div>`
      )
      .join("");
    const probedHtml = Object.values(probed)
      .map(
        (r) => `<div class="modal-card">
          <div class="panel-title"><span class="mono">${esc(r.router_id)}</span><span class="muted-xs mono">${(r.models || []).length} modelos · ${r.elapsed_ms}ms</span></div>
          <div class="muted-xs mono">${esc((r.models || []).slice(0, 12).join(", ") || r.error || "sem modelos")}</div>
        </div>`
      )
      .join("");

    openModal(
      "Workers Híbridos & Smart Probing (0 Tokens)",
      `<div class="modal-card">
        <div class="panel-title"><span>Adicionar Router OpenAI / OpenRouter / Ollama</span><button class="link-btn" id="m-probe-all">Probar Todos (0 Tokens)</button></div>
        <div class="row-2">
          <div class="field"><label>ID</label><input id="m-rid" class="mono" placeholder="openrouter" /></div>
          <div class="field"><label>API Key Env</label><input id="m-rkey" class="mono" placeholder="OPENROUTER_API_KEY" /></div>
        </div>
        <div class="field"><label>Base URL</label><input id="m-rurl" class="mono" placeholder="https://openrouter.ai/api/v1" /></div>
        <div class="btn-row"><button class="btn btn-primary" id="m-rsave">Salvar &amp; Descobrir Modelos</button></div>
      </div>
      <div><strong>Workers configurados</strong></div>
      ${workersHtml || `<div class="muted-xs">Nenhum worker configurado.</div>`}
      <div><strong>Modelos descobertos (cache local)</strong></div>
      ${probedHtml || `<div class="muted-xs">Clique em "Probar Todos" para listar modelos sem gastar tokens.</div>`}`
    );

    $("m-probe-all").onclick = async () => {
      await runSmartProbe();
      openWorkersModal();
    };
    $("m-rsave").onclick = async () => {
      const id = $("m-rid").value.trim();
      const base_url = $("m-rurl").value.trim();
      const api_key_env = $("m-rkey").value.trim();
      if (!id || !base_url) return toast("Informe ID e Base URL", "", false);
      try {
        await api("/api/config/router", { method: "POST", body: { id, base_url, api_key_env, auto_discover_models: true } });
        toast(`Router '${id}' salvo e sondado`);
        await loadAll();
        openWorkersModal();
      } catch (err) {
        toast("Erro ao salvar router", err.message, false);
      }
    };
  }

  function openForgeModal() {
    const listHtml = state.profiles
      .map(
        (p) => `<div class="modal-card">
          <div class="panel-title"><span>${esc(p.name)}</span><span class="muted-xs mono">${esc(p.source)} · ${esc(p.area)}</span></div>
          <div class="muted-xs">${esc(p.description)}</div>
        </div>`
      )
      .join("");
    openModal(
      "Instruction Forge (/harness)",
      `<div class="modal-card">
        <div class="row-2">
          <div class="field"><label>Slug do Perfil</label><input id="m-fid" class="mono" placeholder="rust-reviewer" /></div>
          <div class="field"><label>Área</label>
            <select id="m-farea">
              <option>Backend</option><option>Frontend</option><option>DevOps</option>
              <option>SQL/Dados</option><option>Game Dev</option><option>Security</option><option>Custom</option>
            </select>
          </div>
        </div>
        <div class="field"><label>Objetivo e regras do agente</label><textarea id="m-fgoal" rows="3" placeholder="Descreva o perfil especialista..."></textarea></div>
        <div class="btn-row"><button class="btn btn-primary" id="m-fforge">Forjar em ~/.sweat/profiles/</button></div>
      </div>
      <div><strong>Templates Nativos (MIT OpenCode Attribution) &amp; Perfis Salvos</strong></div>
      ${listHtml}`
    );
    $("m-fforge").onclick = async () => {
      const id = $("m-fid").value.trim();
      const area = $("m-farea").value;
      const goal = $("m-fgoal").value.trim();
      if (!id || !goal) return toast("Informe slug e objetivo", "", false);
      try {
        const res = await api("/api/forge", { method: "POST", body: { id, area, goal } });
        toast(`Perfil '${res.profile.id}' forjado`, res.profile.file_path);
        await loadAll();
        openForgeModal();
      } catch (err) {
        toast("Erro no Instruction Forge", err.message, false);
      }
    };
  }

  function openSwarmModal() {
    openModal(
      "Universal Swarm (git worktree)",
      `<div class="field">
        <label>Objetivo para decompor entre múltiplos agentes em paralelo</label>
        <textarea id="m-swgoal" rows="3" placeholder="Ex: Implementar endpoints, adicionar testes unitários e atualizar documentação em fatias sem conflito..."></textarea>
      </div>
      <label style="display:flex;align-items:center;gap:8px;font-size:12.5px;">
        <input type="checkbox" id="m-swmerge" /> Auto-merge das branches de worktree após concluir (--merge)
      </label>
      <div class="btn-row">
        <button class="btn btn-ghost" id="m-swcancel">Cancelar</button>
        <button class="btn btn-primary" id="m-swgo">Lançar Swarm Paralelo</button>
      </div>`
    );
    $("m-swcancel").onclick = closeModal;
    $("m-swgo").onclick = () => {
      const goal = $("m-swgoal").value.trim();
      if (!goal) return toast("Informe o objetivo do Swarm", "", false);
      const merge = $("m-swmerge").checked;
      closeModal();
      launchSwarm(goal, merge);
    };
  }

  function openImagesModal() {
    const m = (state.status && state.status.manifest) || {};
    const imgWorkers = Object.entries(m.image_workers || {}).filter(([k]) => k !== "default");
    const opts = imgWorkers.map(([k, w]) => `<option value="${esc(k)}">${esc(k)} (${esc(w.provider)} / ${esc(w.model)})</option>`).join("");
    const gal = state.images.length
      ? `<div class="gallery-grid">${state.images
          .map(
            (img) => `<div class="gallery-card">
              <img src="/api/image-file?path=${encodeURIComponent(img.output_path)}" alt="${esc(img.prompt)}" />
              <div class="cap mono">${esc(img.provider)} · ${esc(img.aspect_ratio)}</div>
            </div>`
          )
          .join("")}</div>`
      : `<div class="muted-xs">Nenhuma imagem gerada ainda.</div>`;

    openModal(
      "Ponte Multimodal (sweat-mcp-image)",
      `<div class="modal-card">
        <div class="row-2">
          <div class="field"><label>Image Worker</label><select id="m-iworker">${opts}</select></div>
          <div class="field"><label>Proporção</label><select id="m-iaspect"><option>1:1</option><option>16:9</option><option>9:16</option></select></div>
        </div>
        <div class="field"><label>Prompt Visual</label><textarea id="m-iprompt" rows="2" placeholder="Diagrama de arquitetura minimalista dark mode..."></textarea></div>
        <div class="btn-row"><button class="btn btn-primary" id="m-igo">Gerar Imagem</button></div>
      </div>
      <div><strong>Galeria do Workspace</strong></div>
      ${gal}`
    );
    $("m-igo").onclick = async () => {
      const prompt = $("m-iprompt").value.trim();
      if (!prompt) return toast("Informe o prompt visual", "", false);
      try {
        const res = await api("/api/image", {
          method: "POST",
          body: { prompt, worker: $("m-iworker").value, aspect_ratio: $("m-iaspect").value },
        });
        toast("Imagem gerada", res.image.output_path);
        await loadAll();
        openImagesModal();
      } catch (err) {
        toast("Erro na imagem", err.message, false);
      }
    };
  }

  function openSettingsModal() {
    const st = state.status || {};
    openModal(
      "Configurações do Sweat Harness",
      `<div class="modal-card">
        <div class="panel-title"><span>Ambiente &amp; Manifesto</span></div>
        <div class="muted-xs mono">Workspace: ${esc(st.workdir || "")}</div>
        <div class="muted-xs mono">Manifesto: ${esc(st.manifest_path || "")}</div>
        <div class="muted-xs mono">Proxy OpenAI: ${esc(st.bind_url || "")}/v1</div>
        <div class="muted-xs mono">Proxy Anthropic: ${esc(st.bind_url || "")}</div>
      </div>
      <div class="btn-row">
        <button class="btn btn-ghost" id="m-sreload">Recarregar sweat.yaml</button>
        <button class="btn btn-primary" id="m-sworkers">Gerenciar Workers &amp; Routers</button>
      </div>`
    );
    $("m-sreload").onclick = async () => {
      await api("/api/config/reload", { method: "POST", body: {} });
      toast("sweat.yaml recarregado");
      loadAll();
    };
    $("m-sworkers").onclick = openWorkersModal;
  }

  // ---- SSE LIVE CONNECTION ----
  function connectSSE() {
    const es = new EventSource("/api/events");
    es.addEventListener("connected", () => $("sse-dot").classList.add("online"));
    es.onerror = () => $("sse-dot").classList.remove("online");
    ["telemetry.recorded", "session.finished", "swarm.finished", "router.probed", "image.generated"].forEach((ev) => {
      es.addEventListener(ev, () => loadAll());
    });
  }

  // ---- EVENT WIRING ----
  $("btn-toggle-left").onclick = () => $("left-rail").classList.toggle("collapsed");
  $("btn-toggle-right").onclick = () => $("right-rail").classList.toggle("collapsed");
  $("btn-new-thread").onclick = createNewThread;
  $("btn-switch-workdir").onclick = openWorkdirModal;
  $("btn-open-folder-modal").onclick = openWorkdirModal;
  $("btn-open-swarm-modal").onclick = openSwarmModal;
  $("btn-launch-swarm-inline").onclick = openSwarmModal;
  $("btn-open-forge-modal").onclick = openForgeModal;
  $("btn-open-workers-modal").onclick = openWorkersModal;
  $("btn-open-images-modal").onclick = openImagesModal;
  $("btn-open-settings").onclick = openSettingsModal;
  $("btn-close-modal").onclick = closeModal;
  $("modal-backdrop").addEventListener("click", (e) => {
    if (e.target === $("modal-backdrop")) closeModal();
  });

  $("btn-cmd-palette").onclick = () => {
    $("composer-input").value = "/";
    $("composer-input").focus();
    updateSlashPopover();
  };
  $("btn-composer-plus").onclick = () => {
    $("composer-input").value = "/";
    $("composer-input").focus();
    updateSlashPopover();
  };

  $("btn-copy-proxy").onclick = () => {
    const url = (state.status && state.status.bind_url) || "http://127.0.0.1:3444";
    const snippet = `OPENAI_BASE_URL=${url}/v1\nANTHROPIC_BASE_URL=${url}`;
    if (navigator.clipboard) navigator.clipboard.writeText(snippet);
    toast("Variáveis do Proxy /v1 copiadas", `${url}/v1`);
  };

  $("btn-toggle-swarm-mode").onclick = () => {
    state.swarmMode = !state.swarmMode;
    $("btn-toggle-swarm-mode").classList.toggle("active", state.swarmMode);
    $("btn-send").classList.toggle("swarm-active", state.swarmMode);
  };

  $("btn-send").onclick = sendComposer;

  $("composer-input").addEventListener("input", () => {
    autoResizeComposer();
    updateSlashPopover();
  });
  $("composer-input").addEventListener("keydown", (e) => {
    if (!$("slash-popover").hidden && state.slashItems.length) {
      if (e.key === "ArrowDown") {
        e.preventDefault();
        state.slashIndex = (state.slashIndex + 1) % state.slashItems.length;
        renderSlashPopover();
        return;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        state.slashIndex = (state.slashIndex - 1 + state.slashItems.length) % state.slashItems.length;
        renderSlashPopover();
        return;
      }
      if (e.key === "Tab" || (e.key === "Enter" && !e.shiftKey)) {
        e.preventDefault();
        applySlashItem(state.slashIndex);
        return;
      }
      if (e.key === "Escape") {
        hideSlashPopover();
        return;
      }
    }
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      sendComposer();
    }
  });

  document.querySelectorAll(".quick-chip").forEach((chip) => {
    chip.addEventListener("click", () => {
      const txt = chip.dataset.quick || "";
      $("composer-input").value = txt;
      $("composer-input").focus();
      if (!txt.endsWith(" ")) sendComposer();
    });
  });

  document.querySelectorAll(".insp-row").forEach((r) => {
    r.addEventListener("click", () => selectInspectorPanel(r.dataset.panel));
  });

  $("btn-quick-probe").onclick = runSmartProbe;
  $("btn-refresh-diff").onclick = loadFilesAndDiff;
  $("files-filter").addEventListener("input", renderFilesTree);
  $("btn-mention-preview").onclick = () => {
    if (!state.previewFilePath) return;
    $("composer-input").value += ` @${state.previewFilePath} `;
    $("composer-input").focus();
  };

  $("btn-capture-snap-mini").onclick = async () => {
    try {
      const res = await api("/api/snapshot", { method: "POST", body: {} });
      toast("Shadow Snapshot capturado", res.snapshot.tree_id.slice(0, 12));
      loadAll();
    } catch (err) {
      toast("Erro no snapshot", err.message, false);
    }
  };
  $("btn-undo-latest").onclick = () => {
    const s = activeSession();
    const snap = s && s.snapshots && s.snapshots[0];
    if (!snap) return toast("Nenhum snapshot nesta conversa", "", false);
    rollbackSnapshot(snap);
  };

  $("terminal-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const cmd = $("terminal-cmd").value.trim();
    if (!cmd) return;
    $("terminal-cmd").value = "";
    const out = $("terminal-out");
    out.textContent += `\n$ ${cmd}\n`;
    out.scrollTop = out.scrollHeight;
    try {
      const res = await api("/api/shell", { method: "POST", body: { command: cmd } });
      out.textContent += `${res.result.output || "(sem saída)"}\n`;
    } catch (err) {
      out.textContent += `error: ${err.message}\n`;
    }
    out.scrollTop = out.scrollHeight;
  });

  window.addEventListener("keydown", (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      $("composer-input").value = "/";
      $("composer-input").focus();
      updateSlashPopover();
    } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "b") {
      e.preventDefault();
      $("left-rail").classList.toggle("collapsed");
    } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "i") {
      e.preventDefault();
      $("right-rail").classList.toggle("collapsed");
    } else if (e.key === "Escape") {
      closeModal();
      hideSlashPopover();
    }
  });

  connectSSE();
  loadAll();
})();
