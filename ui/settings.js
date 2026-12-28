// Settings center, Instruction Forge, Swarm launcher and image gallery.

import {
  $, state, manifest, workers, routers, imageWorkers, esc, toast, api, copyText, imageUrl, options, actions, busy,
  openModal, closeModal, readForm, field, check, newRunId,
} from "/core.js";
import { loadStatus, loadProfiles, loadImages, launchSwarm, probeAll } from "/app.js";

const TABS = [
  ["keys", "Chaves"], ["clis", "CLIs"], ["workers", "Workers"], ["routers", "Routers"], ["routing", "Papéis & Failover"],
  ["swarm", "Swarm"], ["images", "Imagens"], ["permissions", "Permissões"], ["hub", "Sweat Hub"], ["system", "Sistema"],
];

const ROLES = [["general", "Geral"], ["code", "Código"], ["architect", "Arquitetura / Debug"], ["mechanical", "Mecânico"], ["reviewer", "Revisor"]];
const KEY_NAMES = ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "FAL_KEY", "OPENROUTER_API_KEY", "GROQ_API_KEY", "DEEPSEEK_API_KEY"];
const ROUTER_PRESETS = {
  openrouter: ["https://openrouter.ai/api/v1", "OPENROUTER_API_KEY"],
  openai: ["https://api.openai.com/v1", "OPENAI_API_KEY"],
  anthropic: ["https://api.anthropic.com/v1", "ANTHROPIC_API_KEY"],
  gemini: ["https://generativelanguage.googleapis.com/v1beta/openai", "GEMINI_API_KEY"],
  groq: ["https://api.groq.com/openai/v1", "GROQ_API_KEY"],
  deepseek: ["https://api.deepseek.com/v1", "DEEPSEEK_API_KEY"],
  "ollama-local": ["http://localhost:11434/v1", ""],
  "lm-studio": ["http://localhost:1234/v1", ""],
};
const IMAGE_PROVIDERS = {
  agent: { label: "App instalado (agy, Codex…)", models: [], agent: true },
  gemini: { label: "Google Gemini / Imagen", key: "GEMINI_API_KEY", models: ["gemini-2.5-flash-image", "imagen-4.0-generate-001", "imagen-4.0-fast-generate-001", "imagen-3.0-generate-002"] },
  openai: { label: "OpenAI (ou compatível)", key: "OPENAI_API_KEY", models: ["gpt-image-1", "dall-e-3"] },
  "fal-ai": { label: "fal.ai Flux", key: "FAL_KEY", models: ["fal-ai/flux/schnell", "fal-ai/flux/dev", "fal-ai/flux-pro/v1.1", "fal-ai/flux-pro/v1.1-ultra"] },
  automatic1111: { label: "Stable Diffusion local (AUTOMATIC1111)", url: "http://127.0.0.1:7860", models: [] },
  comfyui: { label: "ComfyUI local", url: "http://127.0.0.1:8188", models: [], workflow: true },
  "cli-bridge": { label: "Script / CLI próprio", models: [], cli: true },
};

// CLIs that ship with an image tool of their own.
const DRAWING_CLIS = ["agy", "codex", "hermes"];

let tab = "keys";
let presets = [];
// Survive re-renders of their tab until the user leaves it.
let clis = null;
const testResults = new Map();

const body = () => $("settings-pane");
const isOpen = () => !$("modal-backdrop").hidden && !!body();
const empty = (text) => `<div class="empty-note">${text}</div>`;
const btn = (act, label, data = {}, cls = "btn btn-ghost sm") =>
  `<button class="${cls}" data-act="${act}" ${Object.entries(data).map(([k, v]) => `data-${k}="${esc(v)}"`).join(" ")}>${label}</button>`;
const section = (title, desc, extra = "") =>
  `<div class="pane-head"><div><h3>${title}</h3>${desc ? `<p class="muted-xs">${desc}</p>` : ""}</div>${extra}</div>`;
const datalist = (id, items) => `<datalist id="${id}">${items.map((i) => `<option value="${esc(i)}"></option>`).join("")}</datalist>`;
const workerOptions = (selected, none = "Automático (usa a cadeia)") =>
  options([["", none], ...Object.keys(workers()).map((id) => [id, id])], selected || "");
const keyDatalist = (secrets) => datalist("key-names", [...new Set([...secrets.map((s) => s.name), ...KEY_NAMES])]);

export async function openSettings(which) {
  if (which) tab = which;
  openModal(
    "Configurações",
    `<div class="settings"><nav class="settings-nav" role="tablist">${TABS.map(
      ([id, label]) => `<button role="tab" data-act="settings-tab" data-tab="${id}">${esc(label)}</button>`
    ).join("")}</nav><div class="settings-pane" id="settings-pane" role="tabpanel"></div></div>`,
    true
  );
  await render();
}

export async function refreshSettings() {
  if (isOpen()) await render();
}

// Bumped by every draw, so a pane that finishes loading late never replaces a
// newer pane or a form the user has just opened.
let drawing = 0;

function showForm(html) {
  drawing++;
  body().innerHTML = html;
}

async function render() {
  const mine = ++drawing;
  document.querySelectorAll(".settings-nav button").forEach((b) => {
    b.classList.toggle("active", b.dataset.tab === tab);
    b.setAttribute("aria-selected", b.dataset.tab === tab);
  });
  // Only slow panes (scanning CLIs) leave this visible long enough to be read.
  const loading = setTimeout(() => {
    if (isOpen() && mine === drawing) body().innerHTML = `<div class="working-line"><span class="spinner-dot"></span><span>Carregando…</span></div>`;
  }, 150);
  let html;
  try {
    html = await PANES[tab]();
  } finally {
    clearTimeout(loading);
  }
  if (isOpen() && mine === drawing) body().innerHTML = html;
}

/** Saves, refreshes the shared status and redraws the open tab. */
async function commit(path, payload, message, method = "POST") {
  const res = await api(path, method === "POST" ? { body: payload } : { method });
  await loadStatus();
  await refreshSettings();
  if (message) toast(message);
  return res;
}

// ---- Panes ----

const SOURCE = { vault: ["ok", "Cofre"], env: ["", "variável de ambiente"], missing: ["bad", "não encontrada"] };

function rawKeyBanner() {
  const raw = (state.status && state.status.raw_keys) || [];
  return raw.length
    ? `<div class="banner warn"><div><strong>Chave exposta no arquivo de configuração</strong><div class="muted-xs">${esc(raw.join(", "))} — a chave está escrita no YAML em vez do nome dela.</div></div>${btn("migrate-keys", "Mover para o Cofre", {}, "btn btn-primary sm")}</div>`
    : "";
}

const drawingWorkers = () =>
  Object.entries(workers()).filter(([, w]) => w.type === "cli-bridge" && DRAWING_CLIS.includes(w.preset || w.command)).map(([id]) => id);

/** Image providers plus the installed apps that can draw but have no provider entry yet. */
function imageMakerSelect() {
  const section = manifest().image_workers || {};
  const list = Object.entries(imageWorkers()).filter(([, w]) => w.enabled !== false);
  const taken = new Set(list.map(([, w]) => w.agent));
  return `<select data-change="image-maker" aria-label="Quem gera imagens">${options([
    ...(section.default && list.some(([id]) => id === section.default) ? [] : [["", "Escolha quem gera imagens"]]),
    ...list.map(([id, w]) => [id, w.provider === "agent" ? `${w.agent} (app instalado)` : `${id} · ${w.model || w.provider}`]),
    ...drawingWorkers().filter((id) => !taken.has(id)).map((id) => [`agent:${id}`, `${id} (app instalado)`]),
  ], section.default || "")}</select>`;
}

