import {
  $, state, manifest, workers, esc, relTime, toast, api, newRunId, copyText, prefs, renderMarkdown, renderDiff,
  imageUrl, options, actions, busy, openModal, closeModal, modalOpen, sessionToken, resetSessionToken,
} from "/core.js";
import { tr, applyHtmlI18n, onLangChange } from "/i18n.js";
import { openSettings, openForge, openSwarm, openImages, drawGallery, refreshSettings, checkUpdatesSilently, openUpdateDialog } from "/settings.js";
import { batAvatarSvg, formatUsd, openColonyModal, refreshColonyModal } from "/swarm_ui.js";
import { openSetup } from "/setup.js";

const getBuiltinSlashCommands = () => [
  { name: "/new", desc: tr("Start a fresh conversation", "Iniciar uma nova conversa limpa") },
  { name: "/plan", desc: tr("Switch to read-only Plan Mode (or plan a prompt)", "Entrar no Modo Plano somente leitura (ou planejar um prompt)"), args: true },
  { name: "/fork", desc: tr("Branch current conversation into a new session", "Ramificar conversa atual em uma nova sessão") },
  { name: "/swarm", desc: tr("Run task in parallel via Universal Swarm", "Executar tarefa em paralelo via Universal Swarm"), args: true },
  { name: "/review", desc: tr("Review current diff with the reviewer worker (optional focus)", "Revisar o diff atual com o worker revisor (foco opcional)") },
  { name: "/image", desc: tr("Generate image in chat and save to workspace", "Gerar imagem no chat e salvar no workspace"), args: true },
  { name: "/memory", desc: tr("Inspect & edit persistent cross-session MEMORY.md", "Inspecionar e editar memória persistente MEMORY.md") },
  { name: "/commands", desc: tr("Manage reusable custom /slash prompt commands", "Gerenciar comandos /slash personalizados reutilizáveis") },
  { name: "/export", desc: tr("Export active conversation transcript (md or json)", "Exportar conversa atual como Markdown ou JSON"), args: true },
  { name: "/harness", desc: tr("Open Instruction Forge", "Abrir Instruction Forge") },
  { name: "/probe", desc: tr("Discover models from all routers (0 tokens)", "Descobrir modelos de todos os routers (0 tokens)") },
  { name: "/undo", desc: tr("Restore workspace files to before the last message", "Voltar os arquivos para antes da última mensagem") },
  { name: "/compact", desc: tr("Compact current conversation history", "Compactar histórico da conversa atual") },
  { name: "/cd", desc: tr("Switch project folder", "Trocar a pasta do projeto"), args: true },
  { name: "/diff", desc: tr("Open Review panel (git diff)", "Abrir painel de Revisão (git diff)") },
  { name: "/files", desc: tr("Open Files explorer", "Abrir explorador de Arquivos") },
  { name: "/terminal", desc: tr("Open integrated Terminal", "Abrir Terminal integrado") },
  { name: "/models", desc: tr("Manage Workers and models", "Gerenciar Workers e modelos") },
  { name: "/keys", desc: tr("Open the Key Vault", "Abrir o Cofre de Chaves") },
  { name: "/hub", desc: tr("Skills, instructions, and MCPs", "Skills, instruções e MCPs ativos") },
  { name: "/help", desc: tr("Show keyboard shortcuts & slash commands", "Mostrar atalhos de teclado e comandos /") },
];

const getSlashCommands = () => {
  const builtins = getBuiltinSlashCommands();
  const seen = new Set(builtins.map((c) => c.name));
  const custom = (state.customCommands || [])
    .filter((c) => c && c.command && !seen.has(c.command.toLowerCase()))
    .map((c) => ({
      name: c.command.toLowerCase(),
      desc: `[${c.scope}] ${c.description}`,
      args: true,
      custom: c,
    }));
  return [...builtins, ...custom];
};

async function loadCustomCommands() {
  try {
    const res = await api("/api/commands");
    state.customCommands = res.commands || [];
  } catch {
    state.customCommands = [];
  }
}

async function openMemoryModal() {
  const res = await api("/api/memory");
  const mem = res.memory || {};
  openModal(
    tr("Persistent Cross-Session Memory", "Memória Persistente Entre Sessões"),
    `<div class="stack">
      <p class="muted-xs">${tr("Automatically injected into every turn. The agent can also read and update these files via memory_read / memory_save.", "Injetada automaticamente em cada turno. O agente também pode ler e atualizar via memory_read / memory_save.")}</p>
      <div class="field">
        <label class="label mono">${tr("Project Memory", "Memória do Projeto")} — ${esc(mem.project_path || ".sweat/MEMORY.md")}</label>
        <textarea id="mem-project-ta" class="textarea mono" rows="7" placeholder="- Build/test commands, architecture notes, repo conventions...">${esc(mem.project_content || "")}</textarea>
      </div>
      <div class="field">
        <label class="label mono">${tr("User Global Memory", "Memória Global do Usuário")} — ${esc(mem.user_path || "~/.sweat/memory/user.md")}</label>
        <textarea id="mem-user-ta" class="textarea mono" rows="5" placeholder="- Personal coding style, preferred tools, language preferences...">${esc(mem.user_content || "")}</textarea>
      </div>
      <div class="modal-actions">
        <button type="button" class="btn btn-ghost" id="btn-mem-close">${tr("Close", "Fechar")}</button>
        <button type="button" class="btn btn-primary" id="btn-mem-save">${tr("Save Memory", "Salvar Memória")}</button>
      </div>
    </div>`,
    { wide: true },
  );
  $("btn-mem-close")?.addEventListener("click", closeModal);
  $("btn-mem-save")?.addEventListener("click", async () => {
    await api("/api/memory", { body: { scope: "project", mode: "replace", content: $("mem-project-ta").value } });
    await api("/api/memory", { body: { scope: "user", mode: "replace", content: $("mem-user-ta").value } });
    toast(tr("Memory saved", "Memória salva"), tr("Injected on next turn", "Será injetada no próximo turno"));
    closeModal();
  });
}

async function openCustomCommandsModal() {
  await loadCustomCommands();
  const list = state.customCommands || [];
  const rows = list.length
    ? list.map((c) => `
      <div class="cmd-row">
        <div class="cmd-row-main">
          <div class="cmd-row-head">
            <span class="mono strong">${esc(c.command)}</span>
            <span class="badge">${esc(c.scope)}</span>
          </div>
          <div class="muted-xs">${esc(c.description)}</div>
        </div>
        <button type="button" class="btn btn-ghost sm" data-del-cmd="${esc(c.name)}" data-del-scope="${esc(c.scope)}">${tr("Delete", "Remover")}</button>
      </div>`).join("")
    : `<div class="muted-xs">${tr("No custom slash commands yet. Create one below (use $ARGUMENTS for inline input).", "Nenhum comando /slash personalizado ainda. Crie um abaixo (use $ARGUMENTS para receber argumentos).")}</div>`;

  openModal(
    tr("Custom Slash Commands", "Comandos /slash Personalizados"),
    `<div class="stack">
      <div class="stack" id="custom-cmds-list">${rows}</div>
      <hr class="sep" />
      <div class="row-2">
        <label class="field">
          <span class="field-label">${tr("Command Name", "Nome do Comando")}</span>
          <input id="cmd-new-name" class="mono" placeholder="pr-review" />
        </label>
        <label class="field">
          <span class="field-label">${tr("Scope", "Escopo")}</span>
          <select id="cmd-new-scope">
            <option value="project">${tr("Project (.sweat/commands)", "Projeto (.sweat/commands)")}</option>
            <option value="user">${tr("User (~/.sweat/commands)", "Usuário (~/.sweat/commands)")}</option>
          </select>
        </label>
      </div>
      <label class="field">
        <span class="field-label">${tr("Description", "Descrição")}</span>
        <input id="cmd-new-desc" placeholder="${tr("Short description", "Descrição curta")}" />
      </label>
      <label class="field">
        <span class="field-label">${tr("Prompt Template", "Template do Prompt")}</span>
        <textarea id="cmd-new-body" class="mono" rows="5" placeholder="${tr("Prompt template — e.g. Review $ARGUMENTS for edge cases, security issues, and missing tests.", "Template do prompt — ex: Revise $ARGUMENTS buscando bugs, falhas de segurança e testes ausentes.")}"></textarea>
      </label>
      <div class="modal-actions">
        <button type="button" class="btn btn-ghost" id="btn-cmd-close">${tr("Close", "Fechar")}</button>
        <button type="button" class="btn btn-primary" id="btn-cmd-save">${tr("Save Command", "Salvar Comando")}</button>
      </div>
    </div>`,
    { wide: true },
  );
  $("btn-cmd-close")?.addEventListener("click", closeModal);
  $("btn-cmd-save")?.addEventListener("click", async () => {
    const name = $("cmd-new-name").value.trim();
    const scope = $("cmd-new-scope").value;
    const description = $("cmd-new-desc").value.trim();
    const body = $("cmd-new-body").value.trim();
    if (!name || !body) return toast(tr("Name and prompt template are required", "Nome e template são obrigatórios"), "", false);
    await api("/api/commands", { body: { name, scope, description, body } });
    await loadCustomCommands();
    toast(tr("Command saved", "Comando salvo"), `/${name.replace(/^\/+/, "")}`);
    openCustomCommandsModal();
  });
  document.querySelectorAll("[data-del-cmd]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      await api(`/api/commands?scope=${encodeURIComponent(btn.dataset.delScope)}&name=${encodeURIComponent(btn.dataset.delCmd)}`, { method: "DELETE" });
      await loadCustomCommands();
      openCustomCommandsModal();
    });
  });
}

async function exportActiveSession(fmtArg = "md") {
  if (!state.session) return toast(tr("No active conversation", "Nenhuma conversa ativa"), "", false);
  const fmt = fmtArg.toLowerCase() === "json" ? "json" : "md";
  const res = await api(`/api/session/export?id=${encodeURIComponent(state.session.id)}&format=${fmt}`);
  const mime = fmt === "json" ? "application/json" : "text/markdown";
  const blob = new Blob([res.content || ""], { type: mime });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = res.filename || `${state.session.id}.${fmt}`;
  document.body.appendChild(a);
  a.click();
  document.body.removeChild(a);
  setTimeout(() => URL.revokeObjectURL(url), 1000);
  toast(tr("Session exported", "Sessão exportada"), res.filename || a.download);
}

// ---- DATA ----

export async function loadStatus() {
  state.status = await api("/api/status");
  syncRuns(state.status.runs || []);
  renderShell();
}

export async function loadSessions() {
  const fetched = (await api("/api/sessions")).sessions || [];
  // Keep any active/pending in-memory session pinned so a brand-new run never blinks out of the sidebar.
  const seen = new Set(fetched.map((s) => s.id));
  for (const run of state.runs.values()) {
    if (run.session_id && !seen.has(run.session_id)) {
      fetched.unshift({
        id: run.session_id,
        title: (run.prompt || tr("New conversation", "Nova conversa")).slice(0, 64),
        workdir: (state.status && state.status.workdir) || "",
        status: "running",
        updated_at_ms: Date.now(),
        cost_usd: 0,
      });
      seen.add(run.session_id);
    }
  }
  state.sessions = fetched;
  renderThreads();
}

export async function loadProjects() {
  try {
    const { projects } = await api("/api/projects");
    state.projects = projects || [];
  } catch {
    state.projects = [];
  }
  renderProjects();
}

function normDir(p) {
  return String(p || "")
    .replace(/^\\\\\?\\/, "")
    .replace(/\\/g, "/")
    .replace(/\/+$/, "")
    .toLowerCase();
}

function lastSessionKey(workdir) {
  return `lastSession:${normDir(workdir)}`;
}

function rememberActiveSession(id, workdir) {
  const dir = workdir || (state.status && state.status.workdir) || "";
  if (!dir) return;
  prefs.set(lastSessionKey(dir), id || "");
}

async function loadSession(id = state.activeSessionId) {
  if (!id) {
    state.session = null;
  } else {
    try {
      const data = await api(`/api/session?id=${encodeURIComponent(id)}`);
      if (state.activeSessionId !== id) return; // the user switched meanwhile
      const session = data && data.session && typeof data.session === "object" ? data.session : null;
      if (!session) {
        if (!runOf(id) && !(state.session && state.session.id === id)) state.session = null;
      } else {
        if (!Array.isArray(session.messages)) session.messages = [];
        state.session = session;
        rememberActiveSession(session.id, session.workdir);
      }
    } catch (err) {
      // Never wipe an already-rendered or in-flight conversation on a transient error.
      if (!runOf(id) && err.status === 404 && !(state.session && state.session.id === id)) {
        if (state.activeSessionId === id) state.activeSessionId = null;
        state.session = null;
      }
      if (err.status !== 404) throw err;
    }
  }
  renderTimeline();
  renderOverview();
  renderThreads();
}

export async function loadProfiles() {
  state.profiles = (await api("/api/profiles")).profiles || [];
  renderComposerSelects();
}

export async function loadModels() {
  try {
    const { routers: probed, local } = await api("/api/models");
    state.models = { routers: probed || {}, local: local || [] };
  } catch {
    state.models = { routers: {}, local: [] };
  }
  renderComposerSelects();
}

export async function loadImages() {
  state.images = (await api("/api/images")).images || [];
  $("left-images-count").textContent = state.images.length;
}

async function loadTelemetry() {
  state.telemetry = (await api("/api/telemetry")).telemetry || [];
  renderTelemetry();
}

export async function loadSwarms() {
  state.swarms = (await api("/api/swarms")).swarms || [];
  renderSwarmPanel();
}

async function loadFilesAndDiff() {
  const [files, diff] = await Promise.allSettled([api("/api/files"), api("/api/diff")]);
  if (files.status === "fulfilled") {
    state.files = files.value.files || [];
    $("insp-files-badge").textContent = state.files.filter((f) => !f.is_dir).length;
    renderFilesTree();
  }
  if (diff.status === "fulfilled") {
    state.diff = diff.value;
    $("insp-diff-badge").textContent = (state.diff.changed || []).length;
    renderDiffPanel();
  }
}

