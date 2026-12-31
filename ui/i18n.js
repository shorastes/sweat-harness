// Lightweight EN / PT-BR i18n module for Sweat Harness Studio (zero dependencies).
// Priority: ?lang= query param -> localStorage["sweat.lang"] -> navigator.language (pt* -> pt-BR, else en).

const STORAGE_KEY = "sweat.lang";
const listeners = new Set();

function normalizeLang(raw) {
  if (!raw) return "";
  const s = String(raw).trim().toLowerCase();
  if (s === "pt" || s.startsWith("pt-")) return "pt-BR";
  if (s === "en" || s.startsWith("en-")) return "en";
  return "";
}

function detectInitialLang() {
  try {
    const q = new URLSearchParams(window.location.search).get("lang");
    const fromQuery = normalizeLang(q);
    if (fromQuery) return fromQuery;
  } catch { /* ignore */ }
  try {
    const saved = normalizeLang(localStorage.getItem(STORAGE_KEY));
    if (saved) return saved;
  } catch { /* ignore */ }
  const nav = (typeof navigator !== "undefined" && (navigator.language || (navigator.languages && navigator.languages[0]))) || "";
  return normalizeLang(nav) || "en";
}

let currentLang = detectInitialLang();

export const getLang = () => currentLang;
export const isPt = () => currentLang === "pt-BR";
export const tr = (en, pt) => (currentLang === "pt-BR" ? pt : en);

export function setLang(next) {
  const norm = normalizeLang(next) || "en";
  const changed = norm !== currentLang;
  currentLang = norm;
  try {
    localStorage.setItem(STORAGE_KEY, norm);
  } catch { /* storage unavailable */ }
  if (typeof document !== "undefined") {
    document.documentElement.lang = norm;
  }
  applyHtmlI18n();
  if (changed) {
    for (const fn of listeners) {
      try { fn(norm); } catch { /* listener error */ }
    }
  }
  return norm;
}

export function onLangChange(fn) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

export function langSwitchHtml(compact = true) {
  const en = !isPt();
  return `<div class="lang-switch${compact ? " compact" : ""}" role="group" aria-label="${tr("Language", "Idioma")}">
    <button type="button" class="lang-btn${en ? " active" : ""}" data-set-lang="en" aria-pressed="${en}">${compact ? "EN" : "English"}</button>
    <button type="button" class="lang-btn${!en ? " active" : ""}" data-set-lang="pt-BR" aria-pressed="${!en}">${compact ? "PT" : "Português (BR)"}</button>
  </div>`;
}