const PANES = {
  async keys() {
    const { secrets, path, vault } = await api("/api/secrets");
    const protectedVault = vault.protected;
    const lockedVault = vault.locked;
    const vaultNotice = !protectedVault
      ? `<div class="banner warn"><div><strong>O arquivo de chaves não está criptografado</strong><div class="muted-xs">Quem acessa sua conta do sistema (ou uma cópia do backups) consegue ler as chaves. Ative uma senha de criptografia para protegê-lo.</div></div></div>`
      : lockedVault
      ? `<div class="banner warn"><div><strong>Cofre bloqueado</strong><div class="muted-xs">As chaves estão cifradas. Digite a senha para desbloquear nesta sessão; até lá, os provedores que usam o Cofre não conseguem autenticar.</div></div></div>`
      : "";
    const vaultControls = protectedVault
      ? `<form class="modal-card" data-form="vault-unlock">
          <div class="row-2">
            ${field("Senha do Cofre", `<input name="password" type="password" class="mono" autocomplete="current-password" placeholder="${lockedVault ? "digite a senha" : "desbloquear de novo"}" />`)}
          </div>
          <div class="btn-row">
            ${lockedVault ? `<button class="btn btn-primary sm" type="submit">Desbloquear</button>` : btn("vault-lock", "Bloquear agora")}
            ${btn("vault-unprotect", "Remover senha", {}, "btn btn-danger sm")}
            ${btn("vault-password", "Trocar senha", {}, "btn sm")}
          </div>
        </form>`
      : `<form class="modal-card" data-form="vault-protect">
          <div class="row-2">
            ${field("Nova senha de criptografia", `<input name="password" type="password" class="mono" autocomplete="new-password" placeholder="mínimo 4 caracteres" />`, "As chaves passam a ser cifradas com AES-256-GCM e uma chave derivada da senha.")}
            ${field("Confirmar senha", `<input name="confirm" type="password" class="mono" autocomplete="new-password" />`)}
          </div>
          <div class="muted-xs">Se você esquecer a senha, as chaves do Cofre não podem ser recuperadas.</div>
          <div class="btn-row"><button class="btn btn-primary sm" type="submit">Criptografar o Cofre</button></div>
        </form>`;
    return `${section("Cofre de Chaves", protectedVault ? "Criptografado com senha (AES-256-GCM). O desbloqueio vale para esta sessão." : "Salvas só neste computador. Sem senha de criptografia, quem acessa sua conta do sistema consegue lê-las.")}
      ${vaultNotice}
      ${rawKeyBanner()}
      ${vaultControls}
      ${lockedVault ? "" : `<form class="modal-card" data-form="secret">
        <div class="row-2">
          ${field("Nome", `<input name="name" class="mono" list="key-names" placeholder="OPENAI_API_KEY" autocomplete="off" spellcheck="false" />`)}
          ${field("Chave", `<input name="value" type="password" class="mono" placeholder="cole aqui" autocomplete="new-password" />`)}
        </div>${keyDatalist(secrets)}
        <div class="btn-row"><button class="btn btn-primary sm" type="submit">Salvar</button></div>
      </form>`}
      ${secrets.map((s) => {
        const test = testResults.get(`key:${s.name}`);
        return `<div class="item-row"><div class="item-main"><div><span class="mono strong">${esc(s.name)}</span> <span class="badge ${SOURCE[s.source][0]}">${SOURCE[s.source][1]}</span></div>
          <div class="muted-xs mono">${esc([s.masked || (lockedVault && s.source !== "missing" ? "cifrada — bloqueada" : ""), s.used_by.join(", ")].filter(Boolean).join(" · "))}</div>
          ${test ? `<div class="muted-xs ${test.valid ? "good" : "bad"}">${esc(test.message)}</div>` : ""}</div>
          <div class="item-actions">${s.source === "missing" ? "" : btn("test-key", "Testar", { name: s.name })}
          ${btn("copy-name", "Copiar nome", { name: s.name })}
          ${s.source === "vault" ? btn("delete-key", "Remover", { name: s.name, confirm: "Confirmar?" }, "btn btn-danger sm") : ""}</div></div>`;
      }).join("") || empty("Nenhuma chave salva. CLIs com assinatura (Codex, Claude) não precisam de chave.")}
      <div class="muted-xs mono">${esc(path)}</div>`;
  },

  async clis() {
    if (!clis) clis = await api("/api/detect-clis");
    return `${section("CLIs instalados", "Usam o login que você já tem em cada um.", btn("rescan", "Procurar de novo"))}
      ${clis.clis.map((c) => {
        const test = c.worker_id && testResults.get(`worker:${c.worker_id}`);
        return `<div class="item-row"><div class="item-main"><div><span class="strong">${esc(c.label)}</span> ${c.active ? `<span class="badge ok">ativo como ${esc(c.worker_id)}</span>` : ""}${c.verified ? "" : `<span class="badge warn" title="Os argumentos seguem a documentação, mas não foram testados em uma instalação real">não verificado</span>`}</div>
          <div class="muted-xs mono">${esc(c.version || "versão desconhecida")}</div><div class="muted-xs mono clip" title="${esc([c.path, ...c.alternatives].join("\n"))}">${esc(c.path)}</div>
          ${testLine(test)}</div>
          <div class="item-actions">${c.active ? btn("test-worker", "Testar", { id: c.worker_id }) : btn("activate-cli", "Ativar como Worker", { id: c.id }, "btn btn-primary sm")}</div></div>`;
      }).join("") || empty("Nenhum CLI de agente encontrado neste computador.")}
      ${clis.missing.length ? `<div class="muted-xs">Não instalados: ${esc(clis.missing.map((c) => c.label).join(", "))}</div>` : ""}`;
  },

  async workers() {
    const chain = (manifest().routing || {}).default_chain || [];
    const list = Object.entries(workers());
    return `${section("Workers", "Quem executa as tarefas: um CLI, uma API ou um modelo local.", btn("edit-worker", "+ Novo worker", {}, "btn btn-primary sm"))}
      ${list.map(([id, w]) => {
        const pos = chain.indexOf(id);
        const target = w.type === "cli-bridge" ? `${w.command || w.preset}${w.model ? ` · ${w.model}` : ""}` : `${w.model || "sem modelo"} @ ${w.router || w.base_url || "?"}`;
        return `<div class="item-row ${w.enabled === false ? "off" : ""}"><label class="switch" title="Ativar ou desativar"><input type="checkbox" data-change="toggle-worker" data-id="${esc(id)}" ${w.enabled === false ? "" : "checked"} aria-label="Ativar ${esc(id)}" /><i></i></label>
          <div class="item-main"><div><span class="mono strong">${esc(id)}</span> ${pos >= 0 ? `<span class="badge">${pos + 1}º na cadeia</span>` : ""}${w.role ? `<span class="badge">${esc((ROLES.find((r) => r[0] === w.role) || [0, w.role])[1])}</span>` : ""}${w.use_local_proxy ? `<span class="badge">proxy local</span>` : ""}</div>
          <div class="muted-xs mono clip">${esc(target)}</div>${testLine(testResults.get(`worker:${id}`))}</div>
          <div class="item-actions">${btn("test-worker", "Testar", { id })}${btn("edit-worker", "Editar", { id })}${btn("edit-worker", "Duplicar", { id, copy: "1" })}${btn("delete-worker", "Remover", { id, confirm: "Confirmar?" }, "btn btn-danger sm")}</div></div>`;
      }).join("") || empty(`Nenhum worker. ${btn("settings-tab", "Ativar um CLI instalado", { tab: "clis" }, "link-btn")}`)}
      <div class="muted-xs">"Testar" faz um pedido real e mínimo em modo somente leitura; pode consumir um pouco da sua cota.</div>`;
  },

  async routers() {
    const probed = (state.status && state.status.probed_routers) || {};
    return `${section("Routers de API", "Endereços compatíveis com OpenAI ou Anthropic. Descobrir modelos não gasta tokens.",
      `${btn("probe-all", "Descobrir todos")}${btn("edit-router", "+ Novo router", {}, "btn btn-primary sm")}`)}
      ${rawKeyBanner()}
      ${localLlmBlock()}
      ${Object.entries(routers()).map(([id, r]) => {
        const p = probed[id];
        const models = (p && p.models) || r.manual_models || [];
        return `<div class="modal-card"><div class="item-row flat"><div class="item-main"><div><span class="mono strong">${esc(id)}</span> ${p ? (p.error ? `<span class="badge bad">sem resposta</span>` : `<span class="badge ok">${models.length} modelos</span>`) : `<span class="badge">não sondado</span>`}</div>
          <div class="muted-xs mono clip">${esc(r.base_url)} · ${esc(r.api_key_env || "sem chave")}</div>${p && p.error ? `<div class="muted-xs bad">${esc(p.error)}</div>` : ""}</div>
          <div class="item-actions">${btn("probe-router", "Descobrir", { id })}${btn("edit-router", "Editar", { id })}${btn("delete-router", "Remover", { id, confirm: "Confirmar?" }, "btn btn-danger sm")}</div></div>
          ${models.length ? `<details><summary class="muted-xs">Ver modelos</summary><input class="mini-input mono" data-filter="models-${esc(id)}" placeholder="Buscar modelo…" aria-label="Buscar modelo" />
            <div class="mini-list" id="models-${esc(id)}">${models.map((m) => `<button class="file-row mono" data-act="worker-from-model" data-router="${esc(id)}" data-model="${esc(m)}" title="Criar worker com este modelo">${esc(m)}</button>`).join("")}</div></details>` : ""}</div>`;
      }).join("") || empty("Nenhum router. Adicione OpenRouter, OpenAI, Groq, Ollama ou outro endereço compatível.")}`;
  },

  async routing() {
    const r = manifest().routing || {};
    const f = r.failover || {};
    const chain = r.default_chain || [];
    const rest = Object.keys(workers()).filter((id) => !chain.includes(id));
    const lead = r.lead_worker || "";
    const llms = (await loadLocalLlms()).filter((x) => x.up && x.models.length);
    const probed = (state.status && state.status.probed_routers) || {};
    const apiModels = [];
    for (const [rid, rec] of Object.entries(probed)) {
      for (const m of (rec.models || []).slice(0, 12)) apiModels.push([`${rid}|${m}`, `${m} · ${rid}`]);
    }
    return `${section("Quem faz o quê", "Fale com um app só. O que não é com ele vai para o app que você escolher, e o resultado volta na mesma conversa.")}
      <div class="modal-card">
        <div class="row-2">${field("Quem conversa com você", `<select data-change="routing-role" data-role="lead_worker">${workerOptions(lead, "Automático (escolhe pelo tipo da tarefa)")}</select>`, lead ? "Recebe todos os pedidos e repassa as tarefas dos papéis abaixo." : "Escolha um app para ele receber tudo e repassar as tarefas dos papéis abaixo.")}
        ${field("Imagens", imageMakerSelect(), "Vale para qualquer app com que você conversar.")}</div>
        <div class="row-2">${[["code_worker", "Código"], ["architect_worker", "Arquitetura / Debug"], ["mechanical_worker", "Tarefas mecânicas"], ["reviewer_worker", "Revisor de diff"]]
          .map(([k, label]) => field(label, `<select data-change="routing-role" data-role="${k}">${workerOptions(r[k], lead ? `O próprio ${lead}` : k === "reviewer_worker" ? "Nenhum" : undefined)}</select>`)).join("")}</div>
        ${lead ? "" : check("smart_routing", "Escolher o worker pelo tipo da tarefa", r.smart_routing !== false, 'data-change="routing-flag"')}
      </div>
      ${section("Cadeia de Auto-Failover", "Se um worker falhar ou ficar sem cota, o próximo continua de onde ele parou.")}
      <div class="modal-card">${chain.map((id, i) => `<div class="chain-row"><span class="muted-xs mono">${i + 1}</span><span class="mono strong">${esc(id)}</span>${workers()[id] ? (workers()[id].enabled === false ? `<span class="badge">desativado</span>` : "") : `<span class="badge bad">não existe</span>`}
        <span class="item-actions"><button class="icon-btn" data-act="chain-move" data-i="${i}" data-d="-1" ${i ? "" : "disabled"} title="Subir" aria-label="Subir ${esc(id)}">↑</button>
        <button class="icon-btn" data-act="chain-move" data-i="${i}" data-d="1" ${i < chain.length - 1 ? "" : "disabled"} title="Descer" aria-label="Descer ${esc(id)}">↓</button>
        <button class="icon-btn" data-act="chain-remove" data-i="${i}" title="Tirar da cadeia" aria-label="Tirar ${esc(id)}">✕</button></span></div>`).join("") || empty("Cadeia vazia: todos os workers ativos são usados, em ordem alfabética.")}
        ${rest.length ? `<select class="mini-input" data-change="chain-add" aria-label="Adicionar à cadeia">${options([["", "+ Adicionar worker existente à cadeia"], ...rest.map((w) => [w, w])])}</select>` : ""}
        ${llms.length ? `<div class="group-label">LLM local (sem custo, roda na sua máquina)</div>${llms.map((srv) => `<div class="chain-row"><span class="mono strong">${esc(srv.label)}</span><select class="mini-input" data-llm-model="${esc(srv.kind)}" aria-label="Modelo">${srv.models.map((m) => `<option value="${esc(m)}">${esc(m)}</option>`).join("")}</select><button class="btn btn-ghost sm" data-act="add-local-llm" data-kind="${esc(srv.kind)}" data-url="${esc(srv.base_url)}">Adicionar ao failover</button></div>`).join("")}` : ""}
        ${apiModels.length ? `<div class="group-label">Modelo via API key (pago, usa a chave do router)</div><div class="mini-list">${apiModels.slice(0, 24).map(([v, label]) => `<button class="file-row mono" data-act="add-model-to-chain" data-pick="${encodeURIComponent(v)}" title="Criar worker e adicionar ao failover">+ ${esc(label)}</button>`).join("")}</div>` : ""}
        ${check("include_git_diff", "Enviar o git diff atual ao próximo worker", f.include_git_diff !== false, 'data-change="routing-flag"')}
        <label class="inline-field">Tentativas extras por worker de API <input type="number" min="0" max="10" value="${f.max_retries ?? 1}" data-change="routing-retries" /></label>
      </div>`;
  },

  async swarm() {
    const s = manifest().swarm || {};
    return `${section("Universal Swarm", "Vários workers em paralelo, cada um em uma cópia isolada do projeto.")}
      <form class="modal-card" data-form="swarm-config" data-autosave>
        <div class="row-2">${field("Orquestrador", `<select name="orchestrator">${workerOptions(s.orchestrator, "Primeiro do pool")}</select>`, "Divide o objetivo em subtarefas.")}
        ${field("Isolamento", `<select name="isolation">${options([["git-worktree", "Git worktree"], ["subdir", "Cópia da pasta"]], s.isolation)}</select>`, "Sem um repositório Git com commits, a cópia é usada.")}</div>
        <fieldset class="pool"><legend>Pool de workers</legend>${Object.keys(workers()).map((id) => check(`pool:${id}`, id, (s.workers || []).includes(id))).join("") || empty("Nenhum worker.")}</fieldset>
        <label class="inline-field">Execuções simultâneas <input name="max_parallel" type="number" min="1" max="64" value="${s.max_parallel || 4}" /></label>
        <div class="muted-xs">Acima de 3 ou 4 ao mesmo tempo pode causar travamentos e consumir muitos tokens.</div>
        ${check("review_diffs", "O revisor de diff precisa aprovar cada lane antes da mesclagem", s.review_diffs !== false)}
      </form>`;
  },

  async images() {
    const { targets } = await api("/api/mcp-image");
    const def = (manifest().image_workers || {}).default;
    const list = Object.entries(imageWorkers());
    return `${section("Provedores de imagem", "Usados por /image, pela galeria e pelos agentes.", btn("edit-image", "+ Novo provedor", {}, "btn btn-primary sm"))}
      ${list.map(([id, w]) => `<div class="item-row ${w.enabled === false ? "off" : ""}"><label class="switch"><input type="checkbox" data-change="toggle-image" data-id="${esc(id)}" ${w.enabled === false ? "" : "checked"} aria-label="Ativar ${esc(id)}" /><i></i></label>
        <div class="item-main"><div><span class="mono strong">${esc(id)}</span> ${id === def ? `<span class="badge ok">padrão</span>` : ""}</div>
        <div class="muted-xs mono clip">${esc((IMAGE_PROVIDERS[w.provider] || { label: w.provider || w.type }).label)} · ${esc(w.provider === "agent" ? `${w.agent} · usa o login do app` : `${w.model || w.command || ""} · ${w.api_key_env || "sem chave"}`)}</div></div>
        <div class="item-actions">${id === def ? "" : btn("image-default", "Tornar padrão", { id })}${btn("edit-image", "Editar", { id })}${btn("delete-image", "Remover", { id, confirm: "Confirmar?" }, "btn btn-danger sm")}</div></div>`).join("") || empty(`Nenhum provedor. ${btn("image-presets", "Adicionar Gemini, OpenAI e fal.ai", {}, "link-btn")}`)}
      ${section("Gerar imagens a partir de outros agentes", "Instala a ferramenta generate_image (MCP sweat-image) na configuração de cada CLI.")}
      ${targets.map((t) => `<div class="modal-card"><div class="item-row flat"><div class="item-main"><span class="strong">${esc(t.label)}</span> ${t.installed ? `<span class="badge ok">instalado</span>` : ""}${t.available ? "" : `<span class="badge">CLI não encontrado</span>`}</div>
        <div class="item-actions">${t.installed ? btn("mcp-install", "Remover", { id: t.id, remove: "1", confirm: "Confirmar?" }, "btn btn-danger sm") : t.available ? btn("mcp-install", "Instalar", { id: t.id }, "btn btn-primary sm") : ""}</div></div>
        <details><summary class="muted-xs">Instalar manualmente</summary><pre class="diff-viewer mono">${esc(t.snippet)}</pre></details></div>`).join("")}`;
  },

  async permissions() {
    const p = manifest().permissions || { default: "ask", rules: [] };
    const { approvals } = await api("/api/approvals");
    const effects = [["allow", "permitir"], ["ask", "perguntar"], ["deny", "bloquear"]];
    return `${section("Permissões", "A última regra que combina vence. No modo Turbo, “perguntar” vira “permitir”; “bloquear” sempre vale.")}
      <form class="modal-card" data-form="permissions">
        ${field("Quando nenhuma regra combina", `<select name="default">${options(effects, p.default)}</select>`)}
        <div id="perm-rules">${p.rules.map(ruleRow).join("")}</div>
        <div class="btn-row">${btn("rule-add", "+ Regra")}<button class="btn btn-primary sm" type="submit">Salvar regras</button></div>
        <span class="field-hint">Ações: read, edit, write, shell, grep, glob, cli_worker (recurso = id do worker), generate_image, external_directory. Use * como curinga.</span>
      </form>
      ${section("Aprovadas com “Permitir sempre”", "")}
      ${approvals.map((a) => `<div class="item-row"><div class="item-main mono clip"><span class="badge ${a.effect === "allow" ? "ok" : "bad"}">${a.effect === "allow" ? "permitir" : "bloquear"}</span> ${esc(a.action)} · ${esc(a.resource)}</div><div class="item-actions">${btn("approval-remove", "Remover", { action: a.action, resource: a.resource })}</div></div>`).join("") || empty("Nenhuma ainda.")}`;
  },

  async hub() {
    const { items } = await api("/api/hub");
    const kinds = [["skill", "Skills"], ["instruction", "Instruções"], ["mcp", "MCPs"]];
    const targetBadge = (i) => {
      const t = Array.isArray(i.targets) ? i.targets : [];
      if (!t.length) return `<span class="badge">todos os agentes</span>`;
      if (i.applies_to_harness === false) return `<span class="badge warn" title="Configurado só para: ${esc(t.join(", "))}">outros agentes (${esc(t.join(", "))})</span>`;
      return `<span class="badge ok">${esc(t.join(" · "))}</span>`;
    };
    return `${section("Sweat Hub", "Skills, instruções e MCPs sincronizados do Sweat Hub (~/.sweat/global.yaml e sweat.yaml). Itens relevantes são injetados automaticamente no contexto.", btn("reload-config", "Recarregar do Hub"))}
      <input class="mini-input" data-filter="hub-list" placeholder="Buscar por nome, tag ou descrição…" aria-label="Buscar no Hub" />
      <div id="hub-list">${kinds.map(([k, label]) => {
        const list = items.filter((i) => i.kind === k);
        return `<details class="hub-group" ${list.length && list.length < 60 ? "open" : ""}><summary><strong>${label}</strong> <span class="badge">${list.filter((i) => i.enabled && i.applies_to_harness !== false).length} de ${list.length} ativos no Harness</span></summary>
          ${list.map((i) => `<div class="item-row ${i.enabled && i.applies_to_harness !== false ? "" : "off"}" data-filterable><label class="switch"><input type="checkbox" data-change="hub-toggle" data-kind="${k}" data-id="${esc(i.id)}" ${i.enabled ? "checked" : ""} aria-label="Ativar ${esc(i.id)}" /><i></i></label>
            <div class="item-main"><div><span class="mono strong">${esc(i.id)}</span> ${targetBadge(i)}${k !== "mcp" && i.has_content === false ? `<span class="badge warn">sem arquivo local</span>` : ""}</div><div class="muted-xs clip" title="${esc(i.description || "")}">${esc(i.description || i.command || i.url || i.source || "")}</div></div>
            <div class="item-actions">${btn("hub-preview", "Ver", { kind: k, id: i.id })}</div></div>`).join("") || empty("Nenhum item. Instale pelo Sweat Hub.")}</details>`;
      }).join("")}</div>`;
  },

  async system() {
    const st = state.status;
    const row = (label, value) => `<div class="kv"><span>${label}</span><span class="mono">${esc(value)}</span></div>`;
    return `${section(`Sweat Harness ${esc(st.version)}`, "")}
      <div class="modal-card">${row("Projeto", st.workdir)}${row("Configuração em uso", st.manifest_path)}${row("Vale para", st.manifest_scope === "project" ? "este projeto (herda a global)" : "todos os projetos")}
        ${row("Proxy OpenAI", `${st.bind_url}/v1`)}${row("Proxy Anthropic", st.bind_url)}${row("Cofre", st.vault_path)}</div>
      <div class="btn-row"><button type="button" class="btn btn-secondary" data-act="open-setup">Rodar o Setup novamente</button>${st.manifest_scope === "project" ? "" : btn("init-project", "Criar sweat.yaml neste projeto")}${btn("reload-config", "Recarregar configuração")}</div>
      ${section("Atualizações", "Baixa a última versão do GitHub, confere o SHA-256 e substitui o executável e a interface.")}
      <div class="modal-card">${updateBlock(st.version)}</div>`;
  },
};