async function loadAll() {
  try {
    await Promise.all([loadStatus(), loadSessions(), loadProjects(), loadProfiles(), loadModels(), loadTelemetry(), loadImages(), loadSwarms()]);
    const curDir = (state.status && state.status.workdir) || "";
    const projectSessions = curDir
      ? state.sessions.filter((s) => sameDir(s.workdir, curDir))
      : state.sessions;
    // Restore the last active session for this project if none is open (or if the open one was deleted).
    const activeStillValid = state.activeSessionId && (
      runOf(state.activeSessionId) || state.sessions.some((s) => s.id === state.activeSessionId)
    );
    if (!activeStillValid) {
      const remembered = curDir ? prefs.get(lastSessionKey(curDir), "") : "";
      const restored =
        (remembered && projectSessions.find((s) => s.id === remembered)) ||
        projectSessions[0] ||
        null;
      state.activeSessionId = restored ? restored.id : null;
    }
    await loadSession();
    renderThreads();
    loadFilesAndDiff();
  } catch (err) {
    toast(tr("Error loading Sweat Harness", "Erro ao carregar o Sweat Harness"), err.message, false);
  }
}

/** Collapses bursts of events into a single request. */
function debounced(fn, ms) {
  let timer;
  return () => {
    clearTimeout(timer);
    timer = setTimeout(() => Promise.resolve(fn()).catch(() => {}), ms);
  };
}
const refreshStatus = debounced(loadStatus, 150);
const refreshModels = debounced(loadModels, 250);
const refreshSessions = debounced(loadSessions, 200);
const refreshFiles = debounced(loadFilesAndDiff, 500);

// ---- LIVE RUNS ----

const runOf = (sessionId) => [...state.runs.values()].find((r) => sessionId && r.session_id === sessionId);
const activeRun = () => runOf(state.activeSessionId);
const swarmRun = () => [...state.runs.values()].find((r) => r.kind === "swarm");

function track(runId, init = {}) {
  let run = state.runs.get(runId);
  if (!run) {
    run = { run_id: runId, kind: "chat", session_id: null, prompt: "", worker: "", segments: [], approvals: new Map(), lanes: new Map() };
    state.runs.set(runId, run);
  }
  return Object.assign(run, init);
}

/** After a page reload or lost events the server's view is the source of truth. */
function syncRuns(list) {
  const alive = new Set(list.map((r) => r.run_id));
  for (const id of state.runs.keys()) {
    if (!alive.has(id) && !state.runs.get(id).pending) state.runs.delete(id);
  }
  for (const r of list) {
    if (r.kind === "edit" || r.kind === "test") continue;
    const known = state.runs.get(r.run_id);
    const run = track(r.run_id, { kind: r.kind, session_id: r.session_id, prompt: r.prompt, pending: false });
    if (!known) {
      run.worker = r.live.worker;
      run.segments = r.live.tools.map((t) => ({ type: "tool", ...t }));
      if (r.live.output) run.segments.push({ type: "text", text: r.live.output });
    }
    run.approvals = new Map(r.approvals.map((a) => [a.approval_id, a]));
  }
  renderRunState();
  renderLive();
  renderApprovals();
}

const HANDLERS = {
  "run.started": (run, p, sid) => {
    Object.assign(run, { kind: p.kind, session_id: sid, prompt: run.prompt || p.prompt, pending: false });
    renderRunState();
    refreshSessions();
  },
  "run.attempt.started": (run, p) => {
    run.worker = p.worker;
  },
  "run.delta": (run, p) => {
    const last = run.segments[run.segments.length - 1];
    if (last && last.type === "text") last.text += p.text;
    else run.segments.push({ type: "text", text: p.text });
  },
  "run.tool.started": (run, p) => {
    run.segments.push({ type: "tool", id: p.id, name: p.name, detail: p.detail, status: "running", output: "" });
  },
  "run.tool.finished": (run, p) => {
    const tool = run.segments.findLast((s) => s.type === "tool" && s.id === p.id);
    if (tool) Object.assign(tool, { status: p.ok ? "ok" : "error", output: p.output });
  },
  "run.failover": (run, p) => {
    run.segments = run.segments.filter((s) => s.type !== "text");
    run.segments.push({ type: "failover", from: p.from, to: p.to, reason: p.reason });
  },
};

function onRunEvent(kind, ev) {
  const p = ev.payload;
  if (kind === "run.approval_required" || kind === "run.approval_resolved") {
    const run = track(p.run_id, ev.session_id ? { session_id: ev.session_id } : {});
    if (kind === "run.approval_required") {
      run.approvals.set(p.approval_id, p);
      if (ev.session_id && ev.session_id !== state.activeSessionId) {
        toast(tr("Approval pending in another conversation", "Aprovação pendente em outra conversa"), p.resource);
      }
    } else {
      run.approvals.delete(p.approval_id);
      // Out-of-process approvals (sweat-image MCP) have no conversation: drop the placeholder.
      if (!run.session_id && run.approvals.size === 0) state.runs.delete(p.run_id);
    }
    renderApprovals();
    renderThreads();
    return;
  }
  if (kind === "run.completed") return onRunCompleted(ev);
  if (kind === "run.started" && ["test", "edit", "shell", "forge"].includes(p.kind)) return;
  // Tests and shell commands are not tracked, so their later events are ignored here.
  if (kind !== "run.started" && !state.runs.has(p.run_id)) return;
  const run = track(p.run_id);
  if (p.lane) {
    const lane = run.lanes.get(p.lane) || { text: "", tool: "", worker: "" };
    if (kind === "run.delta") lane.text = (lane.text + p.text).slice(-1500);
    if (kind === "run.tool.started") lane.tool = `${p.name} ${p.detail}`;
    if (kind === "run.attempt.started") lane.worker = p.worker;
    run.lanes.set(p.lane, lane);
    if (run.kind === "swarm") scheduleSwarm();
    else if (run.session_id === state.activeSessionId) scheduleLive();
    return;
  }
  HANDLERS[kind](run, p, ev.session_id);
  if (run.session_id && run.session_id === state.activeSessionId) scheduleLive();
}

const unreadDone = new Set();
state.pendingImages = state.pendingImages || [];

function alertsEnabled() {
  return prefs.get("alerts", "1") !== "0";
}

function renderAlertBtn() {
  const btn = $("btn-toggle-alerts");
  if (!btn) return;
  const on = alertsEnabled();
  btn.classList.toggle("alerts-on", on);
  btn.title = on
    ? tr("Desktop notifications & sound alerts (on)", "Notificações e alertas sonoros (ativos)")
    : tr("Desktop notifications & sound alerts (muted)", "Notificações e alertas sonoros (silenciados)");
}

function playChime(kind = "done") {
  if (!alertsEnabled()) return;
  try {
    const AudioCtx = window.AudioContext || window.webkitAudioContext;
    if (!AudioCtx) return;
    const ctx = new AudioCtx();
    const tones = kind === "ask" ? [523.25, 659.25] : kind === "error" ? [440, 311.13] : [587.33, 880];
    tones.forEach((freq, i) => {
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.type = "sine";
      osc.frequency.value = freq;
      const t = ctx.currentTime + i * 0.11;
      gain.gain.setValueAtTime(0.0001, t);
      gain.gain.exponentialRampToValueAtTime(0.045, t + 0.02);
      gain.gain.exponentialRampToValueAtTime(0.0001, t + 0.18);
      osc.connect(gain);
      gain.connect(ctx.destination);
      osc.start(t);
      osc.stop(t + 0.19);
    });
    setTimeout(() => ctx.close().catch(() => {}), 500);
  } catch {}
}

function notifyUser(title, body, kind = "done") {
  if (!alertsEnabled()) return;
  playChime(kind);
  if (document.hidden && "Notification" in window && Notification.permission === "granted") {
    try { new Notification(title, { body: String(body || "").slice(0, 140), silent: true }); } catch {}
  }
}

function renderAttachments() {
  const box = $("composer-attachments");
  if (!box) return;
  const list = state.pendingImages || [];
  box.hidden = list.length === 0;
  box.innerHTML = list
    .map((img, i) => `<div class="att-chip" title="${esc(img.path)}">
      <img src="${esc(imageUrl(img.path))}" alt="${esc(img.name)}" />
      <span class="mono att-chip-name">${esc(img.name)}</span>
      <button type="button" class="att-chip-rm" data-act="remove-attachment" data-idx="${i}" title="${tr("Remove image", "Remover imagem")}">✕</button>
    </div>`)
    .join("");
}

async function uploadImageFile(file) {
  if (!file || !file.type || !file.type.startsWith("image/")) return;
  if (file.size > 10 * 1024 * 1024) {
    toast(tr("Image too large", "Imagem muito grande"), tr("Max 10 MB per attachment.", "Máximo 10 MB por anexo."), false);
    return;
  }
  const dataUrl = await new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(String(r.result || ""));
    r.onerror = () => reject(new Error("read error"));
    r.readAsDataURL(file);
  });
  const res = await api("/api/attachments/upload", {
    body: { filename: file.name || "screenshot.png", data_base64: dataUrl },
  });
  state.pendingImages.push({ path: res.path, name: res.name });
  renderAttachments();
}

function syncComposerModeVisual() {
  const mode = ($("composer-mode") && $("composer-mode").value) || "ask";
  const box = $("composer-box");
  if (box) box.classList.toggle("is-plan-mode", mode === "plan");
}

async function onRunCompleted(ev) {
  const p = ev.payload;
  const run = state.runs.get(p.run_id);
  state.runs.delete(p.run_id);
  if (p.kind === "swarm") {
    if (p.ok) toast(tr("Universal Swarm completed", "Universal Swarm concluído"), p.result.merge_summary, p.result.status === "completed");
    else toast(tr("Swarm failed", "Falha no Swarm"), p.error, false);
    notifyUser(tr("Sweat Bat Swarm", "Sweat Bat Swarm"), p.ok ? tr("Swarm finished", "Swarm concluído") : (p.error || tr("Swarm failed", "Falha no Swarm")), p.ok ? "done" : "error");
    loadSwarms();
  }
  const sid = ev.session_id;
  if (sid && sid !== state.activeSessionId) {
    unreadDone.add(sid);
  }
  if (sid && sid === state.activeSessionId) {
    if (p.result) state.latestContext = p.result.context_usage;
    await loadSession().catch(() => {});
    const last = state.session && state.session.messages.at(-1);
    if (last && run && run.segments.some((s) => s.type !== "text")) {
      state.traces.set(last.id, run.segments.filter((s) => s.type !== "text"));
      renderTimeline();
    }
  }
  if (p.kind === "chat") {
    if (p.error) {
      toast(tr("Run error", "Erro na execução"), p.error, false);
      notifyUser(tr("Sweat Harness — Error", "Sweat Harness — Erro"), p.error, "error");
    } else if (p.result.status === "rate_limited") {
      toast(tr("Quota limit reached across chain", "Limite de cota em toda a cadeia"), p.result.failover_timeline, false);
      notifyUser(tr("Sweat Harness — Quota limit", "Sweat Harness — Limite de cota"), p.result.failover_timeline, "error");
    } else if (p.result.status === "budget_paused") {
      toast(tr("Session budget guardrail reached", "Teto de orçamento da sessão atingido"), "", false);
      notifyUser(tr("Sweat Harness — Budget guardrail", "Sweat Harness — Orçamento atingido"), tr("Review budget in Settings or approve to continue.", "Revise o teto nas configurações ou aprove para continuar."), "ask");
    } else if (!p.ok && !["cancelled", "denied"].includes(p.result.status)) {
      toast(tr("Run finished with an issue", "A execução terminou com problema"), p.result.failover_timeline, false);
      notifyUser(tr("Sweat Harness — Attention", "Sweat Harness — Atenção"), p.result.failover_timeline, "error");
    } else if (p.ok && (document.hidden || sid !== state.activeSessionId)) {
      notifyUser(tr("Sweat Harness — Done", "Sweat Harness — Concluído"), (run && run.prompt) || tr("Turn completed", "Turno concluído"), "done");
    }
  }
  renderRunState();
  renderLive();
  renderApprovals();
  refreshSessions();
  refreshFiles();
  const next = sid && (state.queue.get(sid) || []).shift();
  if (next) startChat(next, sid);
}

let liveFrame = 0;
function scheduleLive() {
  if (liveFrame) return;
  liveFrame = requestAnimationFrame(() => {
    liveFrame = 0;
    renderLive();
  });
}
let swarmFrame = 0;
function scheduleSwarm() {
  if (swarmFrame) return;
  swarmFrame = requestAnimationFrame(() => {
    swarmFrame = 0;
    renderSwarmPanel();
  });
}

// ---- RENDER: shell ----