// Static HTML dictionary: [en, pt-BR]
const HTML_STRINGS = {
  "title.toggle_left": ["Toggle sidebar (Ctrl+B)", "Alternar barra lateral (Ctrl+B)"],
  "title.cmd_palette": ["Quick commands (Ctrl+K)", "Comandos rápidos (Ctrl+K)"],
  "title.switch_workdir": ["Switch project folder (/cd)", "Trocar pasta do projeto (/cd)"],
  "title.copy_proxy": ["Copy OPENAI_BASE_URL / ANTHROPIC_BASE_URL", "Copiar OPENAI_BASE_URL / ANTHROPIC_BASE_URL"],
  "title.open_folder": ["Open another project", "Abrir outro projeto"],
  "title.toggle_right": ["Toggle right inspector (Ctrl+I)", "Alternar inspetor direito (Ctrl+I)"],
  "nav.open_folder": ["Open Folder", "Abrir Pasta"],
  "nav.new_thread": ["New conversation", "Nova conversa"],
  "nav.agents_apis": ["Agents & APIs", "Agentes e APIs"],
  "nav.images": ["Images", "Imagens"],
  "nav.projects": ["Projects", "Projetos"],
  "nav.projects_chats": ["Projects & Chats", "Projetos e Conversas"],
  "nav.hub_skills": ["Hub Skills", "Skills do Hub"],
  "nav.filter_chats": ["Filter conversations…", "Filtrar conversas…"],
  "nav.export_md": ["Export .md", "Exportar .md"],
  "title.export_chat": ["Copy conversation as Markdown", "Copiar conversa em Markdown"],
  "title.scroll_bottom": ["Jump to latest message", "Ir para a última mensagem"],
  "title.api_spend": ["Estimated API key spend (USD) — click to open Keys", "Gasto estimado em chaves de API (USD) — clique para abrir Chaves"],
  "panel.open_colony": ["Colony", "Colônia"],
  "title.add_project": ["Open another folder as project", "Abrir outra pasta como projeto"],
  "nav.running": ["Running", "Em execução"],
  "nav.conversations": ["Conversations", "Conversas"],
  "title.refresh_sessions": ["Refresh conversation list", "Atualizar lista de conversas"],
  "nav.settings": ["Settings", "Configurações"],
  "banner.reconnecting": ["Reconnecting to Sweat Harness engine…", "Reconectando ao motor do Sweat Harness…"],
  "banner.retry_now": ["Retry now", "Tentar agora"],
  "empty.heading_prefix": ["What shall we build in ", "O que vamos criar em "],
  "composer.placeholder": ["Ask anything, / for commands, @ for files", "Peça qualquer coisa, / para comandos, @ para arquivos"],
  "title.composer_plus": ["Quick actions (/harness, image, snapshot)", "Ações rápidas (/harness, imagem, snapshot)"],
  "title.composer_worker": ["Worker or Auto-Failover Chain", "Worker ou Cadeia de Auto-Failover"],
  "title.composer_model": ["Model: models discovered from your API routers and local LLMs", "Modelo: os modelos das suas chaves (routers) e dos LLMs locais"],
  "aria.model": ["Model", "Modelo"],
  "title.composer_profile": ["Instruction Profile (Instruction Forge)", "Perfil de Instruções (Instruction Forge)"],
  "aria.profile": ["Instruction Profile", "Perfil de Instruções"],
  "title.toggle_swarm": ["Enable parallel execution via Universal Swarm (git worktree)", "Ativar execução paralela em Universal Swarm (git worktree)"],
  "title.composer_mode": ["Ask requests approval before acting; Turbo runs without asking (deny rules always apply)", "Ask pede aprovação antes de agir; Turbo executa sem perguntar (regras deny continuam valendo)"],
  "aria.approval_mode": ["Approval mode", "Modo de aprovação"],
  "title.stop": ["Stop run (Esc)", "Parar execução (Esc)"],
  "title.send": ["Send (Enter)", "Enviar (Enter)"],
  "quick.analyze": ["Analyze this project", "Analisar este projeto"],
  "quick.analyze_prompt": [
    "Analyze this project's architecture and list priority improvements.",
    "Analise a arquitetura deste projeto e liste melhorias prioritárias.",
  ],
  "quick.image": ["Generate image", "Gerar imagem"],
  "quick.swarm": ["Split across agents", "Dividir entre agentes"],
  "quick.profile": ["Create profile", "Criar perfil"],
  "insp.context": ["Context", "Contexto"],
  "title.insp_context": ["Context X-Ray", "Raio-X & Contexto"],
  "insp.review": ["Review", "Revisão"],
  "insp.files": ["Files", "Arquivos"],
  "insp.terminal": ["Terminal", "Terminal"],
  "insp.subagents": ["Subagents", "Subagentes"],
  "insp.activity": ["Activity", "Atividade"],
  "title.insp_activity": ["Background tasks & telemetry", "Tarefas em segundo plano"],
  "panel.context_usage": ["Context Usage", "Consumo de Contexto"],
  "panel.failover_chain": ["Auto-Failover Chain", "Cadeia de Auto-Failover"],
  "panel.snapshots": ["Shadow Snapshots", "Shadow Snapshots"],
  "panel.capture": ["Capture", "Capturar"],
  "title.capture_snap": ["Save current workspace file state", "Guardar o estado atual dos arquivos"],
  "panel.no_snapshots": ["No snapshots captured yet.", "Nenhum snapshot capturado ainda."],
  "panel.refresh": ["Refresh", "Atualizar"],
  "panel.no_changes": ["No pending changes in workspace.", "Sem alterações pendentes no workspace."],
  "panel.filter_files": ["Filter files...", "Filtrar arquivos..."],
  "panel.mention": ["@mention", "@mencionar"],
  "panel.terminal_ready": ["Sweat Harness Terminal ready. Type a command below.", "Sweat Harness Terminal pronto. Digite um comando abaixo."],
  "panel.new_swarm": ["New Swarm", "Novo Swarm"],
  "panel.live_telemetry": ["Live Telemetry & MCPs", "Telemetria & MCPs ao vivo"],
  "title.close_modal": ["Close (Esc)", "Fechar (Esc)"],
};

function lookup(key) {
  const pair = HTML_STRINGS[key];
  if (!pair) return "";
  return isPt() ? pair[1] : pair[0];
}

export function applyHtmlI18n(root = document) {
  if (typeof document === "undefined") return;
  document.documentElement.lang = currentLang;
  root.querySelectorAll("[data-i18n]").forEach((el) => {
    const v = lookup(el.dataset.i18n);
    if (v) el.textContent = v;
  });
  root.querySelectorAll("[data-i18n-title]").forEach((el) => {
    const v = lookup(el.dataset.i18nTitle);
    if (v) el.title = v;
  });
  root.querySelectorAll("[data-i18n-placeholder]").forEach((el) => {
    const v = lookup(el.dataset.i18nPlaceholder);
    if (v) el.placeholder = v;
  });
  root.querySelectorAll("[data-i18n-aria]").forEach((el) => {
    const v = lookup(el.dataset.i18nAria);
    if (v) el.setAttribute("aria-label", v);
  });
  root.querySelectorAll("[data-i18n-quick]").forEach((el) => {
    const v = lookup(el.dataset.i18nQuick);
    if (v) el.dataset.quick = v;
  });
  root.querySelectorAll("[data-set-lang]").forEach((btn) => {
    const active = btn.dataset.setLang === currentLang;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-pressed", String(active));
  });
}

// Delegated global handler for any EN / PT switcher button.
if (typeof document !== "undefined") {
  document.addEventListener("click", (ev) => {
    const btn = ev.target.closest("[data-set-lang]");
    if (!btn) return;
    setLang(btn.dataset.setLang);
  });
}