const testLine = (t) =>
  t ? `<div class="muted-xs ${t.ok ? "good" : "bad"}">${t.ok ? `Respondeu em ${(t.elapsed_ms / 1000).toFixed(1)}s: ${esc(t.output.slice(0, 120))}` : esc(t.error || "sem resposta")}</div>` : "";

const ruleRow = (r = { action: "", resource: "*", effect: "ask" }) => `<div class="rule-row">
  <input class="mini-input mono" data-k="action" value="${esc(r.action)}" placeholder="shell" aria-label="Ação" />
  <input class="mini-input mono" data-k="resource" value="${esc(r.resource)}" placeholder="git status*" aria-label="Recurso" />
  <select class="mini-input" data-k="effect" aria-label="Efeito">${options([["allow", "permitir"], ["ask", "perguntar"], ["deny", "bloquear"]], r.effect)}</select>
  <button type="button" class="icon-btn" data-act="rule-remove" title="Remover regra" aria-label="Remover regra">✕</button></div>`;

// ---- Editors (replace the pane until saved or cancelled) ----

const editorFoot = `<div class="btn-row"><button type="button" class="btn btn-ghost sm" data-act="settings-refresh">Cancelar</button><button class="btn btn-primary sm" type="submit">Salvar</button></div>`;

async function editWorker(id, copy, seed = {}) {
  if (!presets.length) presets = (await api("/api/presets")).presets;
  const { secrets } = await api("/api/secrets");
  const src = id ? workers()[id] : { type: "cli-bridge", preset: "codex", ...seed };
  let free = `${id}-copia`;
  for (let n = 2; copy && workers()[free]; n++) free = `${id}-copia-${n}`;
  const name = copy ? free : id || seed.suggested || "";
  const isEdit = id && !copy;
  const w = { ...src };
  delete w.suggested;
  const cur = w.type === "cli-bridge" ? w.preset || "custom" : "custom";
  showForm(`${section(isEdit ? `Editar ${esc(id)}` : "Novo worker", "")}
    <form class="modal-card" data-form="worker" data-original="${isEdit ? esc(id) : ""}" data-copy="${copy ? esc(id) : ""}">
      <div class="row-2">${field("Nome", `<input name="id" class="mono" required value="${esc(name)}" placeholder="meu-worker" />`)}
      ${field("Tipo", `<select name="type" data-change="worker-type">${options([["cli-bridge", "CLI instalado"], ["api", "API"], ["local", "Modelo local"]], w.type)}</select>`)}</div>
      <div data-for="cli-bridge">
        <div class="row-2">${field("CLI", `<select name="preset" data-change="worker-preset">${options([...presets.map((p) => [p.id, p.label]), ["custom", "Outro comando"]], cur)}</select>`)}
        ${field("Comando", `<input name="command" class="mono" value="${esc(w.command || (presets.find((p) => p.id === cur) || {}).command || "")}" placeholder="codex" />`, "Nome no PATH ou caminho completo.")}</div>
        <div class="row-2">${field("Modelo (opcional)", `<input name="cli_model" class="mono" value="${esc(w.type === "cli-bridge" ? w.model || "" : "")}" placeholder="padrão do CLI" />`)}
        ${field("Sandbox", `<select name="sandbox">${options([["", "Automático (segue Ask/Turbo)"], ["read-only", "Somente leitura"], ["workspace-write", "Escrita só no projeto"], ["danger-full-access", "Acesso total (perigoso)"]], w.sandbox === "auto" ? "" : w.sandbox)}</select>`)}</div>
        ${field("Argumentos (um por linha)", `<textarea name="args" data-list="1" class="mono" rows="3" placeholder="vazio = argumentos do preset">${esc((w.args || []).join("\n"))}</textarea>`, "Aceita {prompt} {workdir} {model}. Sem {prompt}, o texto vai pela entrada padrão.")}
        ${check("use_local_proxy", "Usar o proxy local do Harness no lugar do login do CLI", w.use_local_proxy)}
        <p class="field-hint" id="preset-note"></p>
      </div>
      <div data-for="api">
        <div class="row-2">${field("Router", `<select name="router" data-change="worker-router">${options([["", "Nenhum (URL direta)"], ...Object.keys(routers()).map((r) => [r, r])], w.router)}</select>`)}
        ${field("Modelo", `<input name="model" class="mono" list="model-list" value="${esc(w.type === "cli-bridge" ? "" : w.model || "")}" placeholder="digite para buscar ou escreva o nome" autocomplete="off" />`)}</div>
        <datalist id="model-list"></datalist>
        <div class="row-2" data-direct>${field("URL base", `<input name="base_url" class="mono" value="${esc(w.base_url || "")}" placeholder="http://localhost:11434/v1" />`)}
        ${field("Nome da chave", `<input name="api_key_env" class="mono" list="key-names" value="${esc(w.raw_key ? "" : w.api_key_env || "")}" placeholder="${w.raw_key ? esc(w.api_key_env) : "do Cofre"}" />`)}</div>${keyDatalist(secrets)}
        ${field("Protocolo", `<select name="protocol">${options([["", "Automático"], ["openai", "OpenAI"], ["anthropic", "Anthropic"]], w.protocol)}</select>`)}
      </div>
      <div class="row-2">${field("Papel", `<select name="role">${options([["", "Sem papel definido"], ...ROLES], w.role)}</select>`)}
      ${field("Janela de contexto (tokens)", `<input name="context_window" type="number" min="1000" step="1000" value="${w.context_window || ""}" placeholder="200000" />`)}</div>
      ${isEdit ? "" : check("add_to_chain", "Adicionar ao fim da cadeia de failover", true)}
      ${editorFoot}
    </form>`);
  syncWorkerForm();
}