function renderShell() {
  const st = state.status;
  const m = manifest();
  $("crumb-project-name").textContent = $("empty-project").textContent = st.project_name || "workspace";
  $("btn-switch-workdir").title = `${st.workdir} — ${tr("switch folder (/cd)", "trocar pasta (/cd)")}`;
  $("proxy-short").textContent = `Proxy ${st.bind_url.replace("http://", "")}/v1`;
  const spendEl = $("btn-api-spend");
  if (spendEl) {
    const spend = st.api_spend || { total_usd: 0, today_usd: 0, cache_read_tokens: 0, cache_saved_usd: 0 };
    const hasApiWorker = Object.values(workers()).some((w) => w.enabled !== false && w.type === "api");
    const showSpend = spend.total_usd > 0 || hasApiWorker;
    spendEl.hidden = !showSpend;
    if ($("api-spend-short")) {
      const savedTag = spend.cache_saved_usd >= 0.01 ? ` · -${formatUsd(spend.cache_saved_usd)} cache` : "";
      $("api-spend-short").textContent = `${formatUsd(spend.total_usd)} API${savedTag}`;
    }
    const cacheNote = spend.cache_read_tokens > 0
      ? ` · ${tr("Prompt cache saved:", "Cache economizou:")} ${formatUsd(spend.cache_saved_usd)} (${spend.cache_read_tokens} tok)`
      : "";
    spendEl.title = `${tr("API spend (24h / Total):", "Gasto de API (24h / Total):")} ${formatUsd(spend.today_usd)} / ${formatUsd(spend.total_usd)}${cacheNote} — ${tr("click to open Keys", "clique para abrir Chaves")}`;
  }
  $("left-workers-count").textContent = Object.values(workers()).filter((w) => w.enabled !== false).length;
  if ($("left-hub-count")) $("left-hub-count").textContent = (st.hub && st.hub.skills) || 0;
  $("left-swarm-badge").textContent = m.swarm && m.swarm.isolation === "subdir" ? "DIR" : "WT";
  const chain = (m.routing && m.routing.default_chain) || [];
  const ready = chain.some((id) => workers()[id] && workers()[id].enabled !== false);
  $("setup-hint").hidden = ready;
  $("setup-hint").innerHTML = ready
    ? ""
    : tr(
        `No active agent yet. <button class="link-btn" data-act="open-settings" data-tab="clis">Enable an installed CLI</button> or <button class="link-btn" data-act="open-settings" data-tab="routers">connect an API</button>.`,
        `Nenhum agente ativo ainda. <button class="link-btn" data-act="open-settings" data-tab="clis">Ativar um CLI instalado</button> ou <button class="link-btn" data-act="open-settings" data-tab="routers">conectar uma API</button>.`
      );
  renderComposerSelects();
  renderOverview();
}

/** Widths a select to its widest option (capped in CSS by max-width) so a short label never looks
 *  like an empty pill and the chevron always sits right after the text. */
function autoSizePill(select) {
  if (!select) return;
  const probe = document.createElement("span");
  probe.className = "pill-measure";
  probe.style.cssText = "position:absolute;visibility:hidden;white-space:nowrap;font:inherit;letter-spacing:inherit;padding-left:12px;padding-right:26px;";
  document.body.appendChild(probe);
  let widest = 0;
  // A blank option (the "Modelo: automático" placeholder) still needs room for its chevron; a
  // short label must never leave a pill that looks empty.
  for (const opt of select.options) {
    probe.textContent = (opt.textContent || "").trim();
    widest = Math.max(widest, probe.getBoundingClientRect().width);
  }
  if (!widest) {
    probe.textContent = select.getAttribute("aria-label") || " ";
    widest = probe.getBoundingClientRect().width;
  }
  probe.remove();
  select.style.width = widest ? Math.ceil(widest) + "px" : "";
}

function renderComposerSelects() {
  const chain = (manifest().routing && manifest().routing.default_chain) || [];
  const sel = $("composer-worker");
  const current = sel.dataset.ready ? sel.value : prefs.get("worker", "");
  const list = Object.entries(workers()).filter(([, w]) => w.enabled !== false);
  const lead = manifest().routing && manifest().routing.lead_worker;
  sel.innerHTML = options(
    [["", list.some(([id]) => id === lead) ? `${lead} + ${tr("team", "equipe")}` : `Auto-Failover (${chain.slice(0, 2).join(" → ") || tr("empty", "vazio")}${chain.length > 2 ? "…" : ""})`]].concat(
      list.map(([id, w]) => [id, `${id} · ${w.model || w.preset || w.command || w.type}`]),
      [["forger", tr("Forger · create custom agent", "Forger · criar agente personalizado")]]
    ),
    list.some(([id]) => id === current) || current === "forger" ? current : ""
  );
  if (state.status) sel.dataset.ready = "1";
  autoSizePill(sel);
  const prof = $("composer-profile");
  const defaultProf = (manifest().routing && manifest().routing.default_profile) || "default-coder";
  const wanted = prof.value || prefs.get("profile", "") || defaultProf;
  prof.innerHTML = options(state.profiles.map((p) => [p.id, p.name || p.id]), wanted);
  autoSizePill(prof);
  $("left-profiles-count").textContent = state.profiles.length;
  const modeEl = $("composer-mode");
  if (modeEl && !modeEl.dataset.ready) {
    const defaultMode = (manifest().routing && manifest().routing.default_mode) || "ask";
    modeEl.value = prefs.get("mode", "") || defaultMode;
    if (state.status) modeEl.dataset.ready = "1";
  }
  autoSizePill(modeEl);
  syncComposerModeVisual();

  // Models found on the user's keys + local LLMs, so a model can be picked right in the chat.
  const mdl = $("composer-model");
  if (mdl) {
    const saved = mdl.dataset.ready ? mdl.value : prefs.get("model", "");
    const groups = [];
    for (const [rid, rec] of Object.entries(state.models.routers || {})) {
      for (const m of rec.models || []) groups.push([`api|${rid}|${m}`, `${m} · ${rid}`]);
    }
    for (const l of state.models.local || []) {
      if (l.model) groups.push([`local|${l.worker}|${l.model}`, `${l.model} · ${l.worker}`]);
    }
    mdl.innerHTML = options([["", tr("Model: auto (worker)", "Modelo: automático (worker)")], ...groups], groups.some(([v]) => v === saved) ? saved : "");
    mdl.dataset.ready = "1";
    autoSizePill(mdl);
  }
}

/** Turns the picked model into a worker id (creating the api/local worker when needed). */
async function resolvePickedModel() {
  const mdl = $("composer-model");
  const v = mdl && mdl.value ? mdl.value : "";
  if (!v) return "";
  const [kind, a, b] = v.split("|");
  if (kind === "local") return a;
  try {
    const { worker_id } = await api("/api/config/model-worker", { body: { router: a, model: b } });
    await loadStatus();
    return worker_id;
  } catch (err) {
    toast(tr("Could not use this model", "Não foi possível usar esse modelo"), err.message, false);
    return "";
  }
}

function renderRunState() {
  const running = !!activeRun() || (state.swarmMode && !!swarmRun());
  $("btn-stop").hidden = !running;
  $("btn-send").title = running ? tr("Send when current run finishes", "Enviar quando a execução atual terminar") : tr("Send (Enter)", "Enviar (Enter)");
  renderThreads();
}

function sameDir(a, b) {
  return normDir(a) === normDir(b);
}

const collapsedProjects = new Set(
  (() => {
    try { return JSON.parse(prefs.get("collapsedProjects", "[]")); } catch { return []; }
  })()
);

function toggleProjectCollapse(key) {
  if (collapsedProjects.has(key)) collapsedProjects.delete(key);
  else collapsedProjects.add(key);
  prefs.set("collapsedProjects", JSON.stringify([...collapsedProjects]));
  renderThreads();
}

function renderProjects() {
  // Unified sidebar: projects and all their conversations render together in renderThreads().
  renderThreads();
}

function renderThreads() {
  const isRunning = (s) => !!runOf(s.id);
  const q = (($("threads-filter") && $("threads-filter").value) || "").trim().toLowerCase();
  const item = (s) => {
    const run = runOf(s.id);
    const waiting = run && run.approvals.size;
    const attn = !run && (s.needs_attention || unreadDone.has(s.id));
    const costBadge = s.cost_usd > 0 ? `<span class="cost-pill mono" title="${tr("Estimated API cost", "Custo estimado de API")}">${formatUsd(s.cost_usd)}</span>` : "";
    return `<div class="thread-item ${s.id === state.activeSessionId ? "active" : ""} ${s.pinned ? "is-pinned" : ""}" data-act="open-thread" data-id="${esc(s.id)}" title="${esc(s.workdir || "")}">
      ${run ? `<span class="thread-running-dot"></span>` : attn ? `<span class="thread-attn-dot" title="${tr("Needs your attention", "Precisa da sua atenção")}"></span>` : ""}
      <span class="thread-title">${esc(s.title || tr("New conversation", "Nova conversa"))}</span>
      ${waiting ? `<span class="badge warn">${tr("approve", "aprovar")}</span>` : ""}
      ${costBadge}
      <span class="thread-time mono">${relTime(s.updated_at_ms)}</span>
      <button class="thread-pin ${s.pinned ? "pinned" : ""}" data-act="pin-thread" data-id="${esc(s.id)}" data-pinned="${s.pinned ? "1" : "0"}" title="${s.pinned ? tr("Unpin conversation", "Desafixar conversa") : tr("Pin conversation", "Fixar conversa")}">★</button>
      <button class="thread-rename" data-act="rename-thread" data-id="${esc(s.id)}" title="${tr("Rename conversation", "Renomear conversa")}">✎</button>
      <button class="thread-del" data-act="delete-thread" data-id="${esc(s.id)}" data-confirm="${tr("Delete?", "Excluir?")}" title="${tr("Delete conversation", "Excluir conversa")}">✕</button>
    </div>`;
  };

  // Running conversations pinned at top across all projects
  const runningAll = state.sessions.filter(isRunning);
  $("group-running-wrap").hidden = runningAll.length === 0;
  $("threads-running").innerHTML = runningAll.map(item).join("");

  // Build unified project groups so EVERY conversation is visible directly in the sidebar,
  // organized by project folder without requiring clicking into a project first!
  const curDir = state.status ? state.status.workdir : "";
  const curKey = normDir(curDir);
  const groups = new Map(); // normDir -> { key, name, path, current, exists, sessions: [] }

  for (const p of state.projects || []) {
    const key = normDir(p.path);
    if (!key) continue;
    groups.set(key, {
      key,
      name: p.name || p.path,
      path: p.path,
      current: p.current || key === curKey,
      exists: p.exists !== false,
      sessions: [],
    });
  }
  if (curKey && !groups.has(curKey)) {
    groups.set(curKey, {
      key: curKey,
      name: (state.status && state.status.project_name) || curDir,
      path: curDir,
      current: true,
      exists: true,
      sessions: [],
    });
  }
  for (const s of state.sessions) {
    if (q && !(s.title || "").toLowerCase().includes(q) && !(s.workdir || "").toLowerCase().includes(q)) {
      continue;
    }
    const key = normDir(s.workdir) || "__other__";
    if (!groups.has(key)) {
      const parts = String(s.workdir || "").replace(/\\/g, "/").replace(/\/+$/, "").split("/");
      groups.set(key, {
        key,
        name: parts.pop() || tr("Other", "Outros"),
        path: s.workdir || "",
        current: key === curKey,
        exists: true,
        sessions: [],
      });
    }
    groups.get(key).sessions.push(s);
  }

  for (const g of groups.values()) {
    g.sessions.sort((a, b) => {
      if (!!a.pinned !== !!b.pinned) return a.pinned ? -1 : 1;
      return (b.updated_at_ms || 0) - (a.updated_at_ms || 0);
    });
  }
  const ordered = [...groups.values()]
    .filter((g) => !q || g.sessions.length > 0 || g.name.toLowerCase().includes(q))
    .sort((a, b) => {
      if (a.current !== b.current) return a.current ? -1 : 1;
      const at = a.sessions[0] ? a.sessions[0].updated_at_ms || 0 : 0;
      const bt = b.sessions[0] ? b.sessions[0].updated_at_ms || 0 : 0;
      if (at !== bt) return bt - at;
      return a.name.localeCompare(b.name);
    });

  const box = $("projects-list");
  if (box) {
    box.innerHTML = ordered.length
      ? ordered.map((g) => {
          const isCollapsed = !q && collapsedProjects.has(g.key);
          const threadsHtml = g.sessions.length
            ? g.sessions.map(item).join("")
            : `<div class="muted-xs proj-empty">${tr("No conversations yet.", "Nenhuma conversa ainda.")}</div>`;
          return `<div class="proj-group ${g.current ? "is-current" : ""} ${isCollapsed ? "is-collapsed" : ""}">
            <div class="proj-head">
              <button type="button" class="proj-toggle" data-act="toggle-project-group" data-key="${esc(g.key)}" title="${esc(g.path)}${g.exists === false ? tr(" (folder not found)", " (pasta não encontrada)") : ""}">
                <span class="proj-chev">${isCollapsed ? "▸" : "▾"}</span>
                <svg class="project-icon" width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" aria-hidden="true"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>
                <span class="project-name">${esc(g.name)}</span>
                <span class="project-count mono">${g.sessions.length}</span>
              </button>
              <button type="button" class="proj-new-btn" data-act="new-in-project" data-path="${esc(g.path)}" title="${tr("New conversation in this project", "Nova conversa neste projeto")}">+</button>
            </div>
            <div class="proj-threads">${threadsHtml}</div>
          </div>`;
        }).join("")
      : `<div class="muted-xs pad">${q ? tr("No matching conversations.", "Nenhuma conversa encontrada.") : `<button type="button" class="link-btn" data-act="open-workdir-modal">${tr("Open a folder", "Abrir uma pasta")}</button>`}</div>`;
  }

  const cur = state.sessions.find((s) => s.id === state.activeSessionId);
  $("crumb-thread-title").textContent = (cur && cur.title) || tr("New conversation", "Nova conversa");
}

// ---- RENDER: conversation ----

const TOOL_ICON = { running: "◌", ok: "✓", error: "✕" };

function toolCard(t) {
  if (t.name === "delegate") t = { ...t, name: tr("delegated to", "repassado para") };
  return `<details class="tool-card ${esc(t.status)}">
    <summary><span class="tool-status">${TOOL_ICON[t.status] || "•"}</span><span class="mono tool-name">${esc(t.name)}</span><span class="mono tool-detail">${esc(t.detail || "")}</span></summary>
    ${t.detail ? `<pre class="mono">${esc(t.detail)}</pre>` : ""}${t.output ? `<pre class="mono">${esc(t.output)}</pre>` : ""}
  </details>`;
}

function segmentHtml(s) {
  if (s.type === "tool") return toolCard(s);
  if (s.type === "failover") {
    return `<div class="failover-note"><strong>${esc(s.from)}</strong> → <strong>${esc(s.to)}</strong><span>${esc(s.reason)}</span></div>`;
  }
  // The handoff block is addressed to the harness; its result appears as a card.
  const text = s.text.replace(/<sweat-handoff>[\s\S]*?(<\/sweat-handoff>|$)/g, "").replace(/<(s(w(e(a(t(-[a-z]*)?)?)?)?)?)?$/, "");
  return text.trim() ? `<div class="md-body">${renderMarkdown(text)}</div>` : "";
}

/** What another agent is doing right now with the task it received. */
function laneHtml(lane) {
  if (!lane) return "";
  return `<div class="lane-live"><div class="mono"><span class="spinner-dot"></span> ${esc(lane.worker)}</div>${lane.tool ? `<div class="muted-xs mono clip">${esc(lane.tool)}</div>` : ""}<div class="muted-xs lane-text">${esc(lane.text.slice(-400))}</div></div>`;
}

const imagesHtml = (paths) =>
  (paths || [])
    .map((p) => `<figure class="chat-image"><img src="${esc(imageUrl(p))}" alt="${tr("Generated image", "Imagem gerada")}" loading="lazy" data-act="zoom-image" data-path="${esc(p)}" /><figcaption class="mono" title="${esc(p)}">${esc(p.split(/[\\/]/).pop())}</figcaption></figure>`)
    .join("");

/** The stored result does not repeat its arguments; they are in the message that made the call. */
function callDetail(msgs, i) {
  const id = msgs[i].tool_call_id;
  const from = msgs.slice(0, i).findLast((m) => (m.tool_calls || []).some((c) => c.id === id));
  const a = (from && from.tool_calls.find((c) => c.id === id).arguments) || {};
  return a.to ? `${a.to}: ${a.task}` : a.path || a.command || a.prompt || a.query || a.pattern || "";
}

function userBubble(text, snapshot, extra = "", msgId = "", images = [], mode = "") {
  const long = text.length > 1600;
  const body = long
    ? `<details class="long-prompt"><summary>${esc(text.slice(0, 500))}…</summary>${esc(text.slice(500))}</details>`
    : esc(text);
  const modeTag = mode === "plan" ? `<span class="badge plan-badge mono">PLAN</span> ` : "";
  const imgs = images && images.length ? `<div class="user-images">${imagesHtml(images)}</div>` : "";
  const turnActions = msgId
    ? `<span class="user-turn-actions">
        <button class="msg-act-btn danger" data-act="rewind-msg" data-msg-id="${esc(msgId)}" data-has-snap="${snapshot ? "1" : "0"}" data-confirm="${snapshot ? tr("Rewind chat & restore files to before this message?", "Voltar conversa e arquivos para antes desta mensagem?") : tr("Rewind chat to before this message?", "Voltar conversa para antes desta mensagem?")}" title="${tr("Rewind conversation (and files if snapshotted) to before this message", "Voltar conversa e arquivos para antes desta mensagem")}">↺ ${tr("Rewind", "Voltar")}</button>
        <button class="msg-act-btn" data-act="fork-msg" data-msg-id="${esc(msgId)}" title="${tr("Fork conversation from this point", "Ramificar conversa a partir deste ponto")}">⑂ ${tr("Fork", "Fork")}</button>
      </span>`
    : snapshot
      ? `<button class="msg-act-btn danger undo-turn" data-act="rollback" data-tree="${esc(snapshot)}" data-confirm="${tr("Restore files?", "Restaurar os arquivos?")}" title="${tr("Restore workspace files to before this message", "Volta os arquivos do projeto para antes desta mensagem")}">↶ ${tr("Undo", "Desfazer")}</button>`
      : "";
  return `<div class="msg-user-pill">${modeTag}${body}${imgs}</div>${turnActions}${extra}`;
}

function renderTimeline() {
  const sess = state.session;
  const msgs = (sess && sess.messages) || [];
  const box = $("timeline-scroll");
  const stick = box.scrollHeight - box.scrollTop - box.clientHeight < 80;
  let turns = 0;
  let html = "";
  msgs.forEach((m, i) => {
    if (m.role === "user") {
      turns++;
      html += `<div class="msg-user-wrap" id="turn-${turns}">${userBubble(m.content, m.snapshot, "", m.id, m.images || [], m.mode || "")}</div>`;
    } else if (m.role === "assistant") {
      const isLast = i === msgs.length - 1;
      const attempts = isLast ? sess.attempts || [] : [];
      const trace = (state.traces.get(m.id) || []).map(segmentHtml).join("");
      const planCta = m.mode === "plan" && isLast && !activeRun()
        ? `<div class="plan-card-cta">
            <span class="badge plan-badge mono">PLAN MODE</span>
            <span class="muted-xs">${tr("Read-only plan ready for review.", "Plano somente leitura pronto para revisão.")}</span>
            <button type="button" class="btn btn-primary sm" data-act="approve-plan">${tr("Approve & Execute Plan", "Aprovar e Executar Plano")}</button>
          </div>`
        : "";
      html += `<div class="msg-assistant">
        ${trace}
        ${m.content.trim() ? `<div class="md-body">${renderMarkdown(m.content)}</div>` : ""}
        ${imagesHtml(m.images)}
        ${planCta}
        ${attempts.length ? `<details class="turn-trace"><summary>▸ <span class="mono">${esc(sess.failover_timeline)}</span></summary>
          <div class="turn-trace-body">${attempts
            .map((a) => `<div class="mono">[${esc(a.status)}] ${esc(a.worker_id)} (${esc(a.model)}) · ${(a.elapsed_ms / 1000).toFixed(1)}s · ${a.prompt_tokens + a.completion_tokens} tok${a.cache_read_tokens > 0 ? ` (${a.cache_read_tokens} cached)` : ""}${a.error_message ? ` — ${esc(a.error_message)}` : ""}</div>`)
            .join("")}</div></details>` : ""}
        ${m.content.trim() ? `<div class="msg-actions">
          <button class="msg-act-btn" data-act="copy-message" data-idx="${i}">${tr("Copy", "Copiar")}</button>
          ${m.id ? `<button class="msg-act-btn" data-act="fork-msg" data-msg-id="${esc(m.id)}" title="${tr("Fork conversation from this reply", "Ramificar conversa a partir desta resposta")}">⑂ ${tr("Fork", "Fork")}</button>` : ""}
          ${m.worker ? `<span class="mono">${esc(m.worker)}</span>` : ""}
          ${m.cost_usd > 0 ? `<span class="cost-pill mono" title="${tr("Estimated API cost for this reply", "Custo estimado de API desta resposta")}">${formatUsd(m.cost_usd)}</span>` : ""}
          ${m.worker === "swarm" ? `<button class="msg-act-btn" data-act="open-colony">${tr("Open Bat Swarm", "Abrir Colônia Swarm")}</button>` : ""}
          <span class="mono">${relTime(m.created_at_ms)}</span>
        </div>` : ""}
      </div>`;
    } else if (m.role === "tool") {
      html += toolCard({ name: m.tool_name || "tool", detail: callDetail(msgs, i), output: m.content.slice(0, 4000), status: "ok" }) + imagesHtml(m.images);
    } else {
      html += `<details class="turn-trace"><summary>▸ ${tr("Harness Update", "Atualização do Harness")}</summary><div class="turn-trace-body mono">${esc(m.content.slice(0, 1500))}</div></details>`;
    }
  });
  $("messages-list").innerHTML = html;
  if ($("btn-export-chat")) $("btn-export-chat").hidden = msgs.length === 0;
  $("turn-dots").innerHTML = Array.from({ length: Math.min(turns, 18) }, (_, k) => {
    const n = turns > 18 ? turns - 17 + k : k + 1;
    return `<div class="turn-dot ${n === turns ? "active" : ""}" data-act="jump-turn" data-turn="turn-${n}" title="${tr(`Jump to message ${n}`, `Ir para a mensagem ${n}`)}"></div>`;
  }).join("");
  renderLive();
  if (stick || !msgs.length) box.scrollTop = box.scrollHeight;
}

function renderLive() {
  const run = activeRun();
  const box = $("timeline-scroll");
  const stick = box.scrollHeight - box.scrollTop - box.clientHeight < 80;
  const msgs = (state.session && state.session.messages) || [];
  $("empty-stage").hidden = msgs.length > 0 || !!run;
  if (!run) {
    $("live-run").innerHTML = "";
    return;
  }
  // The server stores the prompt before the first token, so it may already be in the transcript.
  const last = msgs.findLast((m) => m.role === "user");
  const shown = last && last.content.slice(0, 200) === run.prompt.slice(0, 200) && msgs.at(-1).role !== "assistant";
  const open = [...document.querySelectorAll("#live-run details[open]")].map((d) => d.dataset.key);
  const queued = state.queue.get(run.session_id) || [];
  $("live-run").innerHTML = `${shown ? "" : `<div class="msg-user-wrap">${userBubble(run.prompt)}</div>`}
    <div class="msg-assistant">
      ${run.segments.map((s, i) => (s.type === "tool" ? segmentHtml(s).replace("<details ", `<details data-key="${i}" `) + (s.status === "running" ? laneHtml(run.lanes.get(s.id)) : "") : segmentHtml(s))).join("")}
      ${run.kind === "image" ? laneHtml(run.lanes.get("image")) : ""}
      <div class="working-line"><span class="spinner-dot"></span><span>${run.approvals.size ? tr("Waiting for your approval", "Aguardando sua aprovação") : run.kind === "image" ? tr("Generating image…", "Gerando imagem…") : tr(`Working${run.worker ? ` with ${esc(run.worker)}` : ""}…`, `Trabalhando${run.worker ? ` com ${esc(run.worker)}` : ""}…`)}</span></div>
    </div>
    ${queued.map((q) => `<div class="msg-user-wrap queued">${userBubble(q.prompt)}<span class="muted-xs">${tr("queued", "na fila")}</span></div>`).join("")}`;
  open.forEach((k) => {
    const d = document.querySelector(`#live-run details[data-key="${k}"]`);
    if (d) d.open = true;
  });
  if (stick) box.scrollTop = box.scrollHeight;
}

const getActionLabel = (action) => ({
  cli_worker: tr("Start agent", "Iniciar agente"),
  shell: tr("Run command", "Executar comando"),
  edit: tr("Edit file", "Editar arquivo"),
  multi_edit: tr("Multi-edit file", "Editar vários trechos"),
  write: tr("Write file", "Gravar arquivo"),
  delete_file: tr("Delete file", "Excluir arquivo"),
  read: tr("Read file", "Ler arquivo"),
  list_dir: tr("List folder", "Listar pasta"),
  git_status: tr("Git status", "Status do Git"),
  web_fetch: tr("Fetch URL", "Baixar página web"),
  todo_write: tr("Update checklist", "Atualizar checklist"),
  launch_swarm: tr("Launch Bat Swarm", "Iniciar Colônia Swarm"),
  generate_image: tr("Generate image", "Gerar imagem"),
  mcp: tr("Call MCP tool", "Chamar tool MCP"),
  mcp_call_tool: tr("Call MCP tool", "Chamar tool MCP"),
  budget_limit: tr("Session budget limit", "Teto de orçamento da sessão"),
  external_directory: tr("Access outside project", "Acessar fora do projeto"),
})[action] || action;

function renderApprovals() {
  // Kept apart from the streaming block so typing in the pattern field survives new tokens.
  const list = [...state.runs.values()]
    .filter((r) => !r.session_id || r.session_id === state.activeSessionId)
    .flatMap((r) => [...r.approvals.values()]);
  const box = $("live-approvals");
  const wanted = new Set(list.map((a) => a.approval_id));
  [...box.children].forEach((el) => wanted.has(el.dataset.approval) || el.remove());
  for (const a of list) {
    if (box.querySelector(`[data-approval="${a.approval_id}"]`)) continue;
    const el = document.createElement("div");
    el.className = "approval-card";
    el.dataset.approval = a.approval_id;
    el.setAttribute("role", "alertdialog");
    el.innerHTML = `<div class="approval-head"><span class="badge warn">${tr("Permission", "Permissão")}</span><strong>${esc(getActionLabel(a.action))}</strong>${a.lane ? `<span class="muted-xs mono">lane ${esc(a.lane)}</span>` : ""}</div>
      <div class="mono approval-resource">${esc(a.resource)}</div>
      ${a.detail && a.detail !== a.resource ? `<pre class="mono approval-detail">${esc(a.detail)}</pre>` : ""}
      <label class="field"><span class="field-label">${tr('Pattern used for "Allow always" (* matches any text)', 'Padrão usado em "Permitir sempre" (* vale para qualquer trecho)')}</span><input class="mono" value="${esc(a.pattern)}" /></label>
      <div class="btn-row">
        <button class="btn btn-ghost" data-act="approve" data-decision="deny">${tr("Deny", "Negar")}</button>
        <button class="btn btn-ghost" data-act="approve" data-decision="always">${tr("Allow always", "Permitir sempre")}</button>
        <button class="btn btn-primary" data-act="approve" data-decision="once">${tr("Allow once", "Permitir 1x")}</button>
      </div>`;
    box.appendChild(el);
    notifyUser(tr("Sweat Harness — Approval needed", "Sweat Harness — Aprovação necessária"), `${getActionLabel(a.action)}: ${a.resource}`, "ask");
    $("timeline-scroll").scrollTop = $("timeline-scroll").scrollHeight;
  }
  scheduleLive();
}

// ---- RENDER: inspector ----