function syncWorkerForm() {
  const form = body().querySelector('[data-form="worker"]');
  const type = form.elements.type.value;
  form.querySelector('[data-for="cli-bridge"]').hidden = type !== "cli-bridge";
  form.querySelector('[data-for="api"]').hidden = type === "cli-bridge";
  const router = form.elements.router.value;
  form.querySelector("[data-direct]").hidden = !!router;
  const probed = ((state.status.probed_routers || {})[router] || {}).models || (routers()[router] || {}).manual_models || [];
  $("model-list").innerHTML = probed.map((m) => `<option value="${esc(m)}"></option>`).join("");
  const p = presets.find((x) => x.id === form.elements.preset.value);
  $("preset-note").textContent = p ? p.note : "";
}

async function saveWorker(form) {
  const f = readForm(form);
  const cli = f.type === "cli-bridge";
  const original = form.dataset.original;
  // A copy starts from everything the original has, including fields this form does not show.
  const seed = form.dataset.copy ? { ...workers()[form.dataset.copy] } : {};
  if (seed.raw_key) delete seed.api_key_env;
  delete seed.raw_key;
  const payload = {
    ...seed,
    id: f.id, type: f.type, role: f.role, context_window: f.context_window,
    model: cli ? f.cli_model : f.model,
    command: cli ? f.command : null, preset: cli ? f.preset : null, args: cli ? f.args : [],
    sandbox: cli ? f.sandbox : null, use_local_proxy: cli && f.use_local_proxy,
    router: cli ? null : f.router, base_url: cli || f.router ? null : f.base_url, protocol: cli ? null : f.protocol,
  };
  const keep = original && workers()[original].raw_key && !f.api_key_env;
  if (!keep) payload.api_key_env = cli || f.router ? null : f.api_key_env;
  if (original) payload.original_id = original;
  else Object.assign(payload, { create: true, add_to_chain: f.add_to_chain });
  await commit("/api/config/worker", payload, "Worker salvo");
}

async function editRouter(id) {
  const { secrets } = await api("/api/secrets");
  const r = id ? routers()[id] : { manual_models: [] };
  showForm(`${section(id ? `Editar ${esc(id)}` : "Novo router", "")}
    <form class="modal-card" data-form="router" data-original="${esc(id || "")}">
      ${id ? "" : field("Modelo pronto", `<select data-change="router-preset">${options([["", "Outro endereço"], ...Object.keys(ROUTER_PRESETS).map((k) => [k, k])])}</select>`)}
      ${field("Nome", `<input name="id" class="mono" required value="${esc(id || "")}" placeholder="openrouter" />`)}
      ${field("URL base", `<input name="base_url" class="mono" required value="${esc(r.base_url || "")}" placeholder="https://openrouter.ai/api/v1" />`)}
      <div class="row-2">${field("Nome da chave", `<input name="api_key_env" class="mono" list="key-names" value="${esc(r.raw_key ? "" : r.api_key_env || "")}" placeholder="${r.raw_key ? esc(r.api_key_env) : "vazio se não usa chave"}" autocomplete="off" />`, "Se você colar a chave aqui, ela vai para o Cofre.")}
      ${field("Ou salve uma chave nova", `<input name="new_key" type="password" class="mono" autocomplete="new-password" placeholder="opcional" />`)}</div>${keyDatalist(secrets)}
      ${field("Modelos adicionados à mão (um por linha)", `<textarea name="manual_models" data-list="1" class="mono" rows="3">${esc((r.manual_models || []).join("\n"))}</textarea>`, "Para endereços que não listam modelos.")}
      ${editorFoot}
    </form>`);
}

async function saveRouter(form) {
  const f = readForm(form);
  const original = form.dataset.original;
  const key = f.new_key;
  delete f.new_key;
  if (key) {
    f.api_key_env = f.api_key_env || `${f.id.toUpperCase().replace(/[^A-Z0-9]/g, "_")}_API_KEY`;
    await api("/api/secrets", { body: { name: f.api_key_env, value: key } });
  } else if (original && routers()[original].raw_key && !f.api_key_env) {
    delete f.api_key_env; // untouched masked value
  }
  if (original) f.original_id = original;
  const { probe } = await commit("/api/config/router", f);
  toast("Router salvo", probe.error ? `Ainda sem lista de modelos: ${probe.error}` : `${probe.models.length} modelo(s) descoberto(s)`, !probe.error);
}

async function editImage(id) {
  const { secrets } = await api("/api/secrets");
  const w = id ? imageWorkers()[id] : { provider: "gemini", api_key_env: "GEMINI_API_KEY", model: "gemini-2.5-flash-image" };
  const provider = w.type === "cli-bridge" ? "cli-bridge" : w.provider;
  showForm(`${section(id ? `Editar ${esc(id)}` : "Novo provedor de imagem", "")}
    <form class="modal-card" data-form="image" data-original="${esc(id || "")}">
      <div class="row-2">${field("Nome", `<input name="id" class="mono" required value="${esc(id || "")}" placeholder="gemini-image" />`)}
      ${field("Provedor", `<select name="provider" data-change="image-provider">${options(Object.entries(IMAGE_PROVIDERS).map(([k, v]) => [k, v.label]), provider)}</select>`)}</div>
      ${field("Modelo", `<input name="model" class="mono" list="image-models" value="${esc(w.model || "")}" autocomplete="off" />`)}<datalist id="image-models"></datalist>
      <div data-agent>${field("App", `<select name="agent">${options([["", "Escolha um app"], ...Object.entries(workers()).filter(([, x]) => x.type === "cli-bridge").map(([wid]) => [wid, drawingWorkers().includes(wid) ? `${wid} · tem gerador de imagens` : wid])], w.agent || "")}</select>`, "Usa o login do próprio app, sem chave de API. O app precisa ter um gerador de imagens.")}</div>
      <div class="row-2" data-api>${field("Nome da chave", `<input name="api_key_env" class="mono" list="key-names" value="${esc(w.raw_key ? "" : w.api_key_env || "")}" placeholder="${w.raw_key ? esc(w.api_key_env) : ""}" />`, "Salve o valor na aba Chaves.")}
      ${field("URL base (opcional)", `<input name="base_url" class="mono" value="${esc(w.base_url || "")}" placeholder="padrão do provedor" />`)}</div>${keyDatalist(secrets)}
      <div data-workflow>${field("Arquivo do workflow (API Format)", `<input name="workflow_path" class="mono" value="${esc(w.workflow_path || "")}" placeholder="C:\\comfy\\workflow_api.json" />`, "Coloque {prompt} no texto do workflow; {width}, {height} e {seed} são opcionais.")}</div>
      <div data-cli>${field("Comando", `<input name="command" class="mono" value="${esc(w.command || "")}" placeholder="python" />`)}
      ${field("Argumentos (um por linha)", `<textarea name="args" data-list="1" class="mono" rows="4" placeholder="gerar.py&#10;--prompt&#10;{prompt}&#10;--out&#10;{output_path}">${esc((w.args || []).join("\n"))}</textarea>`, "Aceita {prompt} {output_path} {aspect_ratio} {width} {height} {model}.")}</div>
      ${field("Pasta de saída", `<input name="output_dir" class="mono" value="${esc(w.output_dir || "./assets/images")}" />`)}
      ${check("make_default", "Usar como padrão", id && (manifest().image_workers || {}).default === id)}
      ${editorFoot}
    </form>`);
  syncImageForm(false);
}

function syncImageForm(fill) {
  const form = body().querySelector('[data-form="image"]');
  const p = IMAGE_PROVIDERS[form.elements.provider.value] || { models: [] };
  form.querySelector("[data-cli]").hidden = !p.cli;
  form.querySelector("[data-api]").hidden = !!(p.cli || p.agent);
  form.querySelector("[data-agent]").hidden = !p.agent;
  form.querySelector("[data-workflow]").hidden = !p.workflow;
  $("image-models").innerHTML = p.models.map((m) => `<option value="${esc(m)}"></option>`).join("");
  if (fill) {
    form.elements.model.value = p.models[0] || "";
    form.elements.api_key_env.value = p.key || "";
    form.elements.base_url.value = p.url || "";
  }
}

async function saveImage(form) {
  const f = readForm(form);
  const original = form.dataset.original;
  if (f.provider !== "agent") f.agent = null;
  if (original && imageWorkers()[original].raw_key && !f.api_key_env) delete f.api_key_env;
  if (original) f.original_id = original;
  else f.create = true;
  await commit("/api/config/image-worker", f, "Provedor salvo");
}

const FORMS = {
  worker: saveWorker,
  router: saveRouter,
  image: saveImage,
  secret: async (form) => {
    const f = readForm(form);
    await commit("/api/secrets", f, `Chave ${f.name} salva`);
  },
  "vault-protect": async (form) => {
    const password = form.elements.password.value;
    const confirm = form.elements.confirm.value;
    if (password !== confirm) throw new Error("As senhas não coincidem");
    await commit("/api/secrets/protect", { password }, "Cofre criptografado");
  },
  "vault-unlock": async (form) => {
    const password = form.elements.password.value;
    await commit("/api/secrets/unlock", { password }, "Cofre desbloqueado");
  },
  "vault-change": async (form) => {
    const current = form.elements.current.value;
    const password = form.elements.password.value;
    if (password !== form.elements.confirm.value) throw new Error("As senhas não coincidem");
    await commit("/api/secrets/protect", { current, password }, "Senha do Cofre alterada");
    closeModal();
  },
  "vault-unprotect-form": async (form) => {
    const password = form.elements.password.value;
    closeModal();
    await commit("/api/secrets/unprotect", { password }, "Senha removida: o Cofre voltou a ser texto puro");
  },
  permissions: async (form) => {
    const rules = [...form.querySelectorAll(".rule-row")].map((row) =>
      Object.fromEntries([...row.querySelectorAll("[data-k]")].map((el) => [el.dataset.k, el.value.trim()]))
    );
    await commit("/api/config/permissions", { default: form.elements.default.value, rules }, "Permissões salvas");
  },
  "swarm-config": async (form) => {
    const f = readForm(form);
    const pool = Object.keys(workers()).filter((id) => f[`pool:${id}`]);
    await api("/api/config/swarm", {
      body: { orchestrator: f.orchestrator, isolation: f.isolation, max_parallel: f.max_parallel, review_diffs: f.review_diffs, workers: pool },
    });
    await loadStatus();
  },
  "forge-save": saveForge,
};