function renderOverview() {
  const chain = (manifest().routing && manifest().routing.default_chain) || [];
  $("overview-chain").innerHTML = chain.length
    ? chain.map((w) => `<span class="chain-pill ${workers()[w] && workers()[w].enabled === false ? "off" : ""}">${esc(w)}</span>`).join("<span>→</span>")
    : `<span class="muted-xs">${tr("No chain configured", "Sem cadeia configurada")}</span>`;
  const sess = state.session;
  const snaps = [...new Set((sess && sess.snapshots) || [])].slice(-5).reverse();
  $("overview-snapshots").innerHTML = snaps.length
    ? snaps.map((s) => `<div class="snap-row"><span>${esc(s.slice(0, 12))}</span><button class="link-btn" data-act="rollback" data-tree="${esc(s)}" data-confirm="${tr("Confirm?", "Confirmar?")}">${tr("Restore", "Restaurar")}</button></div>`).join("")
    : tr("No snapshots captured yet.", "Nenhum snapshot capturado ainda.");
  const ctx = state.latestContext;
  const total = sess ? (sess.total_prompt_tokens || 0) + (sess.total_completion_tokens || 0) : 0;
  const sessCost = sess ? Number(sess.total_cost_usd || 0) : 0;
  const cacheRead = sess ? Number(sess.total_cache_read_tokens || 0) : 0;
  const cacheSaved = sess ? Number(sess.total_cache_saved_usd || 0) : 0;
  const promptTotal = sess ? Number(sess.total_prompt_tokens || 0) : 0;
  const cacheHitPct = promptTotal > 0 ? Math.min(100, Math.round((cacheRead / promptTotal) * 100)) : 0;
  $("insp-tokens-badge").textContent = total > 9999 ? `${Math.round(total / 1000)}k` : total;
  const costRow = sessCost > 0
    ? `<div class="ctx-bucket-row mono"><span><i class="dot" style="background:#4ade80"></i>${tr("API Spend (this chat)", "Gasto de API (esta conversa)")}</span><span class="cost-pill">${formatUsd(sessCost)}</span></div>`
    : "";
  const cacheRow = cacheRead > 0
    ? `<div class="ctx-bucket-row mono"><span><i class="dot" style="background:#34d399"></i>${tr("Prompt Cache Hits", "Acertos de Cache")}</span><span class="cache-pill">${cacheHitPct}%${cacheSaved >= 0.001 ? ` · -${formatUsd(cacheSaved)}` : ""}</span></div>`
    : "";
  if (!ctx) {
    $("xray-pct").textContent = sessCost > 0 ? formatUsd(sessCost) : "";
    $("xray-bar").innerHTML = "";
    $("xray-buckets").innerHTML = `${costRow}${cacheRow}<div class="muted-xs">${tr("Send a message to measure tokens by category.", "Envie uma mensagem para medir tokens por categoria.")}</div>`;
    return;
  }
  const colors = ["#7AB7FF", "#5EEAD4", "#C4A5FF", "#FBBF24", "#F0445E"];
  $("xray-pct").textContent = `${ctx.utilization_pct.toFixed(1)}%`;
  const sum = Math.max(ctx.total_tokens, 1);
  $("xray-bar").innerHTML = ctx.buckets
    .map((b, i) => `<div style="width:${b.tokens ? Math.max((b.tokens / sum) * 100, 3) : 0}%;background:${colors[i % 5]}"></div>`)
    .join("");
  $("xray-buckets").innerHTML =
    ctx.buckets
      .map((b, i) => `<div class="ctx-bucket-row mono"><span><i class="dot" style="background:${colors[i % 5]}"></i>${esc(b.label)}</span><span>${b.tokens}</span></div>`)
      .join("") + costRow + cacheRow;
}

function renderDiffPanel() {
  const d = state.diff || { branch: "", changed: [], diff: "" };
  const changed = d.changed || [];
  $("diff-branch").textContent = d.branch ? `git · ${d.branch}` : tr("no Git repository", "sem repositório Git");
  if ($("diff-commit-bar")) $("diff-commit-bar").hidden = !d.branch || changed.length === 0;
  if ($("diff-hint")) {
    $("diff-hint").hidden = !(d.diff || "").trim();
    $("diff-hint").textContent = tr("Click any diff line to send a review comment to the agent.", "Clique em qualquer linha do diff para mandar comentário ao agente.");
  }
  $("diff-files-list").innerHTML =
    changed.map((c) => `<div class="file-row diff-file-row mono">
      <span class="diff-file-main" title="${esc(c.path)}"><span class="diff-code">${esc(c.code)}</span> ${esc(c.path)}</span>
      <span class="diff-file-btns">
        <button type="button" class="diff-mini-btn" data-act="diff-comment-file" data-path="${esc(c.path)}" title="${tr("Comment on this file to the agent", "Comentar sobre este arquivo para o agente")}">💬</button>
        <button type="button" class="diff-mini-btn danger" data-act="diff-revert-file" data-path="${esc(c.path)}" data-confirm="${tr("Revert?", "Reverter?")}" title="${tr("Revert changes in this file", "Reverter alterações neste arquivo")}">↺</button>
      </span>
    </div>`).join("") ||
    `<div class="muted-xs">${tr("No modified files.", "Nenhum arquivo alterado.")}</div>`;
  $("diff-viewer").innerHTML = (d.diff || "").trim() ? renderDiff(d.diff) : tr("No pending changes in workspace.", "Sem alterações pendentes no workspace.");
}

function renderFilesTree() {
  const q = $("files-filter").value.trim().toLowerCase();
  $("files-tree").innerHTML =
    state.files
      .filter((f) => !f.is_dir && (!q || f.path.toLowerCase().includes(q)))
      .slice(0, 200)
      .map((f) => `<button class="file-row mono" data-act="open-file" data-path="${esc(f.path)}">${esc(f.path)}</button>`)
      .join("") || `<div class="muted-xs">${tr("No files found.", "Nenhum arquivo encontrado.")}</div>`;
}

function renderTelemetry() {
  $("insp-tasks-badge").textContent = state.telemetry.length;
  $("insp-telemetry-feed").innerHTML =
    state.telemetry
      .slice(0, 60)
      .map((t) => `<div class="file-row mono" title="${esc(t.detail)}"><span class="${t.status === "ok" || t.status === "completed" ? "" : "bad"}">[${esc(t.category)}]</span> ${esc(t.name)} · ${esc(t.status)} · ${t.elapsed_ms}ms</div>`)
      .join("") || `<div class="muted-xs">${tr("No recent events.", "Sem eventos recentes.")}</div>`;
}

const getLaneStatus = (status) => ({
  completed: tr("completed", "concluída"),
  merged: tr("merged", "mesclada"),
  failed: tr("failed", "falhou"),
  rate_limited: tr("rate limited", "sem cota"),
  cancelled: tr("cancelled", "cancelada"),
})[status] || status;

const rejected = (w) => w.status === "completed" && !!w.review && !w.review.approved;

function renderSwarmPanel() {
  const el = $("insp-swarm-lanes");
  const live = swarmRun();
  $("insp-swarm-badge").textContent = live ? "●" : state.swarms.length;
  const open = new Set([...el.querySelectorAll("details[open]")].map((d) => d.dataset.key));
  const det = (key, title, body) => `<details data-key="${esc(key)}" ${open.has(key) ? "open" : ""}><summary>${title}</summary>${body}</details>`;
  let html = "";
  if (live) {
    html += `<div class="modal-card swarm-mini-card">
      <div class="swarm-mini-head">
        ${batAvatarSvg({ coordinator: true, size: 32, animated: true })}
        <div class="swarm-mini-meta">
          <div class="panel-title"><span>${tr("Live Bat Swarm", "Colônia ao vivo")}</span><button class="link-btn" data-act="cancel-run" data-id="${esc(live.run_id)}">${tr("Stop", "Parar")}</button></div>
          <div class="muted-xs clip">${esc(live.prompt)}</div>
        </div>
      </div>
      ${[...live.lanes].map(([id, l], idx) => `<div class="lane-live lane-bat-row">
        ${batAvatarSvg({ coordinator: false, index: idx, size: 24, animated: l.status !== "completed" && l.status !== "failed" })}
        <div class="lane-bat-info">
          <div class="mono">${esc(l.title || id)} · ${esc(l.worker)}</div>
          ${l.tool ? `<div class="muted-xs mono clip">${esc(l.tool)}</div>` : ""}<div class="muted-xs lane-text">${esc((l.text || "").slice(-160))}</div>
        </div>
      </div>`).join("") || `<div class="muted-xs">${tr("Planning subtasks…", "Planejando subtarefas…")}</div>`}
      <button type="button" class="btn btn-secondary sm" style="width:100%" data-act="open-colony" data-id="__live__">${tr("Open Colony View", "Abrir Visão da Colônia")}</button>
    </div>`;
  }
  html += state.swarms
    .map((s) => {
      const pending = !s.discarded && s.workers.some((w) => w.status !== "merged" && w.workdir);
      const done = s.workers.filter((w) => ["completed", "merged"].includes(w.status)).length;
      return `<div class="modal-card swarm-mini-card">
        <div class="swarm-mini-head">
          ${batAvatarSvg({ coordinator: true, size: 32, animated: false, status: s.status })}
          <div class="swarm-mini-meta">
            <div class="panel-title">
              <span class="clip" title="${esc(s.goal)}">${esc(s.goal)}</span>
              <button type="button" class="link-btn" data-act="open-colony" data-id="${esc(s.swarm_id)}">${tr("Open", "Abrir")}</button>
            </div>
            <div class="muted-xs mono">${done}/${s.workers.length} ${tr("bats", "morcegos")}${s.total_cost_usd > 0 ? ` · ${formatUsd(s.total_cost_usd)}` : ""}</div>
          </div>
        </div>
        ${s.workers.map((w) => det(`${s.swarm_id}-${w.task_id}`,
          `<span class="badge ${w.status === "merged" || (w.status === "completed" && !rejected(w)) ? "ok" : "bad"}">${esc(rejected(w) ? tr("rejected", "reprovada") : getLaneStatus(w.status))}</span> ${esc(w.title || w.task_id)}${w.cost_usd > 0 ? ` <span class="cost-pill mono">${formatUsd(w.cost_usd)}</span>` : ""}`,
          `<div class="muted-xs mono">${esc(w.failover_timeline)}</div>
           ${w.review ? `<div class="muted-xs"><strong>${w.review.approved ? tr("Approved", "Aprovada") : tr("Rejected", "Reprovada")} ${tr("by", "por")} ${esc(w.review.reviewer)}</strong> ${esc(w.review.notes)}</div>` : ""}
           <div class="md-body small">${renderMarkdown(w.output.slice(0, 3000))}</div>
           ${w.git_diff ? `<pre class="diff-viewer mono">${renderDiff(w.git_diff)}</pre>` : `<div class="muted-xs">${tr("No file changes.", "Sem alterações de arquivo.")}</div>`}
           ${rejected(w) && !s.discarded ? `<button class="btn btn-ghost sm" data-act="swarm-merge" data-id="${esc(s.swarm_id)}" data-task="${esc(w.task_id)}" data-confirm="${tr("Merge rejected?", "Mesclar reprovada?")}">${tr("Merge anyway", "Mesclar mesmo assim")}</button>` : ""}`)).join("")}
        ${pending ? `<div class="btn-row"><button class="btn btn-ghost sm" data-act="swarm-discard" data-id="${esc(s.swarm_id)}" data-confirm="${tr("Discard all?", "Descartar tudo?")}">${tr("Discard", "Descartar")}</button>
          <button class="btn btn-primary sm" data-act="swarm-merge" data-id="${esc(s.swarm_id)}">${tr("Merge approved", "Mesclar aprovadas")}</button></div>` : ""}</div>`;
    })
    .join("");
  el.innerHTML = html || `<div class="muted-xs">${tr("No Bat Swarm yet. Describe a Swarm in chat (e.g. \"create a swarm with 3 subagents...\") or click New Swarm.", "Nenhum Swarm ainda. Peça no chat (ex.: \"crie um swarm com 3 subagentes...\") ou clique em Novo Swarm.")}</div>`;
  // Floating live Bat Swarm banner above composer when a Swarm is actively running
  const banner = $("live-swarm-banner");
  if (banner) {
    if (live) {
      const total = live.lanes.size;
      const done = [...live.lanes.values()].filter((l) => ["completed", "merged"].includes(l.status)).length;
      banner.hidden = false;
      banner.innerHTML = `<div class="live-swarm-banner-inner">
        ${batAvatarSvg({ coordinator: true, size: 26, animated: true })}
        <span class="clip"><strong>${tr("Bat Swarm flying", "Colônia Swarm em voo")}</strong> · ${total ? `${done}/${total}` : tr("planning…", "planejando…")} · ${esc((live.prompt || "").slice(0, 60))}</span>
        <button type="button" class="btn btn-secondary sm" data-act="open-colony" data-id="__live__">${tr("Open Colony", "Abrir Colônia")}</button>
      </div>`;
    } else {
      banner.hidden = true;
      banner.innerHTML = "";
    }
  }
  refreshColonyModal();
}

function selectPanel(name) {
  $("right-rail").classList.remove("collapsed");
  document.querySelectorAll(".insp-row").forEach((r) => r.classList.toggle("active", r.dataset.panel === name));
  document.querySelectorAll(".insp-panel").forEach((p) => p.classList.toggle("active", p.id === `panel-${name}`));
  if (name === "review" || name === "files") loadFilesAndDiff();
  if (name === "terminal") $("terminal-cmd").focus();
}

// ---- ACTIONS ----

function newThread() {
  state.activeSessionId = null;
  state.session = null;
  state.latestContext = null;
  rememberActiveSession("");
  renderTimeline();
  renderApprovals();
  renderRunState();
  renderOverview();
  $("composer-input").focus();
}

async function openThread(id) {
  if (!id) return;
  state.activeSessionId = id;
  state.latestContext = null;
  const sess = state.sessions.find((s) => s.id === id);
  if (sess && state.status && sess.workdir && !sameDir(sess.workdir, state.status.workdir)) {
    // The next message must run in the project this conversation belongs to.
    try {
      await api("/api/workdir", { body: { path: sess.workdir } });
      await loadStatus();
      loadFilesAndDiff();
    } catch {
      toast(tr("This conversation's original folder no longer exists", "A pasta original desta conversa não existe mais"), sess.workdir, false);
    }
  }
  rememberActiveSession(id, sess && sess.workdir);
  await loadSession(id);
  $("timeline-scroll").scrollTop = $("timeline-scroll").scrollHeight;
  renderRunState();
  renderApprovals();
}