document.addEventListener("submit", (ev) => {
  const form = ev.target.closest("[data-form]");
  if (!form) return;
  ev.preventDefault();
  busy(form.querySelector("[type=submit]"), () => FORMS[form.dataset.form](form));
});
document.addEventListener("change", (ev) => {
  const form = ev.target.closest("[data-autosave]");
  if (form) busy(null, () => FORMS[form.dataset.form](form));
});
document.addEventListener("input", (ev) => {
  const target = ev.target.dataset && ev.target.dataset.filter;
  if (!target) return;
  const q = ev.target.value.trim().toLowerCase();
  const list = $(target);
  list.querySelectorAll("[data-filterable], .file-row").forEach((el) => (el.hidden = !!q && !el.textContent.toLowerCase().includes(q)));
  if (q) list.querySelectorAll("details").forEach((d) => (d.open = true));
});

const setRouting = (patch) => commit("/api/config/routing", patch);
const chainNow = () => [...((manifest().routing || {}).default_chain || [])];

async function testWorker(id) {
  testResults.delete(`worker:${id}`);
  toast(`Testando ${id}…`, "Pode levar até 3 minutos");
  testResults.set(`worker:${id}`, await api("/api/workers/test", { raw: true, body: { id } }));
  await refreshSettings();
}

Object.assign(actions, {
  "settings-tab": (el) => {
    tab = el.dataset.tab;
    // Not awaited: the tab button must stay usable while its pane loads.
    render().catch((err) => toast("Não deu certo", err.message, false));
  },
  "settings-refresh": render,
  "migrate-keys": async () => {
    const { moved } = await commit("/api/secrets/migrate", {});
    toast("Chaves movidas para o Cofre", moved.join(", "));
  },
  "test-key": async (el) => {
    const { result } = await api("/api/secrets/test", { body: { name: el.dataset.name } });
    testResults.set(`key:${el.dataset.name}`, result);
    await render();
  },
  "copy-name": (el) => copyText(el.dataset.name, "Nome copiado"),
  "delete-key": (el) => commit(`/api/secrets?name=${encodeURIComponent(el.dataset.name)}`, null, "Chave removida", "DELETE"),
  "vault-lock": () => commit("/api/secrets/lock", {}, "Cofre bloqueado"),
  "vault-password": () => modalPasswordChange(),
  "vault-unprotect": () => modalVaultUnprotect(),
  rescan: () => {
    clis = null;
    return render();
  },
  "activate-cli": async (el) => {
    const { worker_id } = await api("/api/detect-clis/activate", { body: { id: el.dataset.id } });
    clis = null;
    await loadStatus();
    await refreshSettings();
    toast(`${worker_id} ativado`, "Adicionado ao fim da cadeia de failover");
  },
  "test-worker": (el) => testWorker(el.dataset.id),
  "edit-worker": (el) => editWorker(el.dataset.id, !!el.dataset.copy),
  "delete-worker": (el) => commit(`/api/config/worker?id=${encodeURIComponent(el.dataset.id)}`, null, "Worker removido", "DELETE"),
  "toggle-worker": (el) => commit("/api/config/worker", { id: el.dataset.id, enabled: el.checked }),
  "worker-type": syncWorkerForm,
  "worker-router": syncWorkerForm,
  "worker-preset": (el) => {
    const p = presets.find((x) => x.id === el.value);
    el.form.elements.command.value = p ? p.command : "";
    syncWorkerForm();
  },
  "worker-from-model": (el) => {
    const { router, model } = el.dataset;
    tab = "workers";
    const suggested = model.split("/").pop().replace(/[^\w.-]/g, "-").slice(0, 64);
    return render().then(() => editWorker("", false, { type: "api", router, model, suggested }));
  },
  "detect-local-llms": async () => {
    localLlms = null;
    await loadLocalLlms(true);
    await refreshSettings();
  },
  "add-local-llm": async (el) => {
    const kind = el.dataset.kind;
    const sel = document.querySelector(`[data-llm-model="${kind}"]`);
    const model = (sel && sel.value) || (sel && sel.options[0] && sel.options[0].value) || "";
    if (!model) return toast("Escolha um modelo", "Baixe um modelo no servidor local primeiro", false);
    const { worker_id } = await api("/api/config/local-worker", { body: { kind, base_url: el.dataset.url, model } });
    await loadStatus();
    await refreshSettings();
    toast(`${worker_id} adicionado ao failover`, model);
  },
  "add-model-to-chain": async (el) => {
    const [router, ...rest] = decodeURIComponent(el.dataset.pick).split("|");
    const model = rest.join("|");
    const { worker_id } = await api("/api/config/model-worker", { body: { router, model } });
    await loadStatus();
    await refreshSettings();
    toast(`${worker_id} adicionado ao failover`, model);
  },
  "probe-all": async () => {
    await probeAll();
    await refreshSettings();
  },
  "probe-router": async (el) => {
    const { results } = await api("/api/probe", { body: { router_id: el.dataset.id } });
    await loadStatus();
    await refreshSettings();
    toast(results[0].error ? "Sem lista de modelos" : `${results[0].models.length} modelo(s)`, results[0].error || "", !results[0].error);
  },
  "edit-router": (el) => editRouter(el.dataset.id),
  "delete-router": (el) => commit(`/api/config/router?id=${encodeURIComponent(el.dataset.id)}`, null, "Router removido", "DELETE"),
  "router-preset": (el) => {
    const [url, key] = ROUTER_PRESETS[el.value] || ["", ""];
    const f = el.form.elements;
    f.id.value = el.value;
    f.base_url.value = url;
    f.api_key_env.value = key;
  },
  "chain-move": (el) => {
    const chain = chainNow();
    const i = Number(el.dataset.i);
    const j = i + Number(el.dataset.d);
    [chain[i], chain[j]] = [chain[j], chain[i]];
    return setRouting({ default_chain: chain });
  },
  "chain-remove": (el) => {
    const chain = chainNow();
    chain.splice(Number(el.dataset.i), 1);
    return setRouting({ default_chain: chain });
  },
  "chain-add": (el) => el.value && setRouting({ default_chain: [...chainNow(), el.value] }),
  "routing-flag": (el) => setRouting({ [el.name]: el.checked }),
  "routing-retries": (el) => setRouting({ max_retries: Number(el.value) || 0 }),
  "routing-role": (el) => setRouting({ [el.dataset.role]: el.value || null }),
  "edit-image": (el) => editImage(el.dataset.id),
  "toggle-image": (el) => commit("/api/config/image-worker", { id: el.dataset.id, enabled: el.checked }),
  "image-provider": () => syncImageForm(true),
  "image-maker": (el) => {
    if (!el.value) return;
    if (!el.value.startsWith("agent:")) return actions["image-default"]({ dataset: { id: el.value } });
    const agent = el.value.slice(6);
    let id = `${agent.replace(/-sub$/, "")}-image`;
    for (let n = 2; imageWorkers()[id]; n++) id = `${agent}-image-${n}`;
    return commit("/api/config/image-worker", { id, provider: "agent", agent, create: true, make_default: true }, `Imagens agora são geradas por ${agent}`);
  },
  "image-default": (el) => commit("/api/config/image-default", { id: el.dataset.id }, "Provedor padrão alterado"),
  "image-presets": () => commit("/api/config/image-presets", {}, "Provedores adicionados"),
  "delete-image": (el) => commit(`/api/config/image-worker?id=${encodeURIComponent(el.dataset.id)}`, null, "Provedor removido", "DELETE"),
  "mcp-install": async (el) => {
    const { message } = await api("/api/mcp-image/install", { body: { target: el.dataset.id, remove: !!el.dataset.remove } });
    await refreshSettings();
    toast(el.dataset.remove ? "MCP removido" : "MCP instalado", message);
  },
  "rule-add": () => $("perm-rules").insertAdjacentHTML("beforeend", ruleRow()),
  "rule-remove": (el) => el.closest(".rule-row").remove(),
  "approval-remove": async (el) => {
    const q = new URLSearchParams({ action: el.dataset.action, resource: el.dataset.resource });
    await commit(`/api/approvals?${q}`, null, "Aprovação removida", "DELETE");
  },
  "hub-toggle": async (el) => {
    try {
      await api("/api/hub/toggle", { body: { kind: el.dataset.kind, id: el.dataset.id, enabled: el.checked } });
    } catch (err) {
      el.checked = !el.checked;
      throw err;
    }
  },
  "hub-preview": async (el) => {
    const { kind, id } = el.dataset;
    const { content } = await api(`/api/hub/content?kind=${encodeURIComponent(kind)}&id=${encodeURIComponent(id)}`);
    openModal(`${id} (${kind})`, `<pre class="code-preview mono">${esc(content || "(sem conteúdo em ~/.sweat/packages/)")}</pre>`, true);
  },
  "init-project": () => commit("/api/config/init-project", {}, "sweat.yaml criado"),
  "check-update": async () => {
    updateInfo = null;
    updateInfo = (await api("/api/update/check")).update;
    await refreshSettings();
  },
  "apply-update": async () => {
    if (updateBusy) return;
    updateBusy = true;
    await refreshSettings();
    try {
      const res = await api("/api/update/apply", { body: {} });
      updateBusy = false;
      updateInfo = null;
      toast(`Atualizado para ${res.version}`, "Feche e abra o Sweat Harness de novo para usar a nova versão.");
      await refreshSettings();
    } catch (err) {
      updateBusy = false;
      toast("Falha ao atualizar", err.message || "tente de novo", false);
      await refreshSettings();
    }
  },
  "open-setup": async () => { const m = await import("/setup.js"); m.openSetup(); },
  "reload-config": () => commit("/api/config/reload", {}, "Configuração recarregada"),
});