async function startChat(job, sessionId) {
  const run_id = newRunId();
  const sid = sessionId || `sess_${run_id.slice(4)}`;
  if (!sessionId) {
    state.activeSessionId = sid;
    if (!state.sessions.some((s) => s.id === sid)) {
      state.sessions.unshift({
        id: sid,
        title: (job.prompt || tr("New conversation", "Nova conversa")).slice(0, 64),
        workdir: (state.status && state.status.workdir) || "",
        status: "running",
        updated_at_ms: Date.now(),
        cost_usd: 0,
      });
    }
  }
  rememberActiveSession(sid);
  track(run_id, { session_id: sid, prompt: job.prompt || tr("Review current diff", "Revisar o diff atual"), pending: true });
  renderRunState();
  renderLive();
  $("timeline-scroll").scrollTop = $("timeline-scroll").scrollHeight;
  try {
    await api("/api/run", { body: { ...job, run_id, session_id: sid } });
  } catch (err) {
    state.runs.delete(run_id);
    if (!sessionId && state.activeSessionId === sid) {
      state.activeSessionId = null;
      state.sessions = state.sessions.filter((s) => s.id !== sid);
    }
    renderRunState();
    renderLive();
    if (job.typed && !$("composer-input").value) $("composer-input").value = job.typed;
    toast(tr("Could not start run", "Não foi possível iniciar"), err.message, false);
  }
}

function chatJob(prompt, extra = {}) {
  const modeVal = ($("composer-mode") && $("composer-mode").value) || "ask";
  const images = (state.pendingImages || []).map((i) => i.path);
  return {
    prompt,
    typed: prompt,
    profile: $("composer-profile").value || "default-coder",
    worker: $("composer-worker").value || "",
    auto_approve: modeVal === "turbo",
    mode: modeVal === "plan" ? "plan" : undefined,
    images,
    ...extra,
  };
}

function submitChat(job) {
  if (activeRun()) {
    const q = state.queue.get(state.activeSessionId) || [];
    q.push(job);
    state.queue.set(state.activeSessionId, q);
    renderLive();
    return;
  }
  startChat(job, state.activeSessionId);
}

export async function launchSwarm(goal, merge, extra = {}) {
  if (swarmRun()) return toast(tr("A Swarm is already running", "Já existe um Swarm em execução"), "", false);
  const run_id = newRunId();
  selectPanel("swarm");
  track(run_id, { kind: "swarm", prompt: goal, pending: true });
  renderSwarmPanel();
  renderRunState();
  try {
    await api("/api/swarm", { body: { goal, merge, run_id, auto_approve: $("composer-mode").value === "turbo", ...extra } });
  } catch (err) {
    state.runs.delete(run_id);
    renderSwarmPanel();
    renderRunState();
    throw err;
  }
}

async function imageInChat(prompt) {
  if (activeRun()) return toast(tr("Wait for the current run to finish", "Espere a execução atual terminar"), "", false);
  const ratio = prompt.match(/\s(\d+:\d+)$/);
  const run_id = newRunId();
  const sid = state.activeSessionId;
  // Shown right away; the server creates the conversation when there is none.
  track(run_id, { kind: "image", session_id: sid || run_id, prompt: `/image ${prompt}`, pending: true });
  if (!sid) state.activeSessionId = run_id;
  const mine = state.activeSessionId;
  renderLive();
  renderRunState();
  try {
    const res = await api("/api/image", {
      raw: true,
      body: { prompt: ratio ? prompt.slice(0, ratio.index) : prompt, aspect_ratio: ratio ? ratio[1] : "1:1", session_id: sid || "", chat: true, run_id },
    });
    if (state.activeSessionId === mine) state.activeSessionId = res.session_id;
    if (!res.ok) toast(tr("Failed to generate image", "Falha ao gerar imagem"), res.error, false);
  } catch (err) {
    if (state.activeSessionId === mine) state.activeSessionId = sid;
    toast(tr("Failed to generate image", "Falha ao gerar imagem"), err.message, false);
  } finally {
    state.runs.delete(run_id);
    await Promise.allSettled([loadSessions(), loadSession(), loadImages()]);
    renderRunState();
  }
}

export async function switchWorkdir(path) {
  await api("/api/workdir", { body: { path } });
  closeModal();
  state.activeSessionId = null;
  state.session = null;
  await loadAll();
  await loadCustomCommands();
  toast(tr("Project opened", "Projeto aberto"), state.status.workdir);
}

async function openWorkdirModal() {
  const { current, recent } = await api("/api/workdirs");
  openModal(
    tr("Open project folder", "Abrir pasta do projeto"),
    `<label class="field"><span class="field-label">${tr("Full path", "Caminho completo")}</span>
      <div class="inline-row"><input id="m-workdir" class="mono" value="${esc(current)}" /><button class="btn btn-ghost" data-act="pick-folder">${tr("Browse…", "Procurar…")}</button></div>
      <span class="field-hint">${tr("If the folder contains a sweat.yaml, it is applied automatically.", "Se a pasta tiver um sweat.yaml, ele passa a valer automaticamente.")}</span></label>
    ${recent.length ? `<div class="mini-list"><div class="group-label">${tr("Recent", "Recentes")}</div>${recent.map((d) => `<button class="file-row mono" data-act="open-recent" data-path="${esc(d)}">${esc(d)}</button>`).join("")}</div>` : ""}
    <div class="btn-row"><button class="btn btn-ghost" data-act="close-modal">${tr("Cancel", "Cancelar")}</button><button class="btn btn-primary" data-act="workdir-go">${tr("Open", "Abrir")}</button></div>`
  );
}

export async function probeAll() {
  const { results } = await api("/api/probe", { body: {} });
  if (!results.length) return toast(tr("No router configured", "Nenhum router configurado"), "", false);
  const total = results.reduce((n, r) => n + r.models.length, 0);
  const failed = results.filter((r) => r.error);
  toast(tr(`${total} model(s) discovered at zero token cost`, `${total} modelo(s) descoberto(s) sem gastar tokens`), failed.map((r) => `${r.router_id}: ${r.error}`).join("\n"), !failed.length);
  await loadStatus();
}

async function rollback(tree) {
  const { restored } = await api("/api/rollback", { body: { tree_id: tree } });
  toast(tr("Files restored", "Arquivos restaurados"), tr(`${(restored || []).length} file(s)`, `${(restored || []).length} arquivo(s)`));
  loadFilesAndDiff();
}

async function runCommand(cmd, arg) {
  switch (cmd) {
    case "/new": return newThread();
    case "/plan": {
      if ($("composer-mode")) {
        $("composer-mode").value = "plan";
        prefs.set("mode", "plan");
        autoSizePill($("composer-mode"));
        syncComposerModeVisual();
      }
      if (arg) return submitChat(chatJob(arg, { mode: "plan" }));
      toast(tr("Plan Mode enabled (read-only)", "Modo Plano ativado (somente leitura)"));
      return;
    }
    case "/fork": {
      if (!state.session) return toast(tr("No active conversation", "Nenhuma conversa ativa"), "", false);
      const { session } = await api("/api/sessions/fork", { body: { session_id: state.session.id } });
      await loadSessions();
      await openThread(session.id);
      toast(tr("Conversation forked", "Conversa ramificada"), session.title);
      return;
    }
    case "/harness": return openForge();
    case "/memory": return openMemoryModal();
    case "/commands": return openCustomCommandsModal();
    case "/export": return exportActiveSession(arg || "md");
    case "/models": return openSettings("workers");
    case "/keys": return openSettings("keys");
    case "/hub": return openSettings("hub");
    case "/help": return openHelpModal();
    case "/diff": return selectPanel("review");
    case "/files": return selectPanel("files");
    case "/terminal": return selectPanel("terminal");
    case "/probe": return probeAll();
    case "/review": return submitChat(chatJob(arg, { mode: "review", worker: "", typed: `/review ${arg}` }));
    case "/cd": return arg ? switchWorkdir(arg) : openWorkdirModal();
    case "/image": return arg ? imageInChat(arg) : openImages();
    case "/swarm": return arg ? launchSwarm(arg, false) : openSwarm();
    case "/undo": {
      const msg = state.session && state.session.messages.findLast((m) => m.role === "user" && m.snapshot);
      if (!msg) return toast(tr("No snapshot in this conversation", "Nenhum snapshot nesta conversa"), "", false);
      return rollback(msg.snapshot);
    }
    case "/compact": {
      if (!state.session) return toast(tr("No active conversation", "Nenhuma conversa ativa"), "", false);
      const r = await api("/api/sessions/compact", { body: { session_id: state.session.id } });
      toast(tr("Conversation compacted", "Conversa compactada"), tr(`${r.before} → ${r.after} messages`, `${r.before} → ${r.after} mensagens`));
      return loadSession();
    }
    default: {
      const custom = (state.customCommands || []).find((c) => c.command.toLowerCase() === name);
      if (!custom) return false;
      const expanded = custom.body.includes("$ARGUMENTS")
        ? custom.body.replaceAll("$ARGUMENTS", arg)
        : (arg ? `${custom.body}\n\n${arg}` : custom.body);
      const picked = await resolvePickedModel();
      const opts = {};
      if (custom.worker) opts.worker = custom.worker;
      else if (picked) opts.worker = picked;
      if (custom.profile) opts.profile = custom.profile;
      opts.typed = arg ? `${custom.command} ${arg}` : custom.command;
      return submitChat(chatJob(expanded, opts));
    }
  }
}

async function sendComposer() {
  const input = $("composer-input");
  const raw = input.value.trim();
  const hasImages = (state.pendingImages || []).length > 0;
  if (!raw && !hasImages) return;
  hideSlash();
  const cmd = raw.match(/^(\/[a-z0-9_-]+)(?:\s+([\s\S]*))?$/i);
  input.value = "";
  autoResize();
  if (cmd && getSlashCommands().some((c) => c.name === cmd[1].toLowerCase())) {
    return busy(null, () => runCommand(cmd[1].toLowerCase(), (cmd[2] || "").trim()));
  }
  if (state.swarmMode) return busy(null, () => launchSwarm(raw, false));
  if ($("composer-worker").value === "forger") {
    // The Forger turns the message into a draft of a new custom agent (an instruction profile).
    openForge(raw);
    return;
  }
  const picked = await resolvePickedModel();
  const job = chatJob(raw || tr("Analyze the attached image(s).", "Analise a(s) imagem(ns) anexada(s)."), picked ? { worker: picked } : {});
  state.pendingImages = [];
  renderAttachments();
  submitChat(job);
}

async function stopRun() {
  const run = activeRun() || swarmRun();
  if (!run) return;
  if (run.session_id) state.queue.delete(run.session_id);
  await api("/api/run/cancel", { raw: true, body: { run_id: run.run_id } });
}

function openHelpModal() {
  const shortcuts = [
    ["Ctrl + K", tr("Slash commands & quick actions", "Comandos / e ações rápidas")],
    ["Ctrl + N", tr("New conversation", "Nova conversa")],
    ["Ctrl + ,", tr("Open Settings", "Abrir Configurações")],
    ["Ctrl + Shift + S", tr("Open Bat Swarm Colony", "Abrir Colônia Swarm")],
    ["Ctrl + B", tr("Toggle left sidebar", "Alternar barra lateral esquerda")],
    ["Ctrl + I", tr("Toggle right inspector", "Alternar inspetor direito")],
    ["↑ (empty input)", tr("Recall previous prompt", "Recuperar último prompt")],
    ["Esc", tr("Close modal or stop active run", "Fechar modal ou parar execução")],
  ];
  openModal(
    tr("Shortcuts & Commands", "Atalhos e Comandos"),
    `<div class="modal-card">
      <div class="group-label">${tr("Keyboard shortcuts", "Atalhos de teclado")}</div>
      ${shortcuts.map(([k, d]) => `<div class="kv"><span class="mono strong">${esc(k)}</span><span class="muted-xs">${esc(d)}</span></div>`).join("")}
    </div>
    <div class="modal-card">
      <div class="group-label">${tr("Slash commands", "Comandos /")}</div>
      ${getSlashCommands().map((c) => `<div class="kv"><span class="mono strong">${esc(c.name)}</span><span class="muted-xs">${esc(c.desc)}</span></div>`).join("")}
    </div>`
  );
}

function exportConversationMarkdown() {
  const sess = state.session;
  if (!sess || !sess.messages || !sess.messages.length) return;
  const lines = [`# ${sess.title || "Conversation"}`, ""];
  for (const m of sess.messages) {
    if (m.role === "user") lines.push(`## User\n\n${m.content}\n`);
    else if (m.role === "assistant" && m.content.trim()) {
      const tag = m.worker ? ` (${m.worker}${m.cost_usd > 0 ? ` · ${formatUsd(m.cost_usd)}` : ""})` : "";
      lines.push(`## Assistant${tag}\n\n${m.content}\n`);
    }
  }
  return copyText(lines.join("\n"), tr("Conversation copied as Markdown", "Conversa copiada em Markdown"));
}