// ---- Instruction Forge ----

let draft = null;

let forgePrefill = null;

export function openForge(prefill = null) {
  draft = null;
  forgePrefill = prefill;
  renderForge();
}

// ---- Self-update ----

let updateInfo = null;
let updateBusy = false;

function updateBlock(version) {
  if (!updateInfo) {
    return `<div class="item-row flat"><div class="item-main"><div><span class="strong">Sweat Harness</span> <span class="badge">v${esc(version)}</span></div><div class="muted-xs">Verifica no GitHub se saiu uma versão nova.</div></div><div class="item-actions">${btn("check-update", "Verificar atualizações", {}, "btn btn-secondary sm")}</div></div>`;
  }
  const i = updateInfo;
  if (i.error) {
    return `<div class="item-row flat"><div class="item-main"><div><span class="strong">Sweat Harness</span> <span class="badge">v${esc(version)}</span></div><div class="muted-xs bad">${esc(i.error)}</div></div><div class="item-actions">${btn("check-update", "Tentar de novo", {}, "btn btn-ghost sm")}</div></div>`;
  }
  if (!i.available) {
    return `<div class="item-row flat"><div class="item-main"><div><span class="strong">Sweat Harness</span> <span class="badge ok">v${esc(i.current)} é a mais recente</span></div><div class="muted-xs">Última versão publicada: ${esc(i.latest)}</div></div><div class="item-actions">${btn("check-update", "Verificar de novo", {}, "btn btn-ghost sm")}</div></div>`;
  }
  return `<div class="item-row flat"><div class="item-main"><div><span class="strong">Sweat Harness</span> <span class="badge ok">nova versão ${esc(i.latest)}</span> <span class="muted-xs">(você tem v${esc(i.current)})</span></div>
      <div class="muted-xs">Pacote: <span class="mono">${esc(i.asset_name)}</span>${i.size ? ` · ${(i.size / 1048576).toFixed(1)} MB` : ""}</div>
      ${i.notes ? `<div class="muted-xs" style="white-space:pre-wrap">${esc(i.notes.slice(0, 600))}</div>` : ""}</div>
      <div class="item-actions"><button type="button" class="btn btn-primary sm" data-act="apply-update" ${updateBusy ? "disabled" : ""}>${updateBusy ? "Atualizando…" : "Atualizar agora"}</button></div></div>`;
}

// ---- Local LLMs (Ollama, LM Studio, llama.cpp, vLLM…) ----

let localLlms = null;
async function loadLocalLlms(force = false) {
  if (localLlms && !force) return localLlms;
  try {
    localLlms = (await api("/api/local-llms")).servers || [];
  } catch {
    localLlms = [];
  }
  return localLlms;
}

function localLlmBlock() {
  if (!localLlms) {
    return `<div class="modal-card"><div class="item-row flat"><div class="item-main"><div><span class="strong">LLM local</span></div><div class="muted-xs">Ollama, LM Studio, llama.cpp, vLLM e outros servidores locais</div></div><div class="item-actions"><button type="button" class="btn btn-ghost sm" data-act="detect-local-llms">Detectar</button></div></div></div>`;
  }
  const up = localLlms.filter((x) => x.up);
  const down = localLlms.filter((x) => !x.up);
  return `<div class="modal-card"><div class="item-row flat"><div class="item-main"><div><span class="strong">LLM local</span> ${up.length ? `<span class="badge ok">${up.length} rodando</span>` : `<span class="badge">nenhum rodando</span>`}</div>
      <div class="muted-xs">Servidores locais compatíveis com OpenAI, nas portas padrão. Nada é instalado.</div></div>
      <div class="item-actions"><button type="button" class="btn btn-ghost sm" data-act="detect-local-llms">Procurar de novo</button></div></div>
    ${up.map((srv) => `<div class="item-row"><div class="item-main"><div><span class="mono strong">${esc(srv.label)}</span> <span class="muted-xs mono">${esc(srv.base_url)}</span> ${srv.models.length ? `<span class="badge ok">${srv.models.length} modelo(s)</span>` : `<span class="badge warn">sem modelos</span>`}</div>
      ${srv.models.length ? `<div class="muted-xs">${srv.models.slice(0, 6).map(esc).join(", ")}${srv.models.length > 6 ? "…" : ""}</div>` : `<div class="muted-xs">Baixe um modelo no servidor para usá-lo.</div>`}</div>
      <div class="item-actions">${srv.models.length ? `<select class="mini-input" data-llm-model="${esc(srv.kind)}" aria-label="Modelo">${srv.models.map((m) => `<option value="${esc(m)}">${esc(m)}</option>`).join("")}</select>${btn("add-local-llm", "Usar como worker", { kind: srv.kind, url: srv.base_url })} ` : ""}</div></div>`).join("")}
    ${down.length ? `<div class="muted-xs">Não encontrados: ${down.map((x) => `${esc(x.label)} (${esc(x.base_url)}) ${x.error ? "— " + esc(x.error) : ""}`).join(" · ")}</div>` : ""}</div>`;
}

function renderForge() {
  const areas = ["Backend", "Frontend", "DevOps", "SQL/Dados", "Game Dev", "Security", "Geral"];
  openModal(
    "Instruction Forge",
    draft
      ? `<form class="forge-editor" data-form="forge-save">
          <div class="muted-xs">${draft.worker ? `Rascunho de ${esc(draft.worker)}. ` : ""}Revise e ajuste: nada foi salvo ainda.</div>
          <div class="row-2">${field("Nome do perfil", `<input name="id" class="mono" required value="${esc(draft.id)}" />`)}${field("Área", `<input name="area" value="${esc(draft.area)}" />`)}</div>
          ${field("Objetivo", `<input name="goal" value="${esc(draft.goal)}" />`)}
          ${field("Instruções", `<textarea name="system_prompt" class="mono" rows="14" required>${esc(draft.system_prompt)}</textarea>`)}
          <div class="row-2">${field("Skills recomendadas (uma por linha)", `<textarea name="recommended_skills" data-list="1" class="mono" rows="3">${esc(draft.recommended_skills.join("\n"))}</textarea>`)}
          ${field("MCPs recomendados (um por linha)", `<textarea name="recommended_mcps" data-list="1" class="mono" rows="3">${esc(draft.recommended_mcps.join("\n"))}</textarea>`)}</div>
          <div class="inline-row"><input id="registry-q" class="mini-input" placeholder="Buscar no sweat-registry local…" aria-label="Buscar no registro" /><button type="button" class="btn btn-ghost sm" data-act="registry-search">Buscar</button></div>
          <div id="registry-results" class="mini-list"></div>
          <div class="btn-row"><button type="button" class="btn btn-ghost" data-act="forge-back">Voltar</button><button type="submit" class="btn btn-primary">Salvar perfil</button></div>
        </form>`
      : `<div class="modal-card" id="forge-ask">
          <div class="row-2">${field("Área", `<select name="area">${options(areas.map((a) => [a, a]))}</select>`)}${field("Escrito por", `<select name="worker">${workerOptions("", "Auto-Failover")}</select>`)}</div>
          ${field("O que este especialista deve fazer?", `<textarea name="goal" rows="3" placeholder="Ex.: revisar migrações Postgres procurando locks longos e índices ausentes">${esc(forgePrefill || "")}</textarea>`)}
          <div class="btn-row"><button class="btn btn-ghost" data-act="forge-blank">Escrever eu mesmo</button><button class="btn btn-primary" data-act="forge-generate">Gerar com IA</button></div>
        </div>
        <div class="group-label">Perfis</div>
        ${state.profiles.map((p) => `<div class="item-row"><div class="item-main"><div><span class="strong">${esc(p.name)}</span> <span class="badge">${p.source === "custom" ? "seu" : "nativo"}</span></div><div class="muted-xs">${esc(p.description)}</div></div>
          <div class="item-actions">${btn("forge-use", "Usar", { id: p.id })}${btn("forge-edit", p.source === "custom" ? "Editar" : "Copiar", { id: p.id })}${p.source === "custom" ? btn("forge-delete", "Remover", { id: p.id, confirm: "Confirmar?" }, "btn btn-danger sm") : ""}</div></div>`).join("")}`,
    true
  );
}

async function saveForge(form) {
  const f = readForm(form);
  // Editing your own profile replaces it; a name that already exists otherwise is a mistake to flag.
  const { profile } = await api("/api/forge", { body: { ...f, overwrite: draft.editing === f.id } });
  await loadProfiles();
  $("composer-profile").value = profile.id;
  $("composer-profile").dispatchEvent(new Event("change"));
  closeModal();
  toast(`Perfil ${profile.id} salvo e selecionado`, profile.file_path);
}

const emptyDraft = (f) => ({ id: "", area: f.area, goal: f.goal, system_prompt: "", recommended_skills: [], recommended_mcps: [], worker: "" });