Object.assign(actions, {
  "open-settings": (el) => openSettings(el.dataset.tab),
  "open-thread": (el) => {
    unreadDone.delete(el.dataset.id);
    return openThread(el.dataset.id);
  },
  "pin-thread": async (el, ev) => {
    if (ev) ev.stopPropagation();
    const id = el.dataset.id;
    const pinned = el.dataset.pinned !== "1";
    await api("/api/sessions/pin", { body: { session_id: id, pinned } });
    await loadSessions();
  },
  "rewind-msg": async (el) => {
    if (!state.session) return;
    const msgId = el.dataset.msgId;
    const restoreFiles = el.dataset.hasSnap === "1";
    const res = await api("/api/sessions/rewind", {
      body: { session_id: state.session.id, message_id: msgId, restore_files: restoreFiles },
    });
    if (res.prompt) {
      $("composer-input").value = res.prompt;
      autoResize();
      $("composer-input").focus();
    }
    if (res.images && res.images.length) {
      state.pendingImages = res.images.map((p) => ({ path: p, name: p.split(/[\\/]/).pop() || "image" }));
      renderAttachments();
    }
    await Promise.allSettled([loadSession(), loadSessions(), loadFilesAndDiff()]);
    toast(
      tr("Conversation rewound", "Conversa restaurada"),
      restoreFiles && res.restored_files && res.restored_files.length
        ? tr(`${res.restored_files.length} file(s) restored`, `${res.restored_files.length} arquivo(s) restaurado(s)`)
        : tr("Edit and resend your prompt.", "Edite e reenvie seu prompt.")
    );
  },
  "fork-msg": async (el) => {
    if (!state.session) return;
    const { session } = await api("/api/sessions/fork", {
      body: { session_id: state.session.id, message_id: el.dataset.msgId || undefined },
    });
    await loadSessions();
    await openThread(session.id);
    toast(tr("Conversation forked", "Conversa ramificada"), session.title);
  },
  "approve-plan": () => {
    if ($("composer-mode")) {
      $("composer-mode").value = "ask";
      prefs.set("mode", "ask");
      autoSizePill($("composer-mode"));
      syncComposerModeVisual();
    }
    submitChat(chatJob(tr("Approved. Execute the plan above step by step.", "Aprovado. Execute o plano acima passo a passo."), { mode: undefined, auto_approve: false }));
  },
  "remove-attachment": (el) => {
    const idx = Number(el.dataset.idx);
    state.pendingImages.splice(idx, 1);
    renderAttachments();
  },
  "diff-revert-file": async (el) => {
    const path = el.dataset.path;
    const res = await api("/api/git/revert-file", { body: { path } });
    toast(tr("File reverted", "Arquivo revertido"), `${res.path} (${res.action})`);
    await loadFilesAndDiff();
  },
  "diff-comment-file": (el) => {
    const path = el.dataset.path;
    const input = $("composer-input");
    const prefix = tr(`Regarding \`${path}\`: `, `Sobre \`${path}\`: `);
    input.value = input.value ? `${input.value}\n${prefix}` : prefix;
    autoResize();
    input.focus();
  },
  "diff-comment-line": (el) => {
    const file = el.dataset.file;
    const line = el.dataset.line;
    const snippet = el.dataset.text || "";
    openModal(
      tr(`Comment on ${file}:${line}`, `Comentar em ${file}:${line}`),
      `<pre class="code-preview mono" style="margin-bottom:10px">${esc(snippet)}</pre>
       <label class="field">
         <span class="field-label">${tr("Instruction for the agent", "Instrução para o agente")}</span>
         <textarea id="m-diff-comment" rows="3" placeholder="${tr("Explain what to change or fix on this line…", "Explique o que mudar ou corrigir nesta linha…")}"></textarea>
       </label>
       <div class="btn-row">
         <button type="button" class="btn btn-ghost" data-act="close-modal">${tr("Cancel", "Cancelar")}</button>
         <button type="button" class="btn btn-primary" data-act="diff-comment-send" data-file="${esc(file)}" data-line="${esc(line)}" data-snippet="${esc(snippet)}">${tr("Send to Agent", "Enviar ao Agente")}</button>
       </div>`
    );
    setTimeout(() => $("m-diff-comment") && $("m-diff-comment").focus(), 30);
  },
  "diff-comment-send": (el) => {
    const note = ($("m-diff-comment") && $("m-diff-comment").value || "").trim();
    if (!note) return;
    const { file, line, snippet } = el.dataset;
    closeModal();
    const prompt = tr(
      `Review comment on \`${file}\` (line ${line}):\n\`\`\`diff\n${snippet}\n\`\`\`\n${note}`,
      `Comentário de revisão em \`${file}\` (linha ${line}):\n\`\`\`diff\n${snippet}\n\`\`\`\n${note}`
    );
    submitChat(chatJob(prompt));
  },
  "rename-thread": async (el, ev) => {
    if (ev) ev.stopPropagation();
    const id = el.dataset.id;
    const cur = state.sessions.find((s) => s.id === id);
    const next = window.prompt(tr("Rename conversation:", "Renomear conversa:"), (cur && cur.title) || "");
    if (!next || !next.trim()) return;
    await api("/api/sessions/rename", { body: { session_id: id, title: next.trim() } });
    await loadSessions();
    if (state.session && state.session.id === id) {
      state.session.title = next.trim();
      $("crumb-thread-title").textContent = next.trim();
    }
    toast(tr("Conversation renamed", "Conversa renomeada"));
  },
  "delete-thread": async (el) => {
    await api("/api/sessions/delete", { body: { session_id: el.dataset.id } });
    if (state.activeSessionId === el.dataset.id) newThread();
    await loadSessions();
  },
  "jump-turn": (el) => $(el.dataset.turn).scrollIntoView({ behavior: "smooth", block: "start" }),
  "copy-message": (el) => {
    const msg = state.session && state.session.messages && state.session.messages[Number(el.dataset.idx)];
    if (msg) copyText(msg.content, tr("Message copied", "Mensagem copiada"));
  },
  rollback: (el) => rollback(el.dataset.tree),
  approve: async (el) => {
    const card = el.closest(".approval-card");
    await api("/api/run/approve", {
      body: { approval_id: card.dataset.approval, decision: el.dataset.decision, pattern: card.querySelector("input").value },
    });
    card.remove();
  },
  "zoom-image": (el) => openModal(tr("Image", "Imagem"), `<img class="zoomed" src="${esc(imageUrl(el.dataset.path))}" alt="${tr("Generated image", "Imagem gerada")}" /><div class="mono muted-xs">${esc(el.dataset.path)}</div>`, true),
  "open-file": async (el) => {
    const { content } = await api(`/api/file?path=${encodeURIComponent(el.dataset.path)}`);
    state.previewFilePath = el.dataset.path;
    $("file-preview-wrap").hidden = false;
    $("file-preview-name").textContent = el.dataset.path;
    $("file-preview-content").textContent = content;
  },
  "pick-folder": async () => {
    const { path } = await api("/api/pick-folder", { body: {} });
    if (path) await switchWorkdir(path);
  },
  "open-recent": (el) => switchWorkdir(el.dataset.path),
  "workdir-go": () => switchWorkdir($("m-workdir").value.trim()),
  "cancel-run": (el) => api("/api/run/cancel", { raw: true, body: { run_id: el.dataset.id } }),
  "toggle-project-group": (el) => toggleProjectCollapse(el.dataset.key),
  "new-in-project": async (el) => {
    const p = el.dataset.path || "";
    if (p && state.status && !sameDir(p, state.status.workdir)) {
      await api("/api/workdir", { body: { path: p } });
      await loadStatus();
      await loadProjects();
    }
    newThread();
  },
  "open-project": async (el) => {
    const path = el.dataset.path || "";
    if (!path) return;
    if (state.status && sameDir(path, state.status.workdir)) {
      await loadSessions();
      return;
    }
    try {
      await switchWorkdir(path);
    } catch (err) {
      toast(tr("Could not open project", "Não foi possível abrir o projeto"), err.message, false);
    }
  },
  "open-workdir-modal": () => openWorkdirModal(),
  "swarm-merge": async (el) => {
    const { swarm } = await api("/api/swarm/merge", { body: { swarm_id: el.dataset.id, task_id: el.dataset.task } });
    toast(tr("Merge result", "Resultado da mesclagem"), swarm.merge_summary, swarm.merged);
    await loadSwarms();
    loadFilesAndDiff();
  },
  "swarm-discard": async (el) => {
    await api("/api/swarm/discard", { body: { swarm_id: el.dataset.id } });
    await loadSwarms();
  },
  quick: (el) => {
    const text = el.dataset.quick;
    $("composer-input").value = text;
    $("composer-input").focus();
    if (!text.endsWith(" ")) sendComposer();
  },
  "slash-pick": (el) => applySlash(Number(el.dataset.idx)),
});

// ---- SLASH & @MENTION POPOVER ----

function updateSlash() {
  const input = $("composer-input");
  const before = input.value.slice(0, input.selectionStart);
  const at = before.match(/(?:^|\s)@([^\s@]*)$/);
  if (/^\/\S*$/.test(input.value)) {
    state.slashItems = getSlashCommands().filter((c) => c.name.startsWith(input.value.toLowerCase())).map((c) => ({
      label: c.name, desc: c.desc, insert: c.args ? `${c.name} ` : c.name,
    }));
  } else if (at) {
    const q = at[1].toLowerCase();
    state.slashItems = state.files
      .filter((f) => !f.is_dir && f.path.toLowerCase().includes(q))
      .slice(0, 12)
      .map((f) => ({ file: true, label: `@${f.path}`, desc: `${f.size} B`, insert: `@${f.path} `, replace: at[1].length + 1 }));
  } else {
    return hideSlash();
  }
  state.slashIndex = 0;
  renderSlash();
}

function renderSlash() {
  const pop = $("slash-popover");
  pop.hidden = !state.slashItems.length;
  pop.innerHTML = state.slashItems
    .map((it, i) => `<button class="slash-item ${i === state.slashIndex ? "selected" : ""}" data-act="slash-pick" data-idx="${i}"><span class="slash-name">${esc(it.label)}</span><span class="muted-xs">${esc(it.desc)}</span></button>`)
    .join("");
  const sel = pop.querySelector(".selected");
  if (sel) sel.scrollIntoView({ block: "nearest" });
}

function applySlash(idx) {
  const it = state.slashItems[idx];
  if (!it) return;
  const input = $("composer-input");
  hideSlash();
  if (it.file) {
    const pos = input.selectionStart;
    input.setRangeText(it.insert, pos - it.replace, pos, "end");
  } else {
    input.value = it.insert;
    if (!it.insert.endsWith(" ")) return sendComposer();
  }
  input.focus();
  autoResize();
}

function hideSlash() {
  state.slashItems = [];
  $("slash-popover").hidden = true;
}

function autoResize() {
  const input = $("composer-input");
  input.style.height = "auto";
  input.style.height = `${Math.min(input.scrollHeight, 180)}px`;
}

// ---- LIVE EVENTS ----

let activeEventSource = null;
let sseReconnectTimer = null;
let sseBannerTimer = null;
let sseBackoffMs = 1000;
let sseHasConnectedOnce = false;

function setConnBanner(visible, text) {
  const banner = $("conn-banner");
  if (!banner) return;
  if (text && $("conn-banner-text")) $("conn-banner-text").textContent = text;
  banner.hidden = !visible;
}

async function connectEvents(forceFreshToken = false) {
  if (sseReconnectTimer) {
    clearTimeout(sseReconnectTimer);
    sseReconnectTimer = null;
  }
  if (activeEventSource) {
    try { activeEventSource.close(); } catch { /* ignore */ }
    activeEventSource = null;
  }
  const tok = await sessionToken(forceFreshToken);
  if (!tok) {
    $("sse-dot").classList.remove("online");
    setConnBanner(true, tr("Sweat Harness engine unavailable — trying to reconnect…", "Motor do Sweat Harness indisponível — tentando reconectar…"));
    scheduleSseReconnect();
    return;
  }
  const es = new EventSource("/api/events?token=" + encodeURIComponent(tok));
  activeEventSource = es;

  es.addEventListener("connected", () => {
    if (activeEventSource !== es) return;
    $("sse-dot").classList.add("online");
    if (sseBannerTimer) {
      clearTimeout(sseBannerTimer);
      sseBannerTimer = null;
    }
    setConnBanner(false);
    sseBackoffMs = 1000;
    // Anything may have happened while disconnected (or after a sidecar restart).
    if (sseHasConnectedOnce) loadAll();
    sseHasConnectedOnce = true;
  });

  es.onerror = () => {
    if (activeEventSource !== es) return;
    // Close immediately so the browser never loops with a stale token (401 storm).
    try { es.close(); } catch { /* ignore */ }
    activeEventSource = null;
    $("sse-dot").classList.remove("online");
    resetSessionToken();
    if (!sseBannerTimer) {
      sseBannerTimer = setTimeout(() => {
        sseBannerTimer = null;
        if (!activeEventSource) setConnBanner(true, tr("Connection interrupted — reconnecting to engine…", "Conexão interrompida — reconectando ao motor…"));
      }, 1800);
    }
    scheduleSseReconnect();
  };

  es.addEventListener("resync", () => loadAll());
  const bind = (kind, fn) => es.addEventListener(kind, (e) => {
    try { fn(JSON.parse(e.data)); } catch { /* malformed event frame */ }
  });
  for (const [kind, fn] of listeners) bind(kind, fn);
  ["run.started", "run.attempt.started", "run.delta", "run.tool.started", "run.tool.finished", "run.failover",
    "run.approval_required", "run.approval_resolved", "run.completed"].forEach((k) => bind(k, (ev) => onRunEvent(k, ev)));
  bind("telemetry.recorded", (ev) => {
    state.telemetry.unshift(ev.payload);
    state.telemetry.length = Math.min(state.telemetry.length, 200);
    renderTelemetry();
  });
  bind("config.changed", () => {
    refreshStatus();
    refreshModels();
  });
  bind("router.probed", () => {
    refreshStatus();
    refreshModels();
  });
  bind("workdir.changed", () => refreshStatus());
  bind("image.generated", () => loadImages().then(drawGallery).catch(() => {}));
  bind("swarm.started", (ev) => {
    const p = ev.payload || {};
    const run = state.runs.get(p.run_id) || swarmRun();
    if (run) {
      run.swarm_id = p.swarm_id;
      run.orchestrator = p.orchestrator;
      if (!run.board) run.board = [];
    }
    scheduleSwarm();
  });
  bind("swarm.planned", (ev) => {
    const p = ev.payload || {};
    const run = state.runs.get(p.run_id) || swarmRun();
    if (run) {
      (p.subtasks || []).forEach((t) =>
        run.lanes.set(t.id, { title: t.title, text: "", tool: "", worker: t.worker, model: t.model || "", status: "working" })
      );
    }
    scheduleSwarm();
  });
  bind("swarm.worker.started", (ev) => {
    const p = ev.payload || {};
    const run = swarmRun();
    if (run && p.task_id) {
      const prev = run.lanes.get(p.task_id) || {};
      run.lanes.set(p.task_id, { ...prev, title: p.title || prev.title || p.task_id, worker: p.worker || prev.worker || "", status: "working" });
      scheduleSwarm();
    }
  });
  bind("swarm.worker.finished", (ev) => {
    const p = ev.payload || {};
    const run = swarmRun();
    if (run && p.task_id) {
      const prev = run.lanes.get(p.task_id) || {};
      run.lanes.set(p.task_id, { ...prev, status: p.status || "completed", text: p.output || prev.text || "" });
      scheduleSwarm();
    }
  });
  bind("swarm.board", (ev) => {
    const p = ev.payload || {};
    const run = swarmRun();
    if (run && p.post) {
      if (!run.board) run.board = [];
      run.board.push(p.post);
      scheduleSwarm();
    }
  });
  bind("swarm.finished", () => {
    loadSwarms();
    refreshStatus();
  });
  bind("swarm.chat_launched", (ev) => {
    loadSwarms();
    refreshStatus();
    const p = ev.payload || {};
    toast(tr("Bat Swarm finished", "Colônia Swarm concluída"), `${p.goal || p.swarm_id} (${p.lanes || 0} ${tr("bats", "morcegos")})`);
  });
}

function scheduleSseReconnect() {
  if (sseReconnectTimer) return;
  const delay = sseBackoffMs;
  sseBackoffMs = Math.min(sseBackoffMs * 2, 8000);
  sseReconnectTimer = setTimeout(() => {
    sseReconnectTimer = null;
    connectEvents(true).catch(() => scheduleSseReconnect());
  }, delay);
}

// ---- WIRING ----

const listeners = [];
/** Subscribes to server events; the SSE connection replays every subscription once it is open. */
const on = (kind, fn) => listeners.push([kind, fn]);
const click = (id, fn) => $(id).addEventListener("click", (ev) => busy(null, () => fn(ev)));
const toggle = (id) => $(id).classList.toggle("collapsed");
const palette = () => {
  $("composer-input").value = "/";
  $("composer-input").focus();
  updateSlash();
};

click("btn-toggle-left", () => toggle("left-rail"));
click("btn-toggle-right", () => toggle("right-rail"));
click("btn-new-thread", newThread);
click("btn-switch-workdir", openWorkdirModal);
click("btn-open-folder-modal", openWorkdirModal);
if ($("btn-add-project")) $("btn-add-project").addEventListener("click", openWorkdirModal);
if ($("btn-refresh-sessions")) {
  $("btn-refresh-sessions").addEventListener("click", () =>
    busy($("btn-refresh-sessions"), async () => {
      await Promise.all([loadSessions(), loadProjects()]);
      if (state.activeSessionId) await loadSession(state.activeSessionId);
    })
  );
}
if ($("btn-reconnect-now")) {
  $("btn-reconnect-now").addEventListener("click", () => {
    sseBackoffMs = 1000;
    connectEvents(true).catch(() => {});
  });
}
on("workdir.changed", () => { loadProjects(); renderThreads(); });
click("btn-open-swarm-modal", () => openColonyModal());
if ($("btn-open-colony-inline")) click("btn-open-colony-inline", () => openColonyModal());
if ($("btn-api-spend")) click("btn-api-spend", () => openSettings("keys"));
click("btn-launch-swarm-inline", openSwarm);
click("btn-open-forge-modal", openForge);
click("btn-open-workers-modal", () => openSettings("workers"));
if ($("btn-open-hub-modal")) click("btn-open-hub-modal", () => openSettings("hub"));
if ($("btn-export-chat")) click("btn-export-chat", exportConversationMarkdown);
if ($("btn-scroll-bottom")) {
  click("btn-scroll-bottom", () => {
    const box = $("timeline-scroll");
    box.scrollTo({ top: box.scrollHeight, behavior: "smooth" });
  });
}
if ($("threads-filter")) $("threads-filter").addEventListener("input", renderThreads);
$("timeline-scroll").addEventListener("scroll", () => {
  const box = $("timeline-scroll");
  const far = box.scrollHeight - box.scrollTop - box.clientHeight > 180;
  if ($("btn-scroll-bottom")) $("btn-scroll-bottom").hidden = !far;
});
click("btn-open-images-modal", openImages);
if ($("btn-open-memory-mini")) click("btn-open-memory-mini", openMemoryModal);
if ($("btn-open-commands-mini")) click("btn-open-commands-mini", openCustomCommandsModal);
click("btn-open-settings", () => openSettings());
click("btn-close-modal", closeModal);
click("btn-cmd-palette", palette);
click("btn-composer-plus", palette);
click("btn-send", sendComposer);
click("btn-stop", stopRun);
click("btn-quick-probe", probeAll);
click("btn-refresh-diff", loadFilesAndDiff);
click("btn-git-commit", async () => {
  const input = $("diff-commit-msg");
  const msg = (input && input.value || "").trim();
  if (!msg) return toast(tr("Enter a commit message", "Informe uma mensagem de commit"), "", false);
  const res = await api("/api/git/commit", { body: { message: msg } });
  if (input) input.value = "";
  toast(tr(`Committed ${res.commit}`, `Commit ${res.commit} criado`), res.summary || msg);
  await loadFilesAndDiff();
});
click("btn-ai-commit", () => {
  submitChat(chatJob(tr(
    "Inspect `git status` and `git diff`, then create a clean Conventional Commit summarizing all current changes.",
    "Inspecione `git status` e `git diff` e crie um commit limpo (Conventional Commits) resumindo todas as alterações atuais."
  )));
});
click("btn-copy-proxy", () => {
  const url = state.status.bind_url;
  return copyText(`OPENAI_BASE_URL=${url}/v1\nANTHROPIC_BASE_URL=${url}`, tr("Proxy environment variables copied", "Variáveis do proxy copiadas"));
});
click("btn-toggle-swarm-mode", () => {
  state.swarmMode = !state.swarmMode;
  $("btn-toggle-swarm-mode").classList.toggle("active", state.swarmMode);
  $("btn-send").classList.toggle("swarm-active", state.swarmMode);
  renderRunState();
});
click("btn-mention-preview", () => {
  $("composer-input").value += ` @${state.previewFilePath} `;
  $("composer-input").focus();
});
click("btn-capture-snap-mini", async () => {
  const { snapshot } = await api("/api/snapshot", { body: {} });
  toast(tr("Snapshot captured", "Snapshot capturado"), snapshot.tree_id.slice(0, 12));
});
click("btn-undo-latest", () => runCommand("/undo", ""));
$("modal-backdrop").addEventListener("mousedown", (e) => {
  if (e.target === $("modal-backdrop")) closeModal();
});
$("files-filter").addEventListener("input", renderFilesTree);
$("composer-worker").addEventListener("change", (e) => { prefs.set("worker", e.target.value); autoSizePill(e.target); });
$("composer-profile").addEventListener("change", (e) => { prefs.set("profile", e.target.value); autoSizePill(e.target); });
$("composer-model").addEventListener("change", (e) => { prefs.set("model", e.target.value); autoSizePill(e.target); });
$("composer-mode").value = prefs.get("mode", "ask");
syncComposerModeVisual();
$("composer-mode").addEventListener("change", (e) => {
  prefs.set("mode", e.target.value);
  autoSizePill(e.target);
  syncComposerModeVisual();
});
renderAlertBtn();
click("btn-toggle-alerts", async () => {
  const next = !alertsEnabled();
  prefs.set("alerts", next ? "1" : "0");
  renderAlertBtn();
  if (next && "Notification" in window && Notification.permission === "default") {
    try { await Notification.requestPermission(); } catch {}
  }
  toast(next ? tr("Alerts enabled", "Alertas ativados") : tr("Alerts muted", "Alertas silenciados"));
});
click("btn-attach-image", () => $("composer-file-input") && $("composer-file-input").click());
if ($("composer-file-input")) {
  $("composer-file-input").addEventListener("change", async (e) => {
    for (const f of [...(e.target.files || [])]) {
      await uploadImageFile(f).catch((err) => toast(tr("Attachment error", "Erro ao anexar"), err.message, false));
    }
    e.target.value = "";
  });
}
$("composer-input").addEventListener("paste", async (e) => {
  const items = [...((e.clipboardData && e.clipboardData.items) || [])];
  const imgs = items.filter((it) => it.kind === "file" && it.type.startsWith("image/"));
  if (!imgs.length) return;
  e.preventDefault();
  for (const it of imgs) {
    const f = it.getAsFile();
    if (f) await uploadImageFile(f).catch((err) => toast(tr("Paste image failed", "Falha ao colar imagem"), err.message, false));
  }
});
if ($("composer-box")) {
  $("composer-box").addEventListener("dragover", (e) => {
    if ([...(e.dataTransfer.types || [])].includes("Files")) {
      e.preventDefault();
      $("composer-box").classList.add("drag-over");
    }
  });
  $("composer-box").addEventListener("dragleave", () => $("composer-box").classList.remove("drag-over"));
  $("composer-box").addEventListener("drop", async (e) => {
    $("composer-box").classList.remove("drag-over");
    const files = [...((e.dataTransfer && e.dataTransfer.files) || [])].filter((f) => f.type.startsWith("image/"));
    if (!files.length) return;
    e.preventDefault();
    for (const f of files) {
      await uploadImageFile(f).catch((err) => toast(tr("Drop image failed", "Falha ao soltar imagem"), err.message, false));
    }
  });
}
document.querySelectorAll(".quick-chip").forEach((el) => (el.dataset.act = "quick"));
document.querySelectorAll(".insp-row").forEach((r) => r.addEventListener("click", () => selectPanel(r.dataset.panel)));

$("composer-input").addEventListener("input", () => {
  autoResize();
  updateSlash();
});
$("composer-input").addEventListener("keydown", (e) => {
  if (e.isComposing) return;
  if (state.slashItems.length) {
    const n = state.slashItems.length;
    const move = { ArrowDown: 1, ArrowUp: n - 1 }[e.key];
    if (move) {
      e.preventDefault();
      state.slashIndex = (state.slashIndex + move) % n;
      return renderSlash();
    }
    if (e.key === "Tab" || (e.key === "Enter" && !e.shiftKey)) {
      e.preventDefault();
      return applySlash(state.slashIndex);
    }
  }
  if (e.key === "ArrowUp" && !$("composer-input").value.trim()) {
    const msgs = (state.session && state.session.messages) || [];
    const lastUser = msgs.findLast((m) => m.role === "user" && m.content);
    if (lastUser) {
      e.preventDefault();
      $("composer-input").value = lastUser.content;
      autoResize();
      return;
    }
  }
  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    sendComposer();
  }
});

const termHistory = [];
let termPos = 0;
$("terminal-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const input = $("terminal-cmd");
  const command = input.value.trim();
  if (!command) return;
  termPos = termHistory.push(command);
  input.value = "";
  const out = $("terminal-out");
  const write = (t) => {
    out.textContent += t;
    out.scrollTop = out.scrollHeight;
  };
  write(`\n$ ${command}\n`);
  try {
    const { result } = await api("/api/shell", { body: { command } });
    write(`${result.output || tr("(no output)", "(sem saída)")}\n${result.exit_code ? `[${tr("exit", "código")} ${result.exit_code}]\n` : ""}`);
  } catch (err) {
    write(`${tr("error", "erro")}: ${err.message}\n`);
  }
  refreshFiles();
});
$("terminal-cmd").addEventListener("keydown", (e) => {
  const step = { ArrowUp: -1, ArrowDown: 1 }[e.key];
  if (!step) return;
  e.preventDefault();
  termPos = Math.max(0, Math.min(termHistory.length, termPos + step));
  e.target.value = termHistory[termPos] || "";
});

window.addEventListener("keydown", (e) => {
  const mod = e.ctrlKey || e.metaKey;
  const key = e.key.toLowerCase();
  if (mod && e.shiftKey && key === "s") {
    e.preventDefault();
    openColonyModal();
  } else if (mod && ["k", "b", "i", "n", ","].includes(key)) {
    e.preventDefault();
    if (key === "k") palette();
    else if (key === "n") newThread();
    else if (key === ",") openSettings();
    else toggle(key === "b" ? "left-rail" : "right-rail");
  } else if (e.key === "Escape") {
    if (modalOpen()) closeModal();
    else if (state.slashItems.length) hideSlash();
    else busy(null, stopRun);
  }
});

applyHtmlI18n();
onLangChange(() => {
  if (state.status) renderShell();
  renderProjects();
  renderThreads();
  renderTimeline();
  renderOverview();
  renderDiffPanel();
  renderFilesTree();
  renderTelemetry();
  renderSwarmPanel();
  renderRunState();
});

connectEvents();
if ($("btn-update-pill")) $("btn-update-pill").addEventListener("click", () => openUpdateDialog());
let setupOffered = false;
loadAll()
  .then(() => Promise.allSettled([refreshSettings(), loadCustomCommands()]))
  .then(() => {
    // First run: route the user through agents, failover order, keys and profile.
    if (!setupOffered && state.status && state.status.needs_setup) {
      setupOffered = true;
      openSetup();
    }
    // Check GitHub releases automatically in the background shortly after boot.
    setTimeout(() => checkUpdatesSilently(), 2200);
  });