Object.assign(actions, {
  "forge-back": openForge,
  "forge-blank": () => {
    draft = emptyDraft(readForm($("forge-ask")));
    renderForge();
  },
  "forge-generate": async () => {
    const f = readForm($("forge-ask"));
    if (!f.goal) return toast("Descreva o que o especialista deve fazer", "", false);
    const note = document.createElement("div");
    note.className = "working-line";
    const run_id = newRunId();
    note.innerHTML = `<span class="spinner-dot"></span><span>Escrevendo o perfil…</span><button class="link-btn" data-act="cancel-run" data-id="${run_id}">Cancelar</button>`;
    $("forge-ask").appendChild(note);
    try {
      const res = await api("/api/forge/generate", { body: { ...f, run_id } });
      // Closed while waiting: do not pop a dialog over whatever the user is doing now.
      if (!note.isConnected) return toast("O perfil ficou pronto, mas a janela foi fechada", "", false);
      draft = res.draft;
      renderForge();
    } finally {
      note.remove();
    }
  },
  "forge-use": (el) => {
    $("composer-profile").value = el.dataset.id;
    $("composer-profile").dispatchEvent(new Event("change"));
    closeModal();
  },
  "forge-edit": (el) => {
    const p = state.profiles.find((x) => x.id === el.dataset.id);
    const own = p.source === "custom";
    draft = { ...emptyDraft({ area: p.area, goal: p.description }), id: own ? p.id : `${p.id}-meu`, editing: own ? p.id : "", system_prompt: p.system_prompt, recommended_skills: p.recommended_skills, recommended_mcps: p.recommended_mcps };
    renderForge();
  },
  "forge-delete": async (el) => {
    await api(`/api/forge?id=${encodeURIComponent(el.dataset.id)}`, { method: "DELETE" });
    await loadProfiles();
    renderForge();
  },
  "registry-search": async () => {
    const { items } = await api(`/api/registry?q=${encodeURIComponent($("registry-q").value)}`);
    $("registry-results").innerHTML = items
      .filter((i) => i.kind !== "instruction")
      .map((i) => `<button type="button" class="file-row" data-act="registry-add" data-kind="${esc(i.kind)}" data-id="${esc(i.id)}" title="${esc(i.description || "")}"><span class="badge">${esc(i.kind)}</span> <span class="mono">${esc(i.id)}</span> ${esc(i.description || "")}</button>`)
      .join("") || empty("Nada encontrado no registro local.");
  },
  "registry-add": (el) => {
    const area = document.querySelector(`[name=${el.dataset.kind === "mcp" ? "recommended_mcps" : "recommended_skills"}]`);
    const lines = area.value.split("\n").filter(Boolean);
    if (!lines.includes(el.dataset.id)) area.value = [...lines, el.dataset.id].join("\n");
  },
});

// ---- Vault password modals ----

function openVaultModal(title, formName, fields, submitLabel, danger = false) {
  openModal(
    title,
    `<form class="modal-card" data-form="${formName}">
      ${fields}
      <div class="muted-xs">Se você esquecer a senha, as chaves do Cofre não podem ser recuperadas.</div>
      <div class="btn-row"><button class="btn btn-ghost" type="button" data-act="close-modal">Cancelar</button><button class="btn ${danger ? "btn-danger" : "btn-primary"}" type="submit">${esc(submitLabel)}</button></div>
    </form>`
  );
}

function modalPasswordChange() {
  openVaultModal("Trocar senha do Cofre", "vault-change", `
    <div class="row-2">
      ${field("Senha atual", `<input name="current" type="password" class="mono" autocomplete="current-password" />`)}
      ${field("Nova senha", `<input name="password" type="password" class="mono" autocomplete="new-password" placeholder="mínimo 4 caracteres" />`)}
    </div>
    ${field("Confirmar nova senha", `<input name="confirm" type="password" class="mono" autocomplete="new-password" />`)}`, "Trocar senha");
}

function modalVaultUnprotect() {
  openVaultModal("Remover senha do Cofre", "vault-unprotect-form",
    field("Senha atual", `<input name="password" type="password" class="mono" autocomplete="current-password" />`),
    "Remover senha e gravar em texto puro", true);
}

// ---- Swarm launcher ----

export function openSwarm() {
  const s = manifest().swarm || {};
  const enabled = Object.entries(workers()).filter(([, w]) => w.enabled !== false);
  const pool = enabled.length ? enabled : Object.entries(workers());
  const sameOptions = [["", "Cada um do pool (" + ((s.workers || []).join(", ") || "cadeia de failover") + ")"]]
    .concat(pool.map(([id, w]) => [id, id + " · " + (w.model || w.preset || w.command || w.type)]));
  openModal(
    "Universal Swarm",
    `${field("Objetivo", `<textarea id="m-goal" rows="4" placeholder="Ex.: criar o endpoint de busca, os testes e a documentação"></textarea>`, "O orquestrador divide o trabalho; cada worker edita uma cópia isolada.")}
     <div class="row-2">
       ${field("Modelo / worker", `<select id="m-swarm-worker">${options(sameOptions, "")}</select>`, "Escolha um worker para todos usarem o mesmo modelo, ou deixe o pool misto.")}
       ${field("Processos (lanes)", `<input id="m-swarm-count" type="number" min="0" max="64" step="1" value="0" inputmode="numeric" />`, "0 = o orquestrador decide (1 a 5). 1 a 64 = N cópias da mesma tarefa, com o mesmo prompt.")}
     </div>
     <div class="muted-xs">Pool: ${esc((s.workers || []).join(", ") || "cadeia de failover")} · até ${s.max_parallel || 4} em paralelo · ${btn("settings-open", "alterar", { tab: "swarm" }, "link-btn")}</div>
     <div id="m-swarm-warn" class="muted-xs bad" role="alert" hidden></div>
     ${check("merge", "Mesclar sozinho no fim o que for concluído (e aprovado pelo revisor, se houver)", false, 'id="m-merge"')}
     <div class="btn-row"><button class="btn btn-ghost" data-act="close-modal">Cancelar</button><button class="btn btn-primary" data-act="swarm-go">Iniciar</button></div>`
  );
  const countEl = $("m-swarm-count");
  const warnEl = $("m-swarm-warn");
  const refreshWarn = () => {
    const n = Math.max(0, Math.min(64, Number(countEl.value || 0) || 0));
    const same = !!$("m-swarm-worker").value;
    const heavy = n >= 3 || (same && n >= 2);
    warnEl.hidden = !heavy;
    warnEl.textContent = n >= 8
      ? `⚠ ${n} processos em paralelo podem travar o computador, esgotar a memória e gastar muitos tokens. Só continue se tiver certeza (até ${s.max_parallel || 4} rodam ao mesmo tempo).`
      : `⚠ Várias cópias${same ? " do mesmo modelo" : ""} em paralelo podem causar travamentos e consumir muitos tokens.`;
  };
  countEl.addEventListener("input", refreshWarn);
  $("m-swarm-worker").addEventListener("change", refreshWarn);
  refreshWarn();
}

actions["settings-open"] = (el) => openSettings(el.dataset.tab);
actions["swarm-go"] = async () => {
  const goal = $("m-goal").value.trim();
  if (!goal) return toast("Descreva o objetivo", "", false);
  const merge = $("m-merge").checked;
  const worker = $("m-swarm-worker").value;
  const count = Math.max(0, Math.min(64, Number($("m-swarm-count").value || 0) || 0));
  if (count >= 3 || (worker && count >= 2)) {
    const fine = window.confirm(`Iniciar ${count} processos em paralelo${worker ? " com o mesmo modelo (" + worker + ")" : ""}?\n\nIsso pode causar travamentos, esgotar a memória e consumir muitos tokens.`);
    if (!fine) return;
  }
  closeModal();
  await launchSwarm(goal, merge, Object.assign({}, worker ? { workers: [worker] } : {}, count > 0 ? { count } : {}));
};

// ---- Image gallery ----

export function openImages() {
  const list = Object.entries(imageWorkers()).filter(([, w]) => w.enabled !== false);
  const def = (manifest().image_workers || {}).default;
  openModal(
    "Imagens",
    `${list.length ? `<div class="modal-card" id="image-form">
      ${field("O que desenhar?", `<textarea name="prompt" rows="3" placeholder="Diagrama de arquitetura minimalista em tons escuros"></textarea>`)}
      <div class="row-2">${field("Provedor", `<select name="worker">${options(list.map(([id, w]) => [id, `${id} · ${w.model || w.provider}`]), def)}</select>`)}
      ${field("Proporção", `<select name="aspect_ratio">${options(["1:1", "16:9", "9:16", "4:3", "3:4"].map((a) => [a, a]))}</select>`)}</div>
      <div class="btn-row">${btn("settings-open", "Provedores", { tab: "images" }, "btn btn-ghost")}<button class="btn btn-primary" data-act="image-go">Gerar imagem</button></div></div>`
      : empty(`Nenhum provedor de imagem ativo. ${btn("settings-open", "Configurar", { tab: "images" }, "link-btn")}`)}
     <div class="gallery-grid" id="gallery">${gallery()}</div>`,
    true
  );
}

const gallery = () =>
  state.images.map((i) => `<button class="gallery-card" data-act="zoom-image" data-path="${esc(i.output_path)}" title="${esc(i.prompt)}"><img src="${esc(imageUrl(i.output_path))}" alt="${esc(i.prompt)}" loading="lazy" /><span class="cap mono clip">${esc(i.model || i.provider)} · ${esc(i.aspect_ratio)}</span></button>`).join("") ||
  empty("Nenhuma imagem gerada ainda.");

/** Redraws the open gallery, e.g. when an agent has just generated an image. */
export function drawGallery() {
  if ($("gallery")) $("gallery").innerHTML = gallery();
}

actions["image-go"] = async () => {
  const f = readForm($("image-form"));
  if (!f.prompt) return toast("Descreva a imagem", "", false);
  const { image } = await api("/api/image", { body: f });
  await loadImages();
  drawGallery();
  toast("Imagem salva", image.output_path);
};
