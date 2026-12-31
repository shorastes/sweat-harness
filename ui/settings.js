// Settings center, Instruction Forge, Swarm launcher and image gallery.

import {
  $, state, manifest, workers, routers, imageWorkers, esc, toast, api, copyText, imageUrl, options, actions, busy,
  openModal, closeModal, readForm, field, check, newRunId, prefs,
} from "/core.js";
import { tr, onLangChange, langSwitchHtml } from "/i18n.js";
import { formatUsd } from "/swarm_ui.js";
import { loadStatus, loadProfiles, loadImages, launchSwarm, probeAll } from "/app.js";

const getTabs = () => [
  ["keys", tr("Keys", "Chaves")],
  ["clis", "CLIs"],
  ["workers", "Workers"],
  ["routers", "Routers"],
  ["routing", tr("Roles & Failover", "Papéis & Failover")],
  ["swarm", "Swarm"],
  ["images", tr("Images", "Imagens")],
  ["permissions", tr("Permissions", "Permissões")],
  ["hooks", "Hooks"],
  ["hub", "Sweat Hub"],
  ["system", tr("System", "Sistema")],
];

const getRoles = () => [
  ["general", tr("General", "Geral")],
  ["code", tr("Code", "Código")],
  ["architect", tr("Architecture / Debug", "Arquitetura / Debug")],
  ["mechanical", tr("Mechanical", "Mecânico")],
  ["reviewer", tr("Reviewer", "Revisor")],
];
const KEY_NAMES = ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "FAL_KEY", "XAI_API_KEY", "STABILITY_API_KEY", "OPENROUTER_API_KEY", "GROQ_API_KEY", "DEEPSEEK_API_KEY"];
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
const getImageProviders = () => ({
  agent: { label: tr("Installed app (agy, Codex, Gemini, Grok, Qwen…)", "App instalado (agy, Codex, Gemini, Grok, Qwen…)"), models: [], agent: true },
  gemini: { label: "Google Gemini / Imagen (Nano Banana)", key: "GEMINI_API_KEY", models: ["gemini-2.5-flash-image", "gemini-3.1-flash-image-preview", "imagen-4.0-generate-001", "imagen-4.0-fast-generate-001", "imagen-3.0-generate-002"] },
  openai: { label: tr("OpenAI (or compatible)", "OpenAI (ou compatível)"), key: "OPENAI_API_KEY", models: ["gpt-image-1", "gpt-image-1.5", "dall-e-3"] },
  xai: { label: "xAI Grok Imagine", key: "XAI_API_KEY", models: ["grok-2-image-1212", "grok-imagine-image"] },
  openrouter: { label: "OpenRouter (Gemini / GPT Image)", key: "OPENROUTER_API_KEY", models: ["google/gemini-2.5-flash-image", "openai/gpt-5-image"] },
  "fal-ai": { label: "fal.ai Flux", key: "FAL_KEY", models: ["fal-ai/flux/schnell", "fal-ai/flux/dev", "fal-ai/flux-pro/v1.1", "fal-ai/flux-pro/v1.1-ultra"] },
  stability: { label: "Stability AI (Stable Image)", key: "STABILITY_API_KEY", models: ["core", "ultra", "sd3"] },
  automatic1111: { label: tr("Local Stable Diffusion (AUTOMATIC1111)", "Stable Diffusion local (AUTOMATIC1111)"), url: "http://127.0.0.1:7860", models: [] },
  comfyui: { label: tr("Local ComfyUI", "ComfyUI local"), url: "http://127.0.0.1:8188", models: [], workflow: true },
  "cli-bridge": { label: tr("Custom script / CLI", "Script / CLI próprio"), models: [], cli: true },
});

// CLIs that ship with an image tool or official image extension.
const DRAWING_CLIS = ["agy", "codex", "hermes", "gemini", "grok", "cursor", "opencode", "qwen"];

let tab = "keys";
let hubStatusFilter = "all";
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
const workerOptions = (selected, none = tr("Auto (uses chain)", "Automático (usa a cadeia)")) =>
  options([["", none], ...Object.keys(workers()).map((id) => [id, id])], selected || "");
const keyDatalist = (secrets) => datalist("key-names", [...new Set([...secrets.map((s) => s.name), ...KEY_NAMES])]);

export async function openSettings(which) {
  if (which) tab = which;
  openModal(
    tr("Settings", "Configurações"),
    `<div class="settings"><nav class="settings-nav" role="tablist">${getTabs().map(
      ([id, label]) => `<button role="tab" data-act="settings-tab" data-tab="${id}">${esc(label)}</button>`
    ).join("")}</nav><div class="settings-pane" id="settings-pane" role="tabpanel"></div></div>`,
    true
  );
  await render();
}

export async function refreshSettings() {
  if (isOpen()) await render();
}

onLangChange(() => {
  if (isOpen()) {
    $("modal-title").textContent = tr("Settings", "Configurações");
    const nav = document.querySelector(".settings-nav");
    if (nav) {
      nav.innerHTML = getTabs().map(
        ([id, label]) => `<button role="tab" data-act="settings-tab" data-tab="${id}">${esc(label)}</button>`
      ).join("");
    }
    render();
  }
});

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
    if (isOpen() && mine === drawing) body().innerHTML = `<div class="working-line"><span class="spinner-dot"></span><span>${tr("Loading…", "Carregando…")}</span></div>`;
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

const getSourceBadge = (source) => ({
  vault: ["ok", tr("Vault", "Cofre")],
  env: ["", tr("env variable", "variável de ambiente")],
  missing: ["bad", tr("not found", "não encontrada")],
})[source] || ["", source];

function rawKeyBanner() {
  const raw = (state.status && state.status.raw_keys) || [];
  return raw.length
    ? `<div class="banner warn"><div><strong>${tr("Exposed key in config file", "Chave exposta no arquivo de configuração")}</strong><div class="muted-xs">${esc(raw.join(", "))} — ${tr("the raw key is written in YAML instead of its name.", "a chave está escrita no YAML em vez do nome dela.")}</div></div>${btn("migrate-keys", tr("Move to Vault", "Mover para o Cofre"), {}, "btn btn-primary sm")}</div>`
    : "";
}

const drawingWorkers = () =>
  Object.entries(workers()).filter(([, w]) => w.type === "cli-bridge" && DRAWING_CLIS.includes(w.preset || w.command)).map(([id]) => id);

/** Image providers plus the installed apps that can draw but have no provider entry yet. */
function imageMakerSelect() {
  const section = manifest().image_workers || {};
  const list = Object.entries(imageWorkers()).filter(([, w]) => w.enabled !== false);
  const taken = new Set(list.map(([, w]) => w.agent));
  return `<select data-change="image-maker" aria-label="${tr("Image generator", "Quem gera imagens")}">${options([
    ...(section.default && list.some(([id]) => id === section.default) ? [] : [["", tr("Choose who generates images", "Escolha quem gera imagens")]]),
    ...list.map(([id, w]) => [id, w.provider === "agent" ? `${w.agent} (${tr("installed app", "app instalado")})` : `${id} · ${w.model || w.provider}`]),
    ...drawingWorkers().filter((id) => !taken.has(id)).map((id) => [`agent:${id}`, `${id} (${tr("installed app", "app instalado")})`]),
  ], section.default || "")}</select>`;
}

const PANES = {
  async keys() {
    const { secrets, path, vault } = await api("/api/secrets");
    const protectedVault = vault.protected;
    const lockedVault = vault.locked;
    const vaultNotice = !protectedVault
      ? `<div class="banner warn"><div><strong>${tr("Key file is not encrypted", "O arquivo de chaves não está criptografado")}</strong><div class="muted-xs">${tr("Anyone with access to your OS account (or backups) can read the keys. Set an encryption password to protect it.", "Quem acessa sua conta do sistema (ou uma cópia do backups) consegue ler as chaves. Ative uma senha de criptografia para protegê-lo.")}</div></div></div>`
      : lockedVault
      ? `<div class="banner warn"><div><strong>${tr("Vault locked", "Cofre bloqueado")}</strong><div class="muted-xs">${tr("Keys are encrypted. Enter your password to unlock for this session; until then, Vault-backed providers cannot authenticate.", "As chaves estão cifradas. Digite a senha para desbloquear nesta sessão; até lá, os provedores que usam o Cofre não conseguem autenticar.")}</div></div></div>`
      : "";
    const vaultControls = protectedVault
      ? `<form class="modal-card" data-form="vault-unlock">
          <div class="row-2">
            ${field(tr("Vault password", "Senha do Cofre"), `<input name="password" type="password" class="mono" autocomplete="current-password" placeholder="${lockedVault ? tr("enter password", "digite a senha") : tr("unlock again", "desbloquear de novo")}" />`)}
          </div>
          <div class="btn-row">
            ${lockedVault ? `<button class="btn btn-primary sm" type="submit">${tr("Unlock", "Desbloquear")}</button>` : btn("vault-lock", tr("Lock now", "Bloquear agora"))}
            ${btn("vault-unprotect", tr("Remove password", "Remover senha"), {}, "btn btn-danger sm")}
            ${btn("vault-password", tr("Change password", "Trocar senha"), {}, "btn sm")}
          </div>
        </form>`
      : `<form class="modal-card" data-form="vault-protect">
          <div class="row-2">
            ${field(tr("New encryption password", "Nova senha de criptografia"), `<input name="password" type="password" class="mono" autocomplete="new-password" placeholder="${tr("at least 4 characters", "mínimo 4 caracteres")}" />`, tr("Keys will be sealed with AES-256-GCM under a password-derived key.", "As chaves passam a ser cifradas com AES-256-GCM e uma chave derivada da senha."))}
            ${field(tr("Confirm password", "Confirmar senha"), `<input name="confirm" type="password" class="mono" autocomplete="new-password" />`)}
          </div>
          <div class="muted-xs">${tr("If you forget this password, Vault keys cannot be recovered.", "Se você esquecer a senha, as chaves do Cofre não podem ser recuperadas.")}</div>
          <div class="btn-row"><button class="btn btn-primary sm" type="submit">${tr("Encrypt Vault", "Criptografar o Cofre")}</button></div>
        </form>`;
    const spend = (state.status && state.status.api_spend) || { total_usd: 0, today_usd: 0 };
    const spendCard = `<div class="modal-card">
      <div class="item-row flat">
        <div class="item-main">
          <div class="strong">${tr("API Key Spend (USD)", "Gasto em Chaves de API (USD)")}</div>
          <div class="muted-xs">${tr("Tracked automatically for API-key workers (exact when reported by OpenRouter, otherwise estimated from model token rates). Subscription CLIs and local LLMs are $0.00.", "Calculado automaticamente para workers de API (exato quando informado pelo OpenRouter, ou estimado pelo preço do modelo). CLIs com assinatura e LLMs locais custam $0.00.")}</div>
        </div>
        <div class="item-actions">
          <span class="cost-pill mono">${tr("24h:", "24h:")} ${formatUsd(spend.today_usd)}</span>
          <span class="cost-pill mono">${tr("Total:", "Total:")} ${formatUsd(spend.total_usd)}</span>
        </div>
      </div>
    </div>`;
    return `${section(tr("Key Vault", "Cofre de Chaves"), protectedVault ? tr("Password-encrypted (AES-256-GCM). Unlock lasts for this session.", "Criptografado com senha (AES-256-GCM). O desbloqueio vale para esta sessão.") : tr("Stored only on this machine. Without a password, anyone with OS account access can read them.", "Salvas só neste computador. Sem senha de criptografia, quem acessa sua conta do sistema consegue lê-las."))}
      ${spendCard}
      ${vaultNotice}
      ${rawKeyBanner()}
      ${vaultControls}
      ${lockedVault ? "" : `<form class="modal-card" data-form="secret">
        <div class="row-2">
          ${field(tr("Name", "Nome"), `<input name="name" class="mono" list="key-names" placeholder="OPENAI_API_KEY" autocomplete="off" spellcheck="false" />`)}
          ${field(tr("Key", "Chave"), `<input name="value" type="password" class="mono" placeholder="${tr("paste here", "cole aqui")}" autocomplete="new-password" />`)}
        </div>${keyDatalist(secrets)}
        <div class="btn-row"><button class="btn btn-primary sm" type="submit">${tr("Save", "Salvar")}</button></div>
      </form>`}
      ${secrets.map((s) => {
        const test = testResults.get(`key:${s.name}`);
        const src = getSourceBadge(s.source);
        return `<div class="item-row"><div class="item-main"><div><span class="mono strong">${esc(s.name)}</span> <span class="badge ${src[0]}">${src[1]}</span></div>
          <div class="muted-xs mono">${esc([s.masked || (lockedVault && s.source !== "missing" ? tr("encrypted — locked", "cifrada — bloqueada") : ""), s.used_by.join(", ")].filter(Boolean).join(" · "))}</div>
          ${test ? `<div class="muted-xs ${test.valid ? "good" : "bad"}">${esc(test.message)}</div>` : ""}</div>
          <div class="item-actions">${s.source === "missing" ? "" : btn("test-key", tr("Test", "Testar"), { name: s.name })}
          ${btn("copy-name", tr("Copy name", "Copiar nome"), { name: s.name })}
          ${s.source === "vault" ? btn("delete-key", tr("Remove", "Remover"), { name: s.name, confirm: tr("Confirm?", "Confirmar?") }, "btn btn-danger sm") : ""}</div></div>`;
      }).join("") || empty(tr("No saved keys. Subscription CLIs (Codex, Claude) don't need API keys.", "Nenhuma chave salva. CLIs com assinatura (Codex, Claude) não precisam de chave."))}
      <div class="muted-xs mono">${esc(path)}</div>`;
  },

  async clis() {
    if (!clis) clis = await api("/api/detect-clis");
    return `${section(tr("Installed CLIs", "CLIs instalados"), tr("They use your existing login for each tool.", "Usam o login que você já tem em cada um."), btn("rescan", tr("Scan again", "Procurar de novo")))}
      ${clis.clis.map((c) => {
        const test = c.worker_id && testResults.get(`worker:${c.worker_id}`);
        return `<div class="item-row"><div class="item-main"><div><span class="strong">${esc(c.label)}</span> ${c.active ? `<span class="badge ok">${tr("active as", "ativo como")} ${esc(c.worker_id)}</span>` : ""}${c.verified ? "" : `<span class="badge warn" title="${tr("Arguments follow documentation, but have not been tested on a live install", "Os argumentos seguem a documentação, mas não foram testados em uma instalação real")}">${tr("unverified", "não verificado")}</span>`}</div>
          <div class="muted-xs mono">${esc(c.version || tr("unknown version", "versão desconhecida"))}</div><div class="muted-xs mono clip" title="${esc([c.path, ...c.alternatives].join("\n"))}">${esc(c.path)}</div>
          ${testLine(test)}</div>
          <div class="item-actions">${c.active ? btn("test-worker", tr("Test", "Testar"), { id: c.worker_id }) : btn("activate-cli", tr("Enable as Worker", "Ativar como Worker"), { id: c.id }, "btn btn-primary sm")}</div></div>`;
      }).join("") || empty(tr("No coding agent CLI found on this machine.", "Nenhum CLI de agente encontrado neste computador."))}
      ${clis.missing.length ? `<div class="muted-xs">${tr("Not installed:", "Não instalados:")} ${esc(clis.missing.map((c) => c.label).join(", "))}</div>` : ""}`;
  },

  async workers() {
    const chain = (manifest().routing || {}).default_chain || [];
    const list = Object.entries(workers());
    const roles = getRoles();
    return `${section("Workers", tr("Who executes tasks: a CLI, an API, or a local model.", "Quem executa as tarefas: um CLI, uma API ou um modelo local."), btn("edit-worker", tr("+ New worker", "+ Novo worker"), {}, "btn btn-primary sm"))}
      ${list.map(([id, w]) => {
        const pos = chain.indexOf(id);
        const target = w.type === "cli-bridge" ? `${w.command || w.preset}${w.model ? ` · ${w.model}` : ""}` : `${w.model || tr("no model", "sem modelo")} @ ${w.router || w.base_url || "?"}`;
        return `<div class="item-row ${w.enabled === false ? "off" : ""}"><label class="switch" title="${tr("Enable or disable", "Ativar ou desativar")}"><input type="checkbox" data-change="toggle-worker" data-id="${esc(id)}" ${w.enabled === false ? "" : "checked"} aria-label="${tr("Enable", "Ativar")} ${esc(id)}" /><i></i></label>
          <div class="item-main"><div><span class="mono strong">${esc(id)}</span> ${pos >= 0 ? `<span class="badge">${tr(`#${pos + 1} in chain`, `${pos + 1}º na cadeia`)}</span>` : ""}${w.role ? `<span class="badge">${esc((roles.find((r) => r[0] === w.role) || [0, w.role])[1])}</span>` : ""}${w.use_local_proxy ? `<span class="badge">${tr("local proxy", "proxy local")}</span>` : ""}</div>
          <div class="muted-xs mono clip">${esc(target)}</div>${testLine(testResults.get(`worker:${id}`))}</div>
          <div class="item-actions">${btn("test-worker", tr("Test", "Testar"), { id })}${btn("edit-worker", tr("Edit", "Editar"), { id })}${btn("edit-worker", tr("Duplicate", "Duplicar"), { id, copy: "1" })}${btn("delete-worker", tr("Remove", "Remover"), { id, confirm: tr("Confirm?", "Confirmar?") }, "btn btn-danger sm")}</div></div>`;
      }).join("") || empty(`${tr("No workers.", "Nenhum worker.")} ${btn("settings-tab", tr("Enable an installed CLI", "Ativar um CLI instalado"), { tab: "clis" }, "link-btn")}`)}
      <div class="muted-xs">${tr('"Test" sends a minimal read-only prompt; it may consume a tiny amount of quota.', '"Testar" faz um pedido real e mínimo em modo somente leitura; pode consumir um pouco da sua cota.')}</div>`;
  },

  async routers() {
    const probed = (state.status && state.status.probed_routers) || {};
    return `${section(tr("API Routers", "Routers de API"), tr("OpenAI or Anthropic-compatible endpoints. Discovering models spends zero tokens.", "Endereços compatíveis com OpenAI ou Anthropic. Descobrir modelos não gasta tokens."),
      `${btn("probe-all", tr("Discover all", "Descobrir todos"))}${btn("edit-router", tr("+ New router", "+ Novo router"), {}, "btn btn-primary sm")}`)}
      ${rawKeyBanner()}
      ${localLlmBlock()}
      ${Object.entries(routers()).map(([id, r]) => {
        const p = probed[id];
        const models = (p && p.models) || r.manual_models || [];
        return `<div class="modal-card"><div class="item-row flat"><div class="item-main"><div><span class="mono strong">${esc(id)}</span> ${p ? (p.error ? `<span class="badge bad">${tr("no response", "sem resposta")}</span>` : `<span class="badge ok">${tr(`${models.length} models`, `${models.length} modelos`)}</span>`) : `<span class="badge">${tr("not probed", "não sondado")}</span>`}</div>
          <div class="muted-xs mono clip">${esc(r.base_url)} · ${esc(r.api_key_env || tr("no key", "sem chave"))}</div>${p && p.error ? `<div class="muted-xs bad">${esc(p.error)}</div>` : ""}</div>
          <div class="item-actions">${btn("probe-router", tr("Discover", "Descobrir"), { id })}${btn("edit-router", tr("Edit", "Editar"), { id })}${btn("delete-router", tr("Remove", "Remover"), { id, confirm: tr("Confirm?", "Confirmar?") }, "btn btn-danger sm")}</div></div>
          ${models.length ? `<details><summary class="muted-xs">${tr("View models", "Ver modelos")}</summary><input class="mini-input mono" data-filter="models-${esc(id)}" placeholder="${tr("Search model…", "Buscar modelo…")}" aria-label="${tr("Search model", "Buscar modelo")}" />
            <div class="mini-list" id="models-${esc(id)}">${models.map((m) => `<button class="file-row mono" data-act="worker-from-model" data-router="${esc(id)}" data-model="${esc(m)}" title="${tr("Create worker with this model", "Criar worker com este modelo")}">${esc(m)}</button>`).join("")}</div></details>` : ""}</div>`;
      }).join("") || empty(tr("No routers yet. Add OpenRouter, OpenAI, Groq, Ollama, or any compatible endpoint.", "Nenhum router. Adicione OpenRouter, OpenAI, Groq, Ollama ou outro endereço compatível."))}`;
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
    return `${section(tr("Who does what", "Quem faz o quê"), tr("Talk to a single app. Anything outside its role delegates to the specialist you pick and returns in the same conversation.", "Fale com um app só. O que não é com ele vai para o app que você escolher, e o resultado volta na mesma conversa."))}
      <div class="modal-card">
        <div class="row-2">${field(tr("Lead agent you chat with", "Quem conversa com você"), `<select data-change="routing-role" data-role="lead_worker">${workerOptions(lead, tr("Auto (picks by task type)", "Automático (escolhe pelo tipo da tarefa)"))}</select>`, lead ? tr("Receives all prompts and delegates the roles below.", "Recebe todos os pedidos e repassa as tarefas dos papéis abaixo.") : tr("Pick an app to receive everything and delegate the roles below.", "Escolha um app para ele receber tudo e repassar as tarefas dos papéis abaixo."))}
        ${field(tr("Images", "Imagens"), imageMakerSelect(), tr("Applies to whichever app you chat with.", "Vale para qualquer app com que você conversar."))}</div>
        <div class="row-2">${[["code_worker", tr("Code", "Código")], ["architect_worker", tr("Architecture / Debug", "Arquitetura / Debug")], ["mechanical_worker", tr("Mechanical tasks", "Tarefas mecânicas")], ["reviewer_worker", tr("Diff reviewer", "Revisor de diff")]]
          .map(([k, label]) => field(label, `<select data-change="routing-role" data-role="${k}">${workerOptions(r[k], lead ? tr(`${lead} itself`, `O próprio ${lead}`) : k === "reviewer_worker" ? tr("None", "Nenhum") : undefined)}</select>`)).join("")}</div>
        ${lead ? "" : check("smart_routing", tr("Pick worker automatically by task type", "Escolher o worker pelo tipo da tarefa"), r.smart_routing !== false, 'data-change="routing-flag"')}
      </div>
      ${section(tr("Auto-Failover Chain", "Cadeia de Auto-Failover"), tr("If a worker fails or hits quota limits, the next one continues right where it stopped.", "Se um worker falhar ou ficar sem cota, o próximo continua de onde ele parou."))}
      <div class="modal-card">${chain.map((id, i) => `<div class="chain-row"><span class="muted-xs mono">${i + 1}</span><span class="mono strong">${esc(id)}</span>${workers()[id] ? (workers()[id].enabled === false ? `<span class="badge">${tr("disabled", "desativado")}</span>` : "") : `<span class="badge bad">${tr("missing", "não existe")}</span>`}
        <span class="item-actions"><button class="icon-btn" data-act="chain-move" data-i="${i}" data-d="-1" ${i ? "" : "disabled"} title="${tr("Move up", "Subir")}" aria-label="${tr("Move up", "Subir")} ${esc(id)}">↑</button>
        <button class="icon-btn" data-act="chain-move" data-i="${i}" data-d="1" ${i < chain.length - 1 ? "" : "disabled"} title="${tr("Move down", "Descer")}" aria-label="${tr("Move down", "Descer")} ${esc(id)}">↓</button>
        <button class="icon-btn" data-act="chain-remove" data-i="${i}" title="${tr("Remove from chain", "Tirar da cadeia")}" aria-label="${tr("Remove", "Tirar")} ${esc(id)}">✕</button></span></div>`).join("") || empty(tr("Empty chain: all enabled workers are used alphabetically.", "Cadeia vazia: todos os workers ativos são usados, em ordem alfabética."))}
        ${rest.length ? `<select class="mini-input" data-change="chain-add" aria-label="${tr("Add to chain", "Adicionar à cadeia")}">${options([["", tr("+ Add existing worker to chain", "+ Adicionar worker existente à cadeia")], ...rest.map((w) => [w, w])])}</select>` : ""}
        ${llms.length ? `<div class="group-label">${tr("Local LLM (free, runs on your machine)", "LLM local (sem custo, roda na sua máquina)")}</div>${llms.map((srv) => `<div class="chain-row"><span class="mono strong">${esc(srv.label)}</span><select class="mini-input" data-llm-model="${esc(srv.kind)}" aria-label="${tr("Model", "Modelo")}">${srv.models.map((m) => `<option value="${esc(m)}">${esc(m)}</option>`).join("")}</select><button class="btn btn-ghost sm" data-act="add-local-llm" data-kind="${esc(srv.kind)}" data-url="${esc(srv.base_url)}">${tr("Add to failover", "Adicionar ao failover")}</button></div>`).join("")}` : ""}
        ${apiModels.length ? `<div class="group-label">${tr("API key model (uses router key)", "Modelo via API key (pago, usa a chave do router)")}</div><div class="mini-list">${apiModels.slice(0, 24).map(([v, label]) => `<button class="file-row mono" data-act="add-model-to-chain" data-pick="${encodeURIComponent(v)}" title="${tr("Create worker and add to failover", "Criar worker e adicionar ao failover")}">+ ${esc(label)}</button>`).join("")}</div>` : ""}
        ${check("include_git_diff", tr("Attach current git diff when handing off to the next worker", "Enviar o git diff atual ao próximo worker"), f.include_git_diff !== false, 'data-change="routing-flag"')}
        <label class="inline-field">${tr("Extra retries per API worker", "Tentativas extras por worker de API")} <input type="number" min="0" max="10" value="${f.max_retries ?? 1}" data-change="routing-retries" /></label>
        <label class="inline-field">${tr("Session API budget guardrail (USD, 0 = unlimited)", "Teto de gasto por sessão (USD, 0 = ilimitado)")} <input type="number" min="0" max="500" step="0.25" value="${r.max_session_usd ?? 0}" data-change="routing-budget" /></label>
      </div>`;
  },

  async swarm() {
    const s = manifest().swarm || {};
    return `${section("Universal Swarm", tr("Multiple workers in parallel, each in an isolated copy of the project.", "Vários workers em paralelo, cada um em uma cópia isolada do projeto."))}
      <form class="modal-card" data-form="swarm-config" data-autosave>
        <div class="row-2">${field(tr("Orchestrator", "Orquestrador"), `<select name="orchestrator">${workerOptions(s.orchestrator, tr("First in pool", "Primeiro do pool"))}</select>`, tr("Splits the goal into subtasks.", "Divide o objetivo em subtarefas."))}
        ${field(tr("Isolation", "Isolamento"), `<select name="isolation">${options([["git-worktree", "Git worktree"], ["subdir", tr("Folder copy", "Cópia da pasta")]], s.isolation)}</select>`, tr("Without a committed Git repo, folder copy is used.", "Sem um repositório Git com commits, a cópia é usada."))}</div>
        <fieldset class="pool"><legend>${tr("Worker pool", "Pool de workers")}</legend>${Object.keys(workers()).map((id) => check(`pool:${id}`, id, (s.workers || []).includes(id))).join("") || empty(tr("No workers.", "Nenhum worker."))}</fieldset>
        <label class="inline-field">${tr("Max concurrent lanes", "Execuções simultâneas")} <input name="max_parallel" type="number" min="1" max="64" value="${s.max_parallel || 4}" /></label>
        <div class="muted-xs">${tr("Running more than 3 or 4 at once can slow down your machine and burn many tokens.", "Acima de 3 ou 4 ao mesmo tempo pode causar travamentos e consumir muitos tokens.")}</div>
        ${check("review_diffs", tr("Diff reviewer must approve each lane before merging", "O revisor de diff precisa aprovar cada lane antes da mesclagem"), s.review_diffs !== false)}
        <div class="row-2">
          ${field(tr("Merge Gate command (optional)", "Comando de Merge Gate (opcional)"), `<input name="merge_gate_command" class="mono" value="${esc(s.merge_gate_command || "")}" placeholder="cargo test --quiet" />`, tr("Runs inside each lane before git merge; failing lanes stay off main.", "Roda em cada lane antes do git merge; lanes que falham ficam fora da main."))}
          ${field(tr("Lane base port (PORT / SWEAT_LANE_PORT)", "Porta base das lanes (PORT / SWEAT_LANE_PORT)"), `<input name="lane_base_port" type="number" min="1024" max="60000" value="${s.lane_base_port || 3100}" />`, tr("Each lane receives base + lane index so parallel dev servers never collide.", "Cada lane recebe base + índice para servidores locais não colidirem."))}
        </div>
      </form>`;
  },

  async images() {
    const [{ targets }, { secrets }] = await Promise.all([api("/api/mcp-image"), api("/api/secrets")]);
    const secretMap = new Map((secrets || []).map((s) => [s.name, s]));
    const def = (manifest().image_workers || {}).default;
    const list = Object.entries(imageWorkers());
    const providers = getImageProviders();
    const keyStatusBadge = (w) => {
      if (w.provider === "agent" || w.provider === "automatic1111" || w.provider === "comfyui" || w.type === "cli-bridge") return "";
      if (!w.api_key_env) return `<span class="badge warn">${tr("no key", "sem chave")}</span>`;
      const s = secretMap.get(w.api_key_env);
      if (s && s.source !== "missing") return `<span class="badge ok">${tr("key ready", "chave pronta")}</span>`;
      return `<span class="badge bad">${tr("key missing", "falta chave")}</span>`;
    };
    return `${section(tr("Image providers", "Provedores de imagem"), tr("Use your own API key (Gemini, OpenAI, xAI Grok, OpenRouter, fal.ai, Stability) or an installed agent with built-in image generation.", "Use sua própria chave de API (Gemini, OpenAI, xAI Grok, OpenRouter, fal.ai, Stability) ou um app instalado com gerador de imagens."), btn("edit-image", tr("+ New provider", "+ Novo provedor"), {}, "btn btn-primary sm"))}
      ${list.map(([id, w]) => `<div class="item-row ${w.enabled === false ? "off" : ""}"><label class="switch"><input type="checkbox" data-change="toggle-image" data-id="${esc(id)}" ${w.enabled === false ? "" : "checked"} aria-label="${tr("Enable", "Ativar")} ${esc(id)}" /><i></i></label>
        <div class="item-main"><div><span class="mono strong">${esc(id)}</span> ${id === def ? `<span class="badge ok">${tr("default", "padrão")}</span>` : ""}${keyStatusBadge(w)}</div>
        <div class="muted-xs mono clip">${esc((providers[w.provider] || { label: w.provider || w.type }).label)} · ${esc(w.provider === "agent" ? `${w.agent} · ${tr("uses app login", "usa o login do app")}` : `${w.model || w.command || ""} · ${w.api_key_env || tr("no key", "sem chave")}`)}</div></div>
        <div class="item-actions">${id === def ? "" : btn("image-default", tr("Set default", "Tornar padrão"), { id })}${btn("edit-image", tr("Edit / Key", "Editar / Chave"), { id })}${btn("delete-image", tr("Remove", "Remover"), { id, confirm: tr("Confirm?", "Confirmar?") }, "btn btn-danger sm")}</div></div>`).join("") || empty(`${tr("No providers.", "Nenhum provedor.")} ${btn("image-presets", tr("Add Gemini, OpenAI, and fal.ai", "Adicionar Gemini, OpenAI e fal.ai"), {}, "link-btn")}`)}
      ${section(tr("Generate images from other agents", "Gerar imagens a partir de outros agentes"), tr("Installs the generate_image tool (sweat-image MCP) into each CLI's config (Codex, Claude Code, OpenCode, Gemini CLI, Cursor, Qwen Code).", "Instala a ferramenta generate_image (MCP sweat-image) na configuração de cada CLI (Codex, Claude Code, OpenCode, Gemini CLI, Cursor, Qwen Code)."))}
      ${targets.map((t) => `<div class="modal-card"><div class="item-row flat"><div class="item-main"><span class="strong">${esc(t.label)}</span> ${t.installed ? `<span class="badge ok">${tr("installed", "instalado")}</span>` : ""}${t.available ? "" : `<span class="badge">${tr("CLI not found", "CLI não encontrado")}</span>`}</div>
        <div class="item-actions">${t.installed ? btn("mcp-install", tr("Remove", "Remover"), { id: t.id, remove: "1", confirm: tr("Confirm?", "Confirmar?") }, "btn btn-danger sm") : t.available ? btn("mcp-install", tr("Install", "Instalar"), { id: t.id }, "btn btn-primary sm") : ""}</div></div>
        <details><summary class="muted-xs">${tr("Install manually", "Instalar manualmente")}</summary><pre class="diff-viewer mono">${esc(t.snippet)}</pre></details></div>`).join("")}`;
  },

  async permissions() {
    const p = manifest().permissions || { default: "ask", sandbox_mode: "off", rules: [] };
    const [{ approvals }, sb] = await Promise.all([
      api("/api/approvals"),
      api("/api/sandbox/status").catch(() => ({ mode: p.sandbox_mode || "off", capabilities: { backend: "workspace-guard", detail: "" } })),
    ]);
    const caps = sb.capabilities || {};
    const effects = [["allow", tr("allow", "permitir")], ["ask", tr("ask", "perguntar")], ["deny", tr("deny", "bloquear")]];
    const sbModes = [
      ["off", tr("Off (Hardline Safety Floor + Secret Scrubbing)", "Desligado (Piso de Segurança + Limpeza de Segredos)")],
      ["workspace", tr("Workspace (OS read-only host + writable project)", "Workspace (SO somente leitura + escrita só no projeto)")],
      ["strict", tr("Strict (Workspace + block network where OS supports)", "Estrito (Workspace + bloqueia rede onde o SO suporta)")],
    ];
    return `${section(tr("Permissions & OS Sandbox", "Permissões & Sandbox do SO"), tr('The last matching rule wins. In Turbo mode, "ask" becomes "allow"; "deny" and the Hardline Safety Floor always apply.', 'A última regra que combina vence. No modo Turbo, “perguntar” vira “permitir”; “bloquear” e o Piso de Segurança sempre valem.'))}
      <form class="modal-card" data-form="permissions">
        <div class="row-2">
          ${field(tr("When no rule matches", "Quando nenhuma regra combina"), `<select name="default">${options(effects, p.default)}</select>`)}
          ${field(tr("OS Shell Sandbox", "Sandbox de Shell do SO"), `<select name="sandbox_mode">${options(sbModes, p.sandbox_mode || "off")}</select>`, `${esc(caps.backend || "workspace-guard")}: ${esc(caps.detail || "")}`)}
        </div>
        <div id="perm-rules">${p.rules.map(ruleRow).join("")}</div>
        <div class="btn-row">${btn("rule-add", tr("+ Rule", "+ Regra"))}<button class="btn btn-primary sm" type="submit">${tr("Save rules", "Salvar regras")}</button></div>
        <span class="field-hint">${tr("Actions: read, edit, write, shell, grep, glob, mcp, cli_worker (resource = worker id), generate_image, external_directory. Use * as wildcard.", "Ações: read, edit, write, shell, grep, glob, mcp, cli_worker (recurso = id do worker), generate_image, external_directory. Use * como curinga.")}</span>
      </form>
      ${section(tr('Approved with "Allow always"', 'Aprovadas com “Permitir sempre”'), "")}
      ${approvals.map((a) => `<div class="item-row"><div class="item-main mono clip"><span class="badge ${a.effect === "allow" ? "ok" : "bad"}">${a.effect === "allow" ? tr("allow", "permitir") : tr("deny", "bloquear")}</span> ${esc(a.action)} · ${esc(a.resource)}</div><div class="item-actions">${btn("approval-remove", tr("Remove", "Remover"), { action: a.action, resource: a.resource })}</div></div>`).join("") || empty(tr("None yet.", "Nenhuma ainda."))}`;
  },

  async hub() {
    const { items } = await api("/api/hub");
    const kinds = [["skill", "Skills"], ["instruction", tr("Instructions", "Instruções")], ["mcp", "MCPs"]];
    const skills = items.filter((i) => i.kind === "skill");
    const skillsEnabled = skills.filter((i) => i.enabled).length;
    const allEnabled = items.filter((i) => i.enabled).length;
    const targetBadge = (i) => {
      const t = Array.isArray(i.targets) ? i.targets : [];
      if (!t.length) return `<span class="badge">${tr("all agents", "todos os agentes")}</span>`;
      if (i.applies_to_harness === false) return `<span class="badge warn" title="${tr("Scoped only to:", "Configurado só para:")} ${esc(t.join(", "))}">${tr("other agents", "outros agentes")} (${esc(t.join(", "))})</span>`;
      return `<span class="badge ok">${esc(t.join(" · "))}</span>`;
    };
    return `${section("Sweat Hub", tr("Skills, instructions, and MCPs synced from Sweat Hub (~/.sweat/global.yaml and sweat.yaml). Relevant items are injected into context automatically.", "Skills, instruções e MCPs sincronizados do Sweat Hub (~/.sweat/global.yaml e sweat.yaml). Itens relevantes são injetados automaticamente no contexto."), btn("reload-config", tr("Reload from Hub", "Recarregar do Hub")))}
      <div class="hub-bulk-bar">
        <div class="hub-bulk-left">
          ${skills.length ? `
            <button type="button" class="btn btn-primary sm" data-act="hub-toggle-all" data-kind="skill" data-enabled="1" ${skillsEnabled === skills.length ? "disabled" : ""}>${tr("Enable all skills", "Ativar todas as skills")} (${skills.length})</button>
            <button type="button" class="btn btn-ghost sm" data-act="hub-toggle-all" data-kind="skill" data-enabled="0" data-confirm="${tr("Disable all skills?", "Desativar todas?")}" ${skillsEnabled === 0 ? "disabled" : ""}>${tr("Disable all skills", "Desativar skills")}</button>
          ` : ""}
          ${items.length > skills.length ? `
            <button type="button" class="btn btn-secondary sm" data-act="hub-toggle-all" data-kind="all" data-enabled="1" ${allEnabled === items.length ? "disabled" : ""}>${tr("Enable everything", "Ativar tudo")}</button>
            <button type="button" class="btn btn-ghost sm" data-act="hub-toggle-all" data-kind="all" data-enabled="0" data-confirm="${tr("Disable everything?", "Desativar tudo?")}" ${allEnabled === 0 ? "disabled" : ""}>${tr("Disable everything", "Desativar tudo")}</button>
          ` : ""}
        </div>
        <div class="hub-status-filter" role="group" aria-label="${tr("Filter by status", "Filtrar por status")}">
          <button type="button" class="btn btn-ghost sm ${hubStatusFilter === "all" ? "is-active" : ""}" data-act="hub-status-filter" data-status="all">${tr("All", "Todos")}</button>
          <button type="button" class="btn btn-ghost sm ${hubStatusFilter === "active" ? "is-active" : ""}" data-act="hub-status-filter" data-status="active">${tr("Active", "Ativos")}</button>
          <button type="button" class="btn btn-ghost sm ${hubStatusFilter === "inactive" ? "is-active" : ""}" data-act="hub-status-filter" data-status="inactive">${tr("Inactive", "Inativos")}</button>
        </div>
      </div>
      <input class="mini-input" data-filter="hub-list" placeholder="${tr("Search by name, tag, or description…", "Buscar por nome, tag ou descrição…")}" aria-label="${tr("Search Hub", "Buscar no Hub")}" />
      <div id="hub-list">${kinds.map(([k, label]) => {
        const rawList = items.filter((i) => i.kind === k);
        const list = rawList.filter((i) =>
          hubStatusFilter === "active" ? i.enabled : hubStatusFilter === "inactive" ? !i.enabled : true
        );
        const activeCount = rawList.filter((i) => i.enabled && i.applies_to_harness !== false).length;
        const enabledRaw = rawList.filter((i) => i.enabled).length;
        return `<details class="hub-group" ${list.length && list.length < 60 ? "open" : ""}><summary class="hub-group-summary">
          <span><strong>${label}</strong> <span class="badge">${tr(`${activeCount} of ${rawList.length} active in Harness`, `${activeCount} de ${rawList.length} ativos no Harness`)}</span></span>
          ${rawList.length ? `<span class="hub-group-actions">
            <button type="button" class="link-btn" data-act="hub-toggle-all" data-kind="${k}" data-enabled="1" ${enabledRaw === rawList.length ? "disabled" : ""}>${tr("Enable all", "Ativar todos")}</button>
            <button type="button" class="link-btn" data-act="hub-toggle-all" data-kind="${k}" data-enabled="0" ${enabledRaw === 0 ? "disabled" : ""}>${tr("Disable all", "Desativar todos")}</button>
          </span>` : ""}
        </summary>
          ${list.map((i) => `<div class="item-row ${i.enabled && i.applies_to_harness !== false ? "" : "off"}" data-filterable><label class="switch"><input type="checkbox" data-change="hub-toggle" data-kind="${k}" data-id="${esc(i.id)}" ${i.enabled ? "checked" : ""} aria-label="${tr("Enable", "Ativar")} ${esc(i.id)}" /><i></i></label>
            <div class="item-main"><div><span class="mono strong">${esc(i.id)}</span> ${targetBadge(i)}${k !== "mcp" && i.has_content === false ? `<span class="badge warn">${tr("no local file", "sem arquivo local")}</span>` : ""}</div><div class="muted-xs clip" title="${esc(i.description || "")}">${esc(i.description || i.command || i.url || i.source || "")}</div></div>
            <div class="item-actions">${k === "mcp" ? btn("hub-mcp-tools", tr("Tools", "Tools"), { id: i.id }) : ""}${btn("hub-preview", tr("View", "Ver"), { kind: k, id: i.id })}</div></div>`).join("") || empty(rawList.length ? tr("No items match this status filter.", "Nenhum item neste filtro de status.") : tr("No items yet. Install from Sweat Hub.", "Nenhum item. Instale pelo Sweat Hub."))}</details>`;
      }).join("")}</div>`;
  },

  async hooks() {
    const { hooks, presets } = await api("/api/config/hooks");
    const list = hooks || [];
    const presetList = presets || [];
    return `${section(
      tr("Lifecycle Hooks", "Lifecycle Hooks"),
      tr(
        "Run shell commands automatically on PreToolUse, PostEdit, PostToolUse, or Stop. Exit 0 is silent; exit 2 blocks PreToolUse or sends feedback back to the agent so it self-corrects.",
        "Execute comandos automaticamente em PreToolUse, PostEdit, PostToolUse ou Stop. Código 0 é silencioso; código 2 bloqueia PreToolUse ou injeta erro de volta para a IA se autocorrigir."
      )
    )}
      <div class="modal-card">
        <div class="group-label">${tr("Configured hooks", "Hooks configurados")} (${list.length})</div>
        ${list.map((h) => `<div class="item-row ${h.enabled ? "" : "off"}">
          <label class="switch"><input type="checkbox" data-change="hook-toggle" data-id="${esc(h.id)}" ${h.enabled ? "checked" : ""} aria-label="${tr("Enable hook", "Ativar hook")}" /><i></i></label>
          <div class="item-main">
            <div><span class="mono strong">${esc(h.id)}</span> <span class="badge">${esc(h.event)}</span> <span class="badge mono">${esc(h.matcher || "*")}</span></div>
            <div class="muted-xs mono clip" title="${esc(h.command)}">${esc(h.command)}</div>
            ${testResults.get(`hook:${h.id}`) ? `<div class="muted-xs ${testResults.get(`hook:${h.id}`).ok ? "good" : "bad"}">${esc(testResults.get(`hook:${h.id}`).summary)}</div>` : ""}
          </div>
          <div class="item-actions">
            ${btn("hook-test", tr("Test", "Testar"), { id: h.id })}
            ${btn("hook-delete", tr("Remove", "Remover"), { id: h.id, confirm: tr("Remove?", "Remover?") })}
          </div>
        </div>`).join("") || empty(tr("No hooks configured yet. Add a preset below or create your own.", "Nenhum hook configurado ainda. Adicione um preset abaixo ou crie o seu."))}
      </div>
      <div class="modal-card">
        <div class="group-label">${tr("1-Click Presets", "Presets em 1 Clique")}</div>
        ${presetList.map((p) => {
          const exists = list.some((h) => h.id === p.id);
          return `<div class="item-row">
            <div class="item-main">
              <div><span class="mono strong">${esc(p.id)}</span> <span class="badge">${esc(p.event)}</span> <span class="badge mono">${esc(p.matcher)}</span></div>
              <div class="muted-xs">${esc(p.description || "")}</div>
              <div class="muted-xs mono clip">${esc(p.command)}</div>
            </div>
            <div class="item-actions">${exists ? `<span class="badge ok">${tr("added", "adicionado")}</span>` : btn("hook-add-preset", tr("Add", "Adicionar"), { id: p.id, event: p.event, matcher: p.matcher, command: p.command })}</div>
          </div>`;
        }).join("")}
      </div>
      <form class="modal-card" data-form="hook-add">
        <div class="group-label">${tr("Add Custom Hook", "Adicionar Hook Personalizado")}</div>
        <div class="row-2">
          ${field("ID", `<input name="id" class="mono" required placeholder="lint-on-edit" />`)}
          ${field(tr("Event", "Evento"), `<select name="event">${options([["PostEdit", "PostEdit (after file edit)"], ["PreToolUse", "PreToolUse (before tool, exit 2 blocks)"], ["PostToolUse", "PostToolUse (after any tool)"], ["Stop", "Stop (before finishing turn)"]], "PostEdit")}</select>`)}
        </div>
        <div class="row-2">
          ${field(tr("Matcher (tool or file glob)", "Matcher (tool ou glob de arquivo)"), `<input name="matcher" class="mono" value="*" placeholder="*.rs, *.ts*, shell, *" />`)}
          ${field(tr("Timeout (ms)", "Timeout (ms)"), `<input name="timeout_ms" type="number" min="1000" max="180000" value="30000" />`)}
        </div>
        ${field(tr("Shell command", "Comando shell"), `<input name="command" class="mono" required placeholder="cargo check --quiet" />`)}
        <div class="btn-row"><button type="submit" class="btn btn-primary sm">${tr("Save Hook", "Salvar Hook")}</button></div>
      </form>`;
  },

  async system() {
    const st = state.status;
    const row = (label, value) => `<div class="kv"><span>${label}</span><span class="mono">${esc(value)}</span></div>`;
    return `${section(`Sweat Harness ${esc(st.version)}`, "")}
      <div class="modal-card">
        <div class="item-row flat">
          <div class="item-main">
            <div class="strong">${tr("Interface language", "Idioma da interface")}</div>
            <div class="muted-xs">${tr("Switch Studio UI between English and Português (BR) immediately.", "Alterne a interface do Studio entre English e Português (BR) na hora.")}</div>
          </div>
          <div class="item-actions">${langSwitchHtml(false)}</div>
        </div>
      </div>
      <div class="modal-card">${row(tr("Project", "Projeto"), st.workdir)}${row(tr("Active config", "Configuração em uso"), st.manifest_path)}${row(tr("Scope", "Vale para"), st.manifest_scope === "project" ? tr("this project (inherits global)", "este projeto (herda a global)") : tr("all projects", "todos os projetos"))}
        ${row("OpenAI Proxy", `${st.bind_url}/v1`)}${row("Anthropic Proxy", st.bind_url)}${row(tr("Vault", "Cofre"), st.vault_path)}</div>
      <div class="btn-row"><button type="button" class="btn btn-secondary" data-act="open-setup">${tr("Run Setup again", "Rodar o Setup novamente")}</button>${st.manifest_scope === "project" ? "" : btn("init-project", tr("Create sweat.yaml in this project", "Criar sweat.yaml neste projeto"))}${btn("reload-config", tr("Reload config", "Recarregar configuração"))}</div>
      ${section(tr("Updates", "Atualizações"), tr("Downloads the latest GitHub release, verifies SHA-256, and replaces the binary and UI.", "Baixa a última versão do GitHub, confere o SHA-256 e substitui o executável e a interface."))}
      <div class="modal-card">${updateBlock(st.version)}</div>`;
  },
};

const testLine = (t) =>
  t ? `<div class="muted-xs ${t.ok ? "good" : "bad"}">${t.ok ? `${tr("Responded in", "Respondeu em")} ${(t.elapsed_ms / 1000).toFixed(1)}s: ${esc(t.output.slice(0, 120))}` : esc(t.error || tr("no response", "sem resposta"))}</div>` : "";

const ruleRow = (r = { action: "", resource: "*", effect: "ask" }) => `<div class="rule-row">
  <input class="mini-input mono" data-k="action" value="${esc(r.action)}" placeholder="shell" aria-label="${tr("Action", "Ação")}" />
  <input class="mini-input mono" data-k="resource" value="${esc(r.resource)}" placeholder="git status*" aria-label="${tr("Resource", "Recurso")}" />
  <select class="mini-input" data-k="effect" aria-label="${tr("Effect", "Efeito")}">${options([["allow", tr("allow", "permitir")], ["ask", tr("ask", "perguntar")], ["deny", tr("deny", "bloquear")]], r.effect)}</select>
  <button type="button" class="icon-btn" data-act="rule-remove" title="${tr("Remove rule", "Remover regra")}" aria-label="${tr("Remove rule", "Remover regra")}">✕</button></div>`;

// ---- Editors (replace the pane until saved or cancelled) ----

const getEditorFoot = () => `<div class="btn-row"><button type="button" class="btn btn-ghost sm" data-act="settings-refresh">${tr("Cancel", "Cancelar")}</button><button class="btn btn-primary sm" type="submit">${tr("Save", "Salvar")}</button></div>`;

async function editWorker(id, copy, seed = {}) {
  if (!presets.length) presets = (await api("/api/presets")).presets;
  const { secrets } = await api("/api/secrets");
  const src = id ? workers()[id] : { type: "cli-bridge", preset: "codex", ...seed };
  let free = `${id}-copy`;
  for (let n = 2; copy && workers()[free]; n++) free = `${id}-copy-${n}`;
  const name = copy ? free : id || seed.suggested || "";
  const isEdit = id && !copy;
  const w = { ...src };
  delete w.suggested;
  const cur = w.type === "cli-bridge" ? w.preset || "custom" : "custom";
  showForm(`${section(isEdit ? `${tr("Edit", "Editar")} ${esc(id)}` : tr("New worker", "Novo worker"), "")}
    <form class="modal-card" data-form="worker" data-original="${isEdit ? esc(id) : ""}" data-copy="${copy ? esc(id) : ""}">
      <div class="row-2">${field(tr("Name", "Nome"), `<input name="id" class="mono" required value="${esc(name)}" placeholder="my-worker" />`)}
      ${field(tr("Type", "Tipo"), `<select name="type" data-change="worker-type">${options([["cli-bridge", tr("Installed CLI", "CLI instalado")], ["api", "API"], ["local", tr("Local model", "Modelo local")]], w.type)}</select>`)}</div>
      <div data-for="cli-bridge">
        <div class="row-2">${field("CLI", `<select name="preset" data-change="worker-preset">${options([...presets.map((p) => [p.id, p.label]), ["custom", tr("Other command", "Outro comando")]], cur)}</select>`)}
        ${field(tr("Command", "Comando"), `<input name="command" class="mono" value="${esc(w.command || (presets.find((p) => p.id === cur) || {}).command || "")}" placeholder="codex" />`, tr("Name in PATH or full path.", "Nome no PATH ou caminho completo."))}</div>
        <div class="row-2">${field(tr("Model (optional)", "Modelo (opcional)"), `<input name="cli_model" class="mono" value="${esc(w.type === "cli-bridge" ? w.model || "" : "")}" placeholder="${tr("CLI default", "padrão do CLI")}" />`)}
        ${field("Sandbox", `<select name="sandbox">${options([["", tr("Auto (follows Ask/Turbo)", "Automático (segue Ask/Turbo)")], ["read-only", tr("Read-only", "Somente leitura")], ["workspace-write", tr("Write inside project only", "Escrita só no projeto")], ["danger-full-access", tr("Full access (dangerous)", "Acesso total (perigoso)")]], w.sandbox === "auto" ? "" : w.sandbox)}</select>`)}</div>
        ${field(tr("Arguments (one per line)", "Argumentos (um por linha)"), `<textarea name="args" data-list="1" class="mono" rows="3" placeholder="${tr("empty = preset defaults", "vazio = argumentos do preset")}">${esc((w.args || []).join("\n"))}</textarea>`, tr("Supports {prompt} {workdir} {model}. Without {prompt}, text is piped via stdin.", "Aceita {prompt} {workdir} {model}. Sem {prompt}, o texto vai pela entrada padrão."))}
        ${check("use_local_proxy", tr("Use Harness local proxy instead of CLI login", "Usar o proxy local do Harness no lugar do login do CLI"), w.use_local_proxy)}
        <p class="field-hint" id="preset-note"></p>
      </div>
      <div data-for="api">
        <div class="row-2">${field("Router", `<select name="router" data-change="worker-router">${options([["", tr("None (direct URL)", "Nenhum (URL direta)")], ...Object.keys(routers()).map((r) => [r, r])], w.router)}</select>`)}
        ${field(tr("Model", "Modelo"), `<input name="model" class="mono" list="model-list" value="${esc(w.type === "cli-bridge" ? "" : w.model || "")}" placeholder="${tr("type to search or enter model name", "digite para buscar ou escreva o nome")}" autocomplete="off" />`)}</div>
        <datalist id="model-list"></datalist>
        <div class="row-2" data-direct>${field(tr("Base URL", "URL base"), `<input name="base_url" class="mono" value="${esc(w.base_url || "")}" placeholder="http://localhost:11434/v1" />`)}
        ${field(tr("Key name", "Nome da chave"), `<input name="api_key_env" class="mono" list="key-names" value="${esc(w.raw_key ? "" : w.api_key_env || "")}" placeholder="${w.raw_key ? esc(w.api_key_env) : tr("from Vault", "do Cofre")}" />`)}</div>${keyDatalist(secrets)}
        ${field(tr("Protocol", "Protocolo"), `<select name="protocol">${options([["", tr("Auto", "Automático")], ["openai", "OpenAI"], ["anthropic", "Anthropic"]], w.protocol)}</select>`)}
      </div>
      <div class="row-2">${field(tr("Role", "Papel"), `<select name="role">${options([["", tr("No specific role", "Sem papel definido")], ...getRoles()], w.role)}</select>`)}
      ${field(tr("Context window (tokens)", "Janela de contexto (tokens)"), `<input name="context_window" type="number" min="1000" step="1000" value="${w.context_window || ""}" placeholder="200000" />`)}</div>
      ${isEdit ? "" : check("add_to_chain", tr("Append to failover chain", "Adicionar ao fim da cadeia de failover"), true)}
      ${getEditorFoot()}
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
  await commit("/api/config/worker", payload, tr("Worker saved", "Worker salvo"));
}

async function editRouter(id) {
  const { secrets } = await api("/api/secrets");
  const r = id ? routers()[id] : { manual_models: [] };
  showForm(`${section(id ? `${tr("Edit", "Editar")} ${esc(id)}` : tr("New router", "Novo router"), "")}
    <form class="modal-card" data-form="router" data-original="${esc(id || "")}">
      ${id ? "" : field(tr("Preset", "Modelo pronto"), `<select data-change="router-preset">${options([["", tr("Custom endpoint", "Outro endereço")], ...Object.keys(ROUTER_PRESETS).map((k) => [k, k])])}</select>`)}
      ${field(tr("Name", "Nome"), `<input name="id" class="mono" required value="${esc(id || "")}" placeholder="openrouter" />`)}
      ${field(tr("Base URL", "URL base"), `<input name="base_url" class="mono" required value="${esc(r.base_url || "")}" placeholder="https://openrouter.ai/api/v1" />`)}
      <div class="row-2">${field(tr("Key name", "Nome da chave"), `<input name="api_key_env" class="mono" list="key-names" value="${esc(r.raw_key ? "" : r.api_key_env || "")}" placeholder="${r.raw_key ? esc(r.api_key_env) : tr("leave blank if none", "vazio se não usa chave")}" autocomplete="off" />`, tr("If you paste a raw key here, it moves to the Vault.", "Se você colar a chave aqui, ela vai para o Cofre."))}
      ${field(tr("Or save a new key", "Ou salve uma chave nova"), `<input name="new_key" type="password" class="mono" autocomplete="new-password" placeholder="${tr("optional", "opcional")}" />`)}</div>${keyDatalist(secrets)}
      ${field(tr("Manual models (one per line)", "Modelos adicionados à mão (um por linha)"), `<textarea name="manual_models" data-list="1" class="mono" rows="3">${esc((r.manual_models || []).join("\n"))}</textarea>`, tr("For endpoints that do not list models.", "Para endereços que não listam modelos."))}
      ${getEditorFoot()}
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
    delete f.api_key_env;
  }
  if (original) f.original_id = original;
  const { probe } = await commit("/api/config/router", f);
  toast(
    tr("Router saved", "Router salvo"),
    probe.error ? `${tr("No model list yet:", "Ainda sem lista de modelos:")} ${probe.error}` : tr(`${probe.models.length} model(s) discovered`, `${probe.models.length} modelo(s) descoberto(s)`),
    !probe.error
  );
}

async function editImage(id) {
  const { secrets } = await api("/api/secrets");
  const w = id ? imageWorkers()[id] : { provider: "gemini", api_key_env: "GEMINI_API_KEY", model: "gemini-2.5-flash-image" };
  const provider = w.type === "cli-bridge" ? "cli-bridge" : w.provider;
  const providers = getImageProviders();
  showForm(`${section(id ? `${tr("Edit", "Editar")} ${esc(id)}` : tr("New image provider", "Novo provedor de imagem"), "")}
    <form class="modal-card" data-form="image" data-original="${esc(id || "")}">
      <div class="row-2">${field(tr("Name", "Nome"), `<input name="id" class="mono" required value="${esc(id || "")}" placeholder="gemini-image" />`)}
      ${field(tr("Provider", "Provedor"), `<select name="provider" data-change="image-provider">${options(Object.entries(providers).map(([k, v]) => [k, v.label]), provider)}</select>`)}</div>
      ${field(tr("Model", "Modelo"), `<input name="model" class="mono" list="image-models" value="${esc(w.model || "")}" autocomplete="off" />`)}<datalist id="image-models"></datalist>
      <div data-agent>${field("App", `<select name="agent">${options([["", tr("Choose an app", "Escolha um app")], ...Object.entries(workers()).filter(([, x]) => x.type === "cli-bridge").map(([wid]) => [wid, drawingWorkers().includes(wid) ? `${wid} · ${tr("has image generator", "tem gerador de imagens")}` : wid])], w.agent || "")}</select>`, tr("Uses the app's own login without an API key. Supported: agy, Codex, Hermes, Gemini CLI, Grok CLI, Cursor, OpenCode, Qwen Code.", "Usa o login do próprio app, sem chave de API. Suportados: agy, Codex, Hermes, Gemini CLI, Grok CLI, Cursor, OpenCode e Qwen Code."))}</div>
      <div data-api>
        <div class="row-2">
          ${field(tr("API Key (paste here — saved to Vault)", "Chave de API (cole aqui — salva no Cofre)"), `<input name="api_key_value" type="password" class="mono" autocomplete="new-password" placeholder="${tr("paste your API key (optional if already in Vault)", "cole sua chave de API (opcional se já estiver no Cofre)")}" />`, tr("Stored encrypted in your local Key Vault, never in sweat.yaml.", "Salva com segurança no Cofre local, nunca em texto puro no sweat.yaml."))}
          ${field(tr("Key name in Vault", "Nome da chave no Cofre"), `<input name="api_key_env" class="mono" list="key-names" value="${esc(w.raw_key ? "" : w.api_key_env || "")}" placeholder="${w.raw_key ? esc(w.api_key_env) : "GEMINI_API_KEY"}" />`, tr("Auto-filled by provider; can reuse an existing Vault key.", "Preenchido pelo provedor; pode reaproveitar uma chave do Cofre."))}
        </div>
        ${field(tr("Base URL (optional)", "URL base (opcional)"), `<input name="base_url" class="mono" value="${esc(w.base_url || "")}" placeholder="${tr("provider default", "padrão do provedor")}" />`)}
      </div>${keyDatalist(secrets)}
      <div data-workflow>${field(tr("Workflow file (API Format)", "Arquivo do workflow (API Format)"), `<input name="workflow_path" class="mono" value="${esc(w.workflow_path || "")}" placeholder="C:\\comfy\\workflow_api.json" />`, tr("Place {prompt} inside the workflow; {width}, {height}, and {seed} are optional.", "Coloque {prompt} no texto do workflow; {width}, {height} e {seed} são opcionais."))}</div>
      <div data-cli>${field(tr("Command", "Comando"), `<input name="command" class="mono" value="${esc(w.command || "")}" placeholder="python" />`)}
      ${field(tr("Arguments (one per line)", "Argumentos (um por linha)"), `<textarea name="args" data-list="1" class="mono" rows="4" placeholder="generate.py&#10;--prompt&#10;{prompt}&#10;--out&#10;{output_path}">${esc((w.args || []).join("\n"))}</textarea>`, tr("Supports {prompt} {output_path} {aspect_ratio} {width} {height} {model}.", "Aceita {prompt} {output_path} {aspect_ratio} {width} {height} {model}."))}</div>
      ${field(tr("Output folder", "Pasta de saída"), `<input name="output_dir" class="mono" value="${esc(w.output_dir || "./assets/images")}" />`)}
      ${check("make_default", tr("Set as default", "Usar como padrão"), id && (manifest().image_workers || {}).default === id)}
      ${getEditorFoot()}
    </form>`);
  syncImageForm(false);
}

function syncImageForm(fill) {
  const form = body().querySelector('[data-form="image"]');
  const p = getImageProviders()[form.elements.provider.value] || { models: [] };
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
  await commit("/api/config/image-worker", f, tr("Provider saved", "Provedor salvo"));
}

const FORMS = {
  worker: saveWorker,
  router: saveRouter,
  image: saveImage,
  secret: async (form) => {
    const f = readForm(form);
    await commit("/api/secrets", f, tr(`Key ${f.name} saved`, `Chave ${f.name} salva`));
  },
  "vault-protect": async (form) => {
    const password = form.elements.password.value;
    const confirm = form.elements.confirm.value;
    if (password !== confirm) throw new Error(tr("Passwords do not match", "As senhas não coincidem"));
    await commit("/api/secrets/protect", { password }, tr("Vault encrypted", "Cofre criptografado"));
  },
  "vault-unlock": async (form) => {
    const password = form.elements.password.value;
    await commit("/api/secrets/unlock", { password }, tr("Vault unlocked", "Cofre desbloqueado"));
  },
  "vault-change": async (form) => {
    const current = form.elements.current.value;
    const password = form.elements.password.value;
    if (password !== form.elements.confirm.value) throw new Error(tr("Passwords do not match", "As senhas não coincidem"));
    await commit("/api/secrets/protect", { current, password }, tr("Vault password changed", "Senha do Cofre alterada"));
    closeModal();
  },
  "vault-unprotect-form": async (form) => {
    const password = form.elements.password.value;
    closeModal();
    await commit("/api/secrets/unprotect", { password }, tr("Password removed: Vault is back to plain JSON", "Senha removida: o Cofre voltou a ser texto puro"));
  },
  permissions: async (form) => {
    const rules = [...form.querySelectorAll(".rule-row")].map((row) =>
      Object.fromEntries([...row.querySelectorAll("[data-k]")].map((el) => [el.dataset.k, el.value.trim()]))
    );
    await commit(
      "/api/config/permissions",
      {
        default: form.elements.default.value,
        sandbox_mode: (form.elements.sandbox_mode && form.elements.sandbox_mode.value) || "off",
        rules,
      },
      tr("Permissions saved", "Permissões salvas")
    );
  },
  "swarm-config": async (form) => {
    const f = readForm(form);
    const pool = Object.keys(workers()).filter((id) => f[`pool:${id}`]);
    await api("/api/config/swarm", {
      body: {
        orchestrator: f.orchestrator,
        isolation: f.isolation,
        max_parallel: f.max_parallel,
        review_diffs: f.review_diffs,
        merge_gate_command: f.merge_gate_command || "",
        lane_base_port: Number(f.lane_base_port) || 3100,
        workers: pool,
      },
    });
    await loadStatus();
  },
  "forge-save": saveForge,
  "hook-add": async (form) => {
    const f = readForm(form);
    await commit("/api/config/hook", {
      id: (f.id || "").trim(),
      event: f.event || "PostEdit",
      matcher: (f.matcher || "*").trim(),
      command: (f.command || "").trim(),
      enabled: true,
      timeout_ms: Number(f.timeout_ms) || 30000,
    }, tr("Hook saved", "Hook salvo"));
  },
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
  toast(tr(`Testing ${id}…`, `Testando ${id}…`), tr("May take up to 3 minutes", "Pode levar até 3 minutos"));
  testResults.set(`worker:${id}`, await api("/api/workers/test", { raw: true, body: { id } }));
  await refreshSettings();
}

Object.assign(actions, {
  "settings-tab": (el) => {
    tab = el.dataset.tab;
    render().catch((err) => toast(tr("Something went wrong", "Não deu certo"), err.message, false));
  },
  "settings-refresh": render,
  "migrate-keys": async () => {
    const { moved } = await commit("/api/secrets/migrate", {});
    toast(tr("Keys moved to Vault", "Chaves movidas para o Cofre"), moved.join(", "));
  },
  "test-key": async (el) => {
    const { result } = await api("/api/secrets/test", { body: { name: el.dataset.name } });
    testResults.set(`key:${el.dataset.name}`, result);
    await render();
  },
  "copy-name": (el) => copyText(el.dataset.name, tr("Name copied", "Nome copiado")),
  "delete-key": (el) => commit(`/api/secrets?name=${encodeURIComponent(el.dataset.name)}`, null, tr("Key removed", "Chave removida"), "DELETE"),
  "vault-lock": () => commit("/api/secrets/lock", {}, tr("Vault locked", "Cofre bloqueado")),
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
    toast(tr(`${worker_id} enabled`, `${worker_id} ativado`), tr("Appended to failover chain", "Adicionado ao fim da cadeia de failover"));
  },
  "test-worker": (el) => testWorker(el.dataset.id),
  "edit-worker": (el) => editWorker(el.dataset.id, !!el.dataset.copy),
  "delete-worker": (el) => commit(`/api/config/worker?id=${encodeURIComponent(el.dataset.id)}`, null, tr("Worker removed", "Worker removido"), "DELETE"),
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
    if (!model) return toast(tr("Pick a model", "Escolha um modelo"), tr("Download a model on the local server first", "Baixe um modelo no servidor local primeiro"), false);
    const { worker_id } = await api("/api/config/local-worker", { body: { kind, base_url: el.dataset.url, model } });
    await loadStatus();
    await refreshSettings();
    toast(tr(`${worker_id} added to failover`, `${worker_id} adicionado ao failover`), model);
  },
  "add-model-to-chain": async (el) => {
    const [router, ...rest] = decodeURIComponent(el.dataset.pick).split("|");
    const model = rest.join("|");
    const { worker_id } = await api("/api/config/model-worker", { body: { router, model } });
    await loadStatus();
    await refreshSettings();
    toast(tr(`${worker_id} added to failover`, `${worker_id} adicionado ao failover`), model);
  },
  "probe-all": async () => {
    await probeAll();
    await refreshSettings();
  },
  "probe-router": async (el) => {
    const { results } = await api("/api/probe", { body: { router_id: el.dataset.id } });
    await loadStatus();
    await refreshSettings();
    toast(results[0].error ? tr("No model list", "Sem lista de modelos") : tr(`${results[0].models.length} model(s)`, `${results[0].models.length} modelo(s)`), results[0].error || "", !results[0].error);
  },
  "edit-router": (el) => editRouter(el.dataset.id),
  "delete-router": (el) => commit(`/api/config/router?id=${encodeURIComponent(el.dataset.id)}`, null, tr("Router removed", "Router removido"), "DELETE"),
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
  "routing-budget": (el) => {
    const v = Number(el.value);
    return setRouting({ max_session_usd: Number.isFinite(v) && v > 0 ? v : null });
  },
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
    return commit("/api/config/image-worker", { id, provider: "agent", agent, create: true, make_default: true }, tr(`Images are now generated by ${agent}`, `Imagens agora são geradas por ${agent}`));
  },
  "image-default": (el) => commit("/api/config/image-default", { id: el.dataset.id }, tr("Default provider updated", "Provedor padrão alterado")),
  "image-presets": () => commit("/api/config/image-presets", {}, tr("Providers added", "Provedores adicionados")),
  "delete-image": (el) => commit(`/api/config/image-worker?id=${encodeURIComponent(el.dataset.id)}`, null, tr("Provider removed", "Provedor removido"), "DELETE"),
  "mcp-install": async (el) => {
    const { message } = await api("/api/mcp-image/install", { body: { target: el.dataset.id, remove: !!el.dataset.remove } });
    await refreshSettings();
    toast(el.dataset.remove ? tr("MCP removed", "MCP removido") : tr("MCP installed", "MCP instalado"), message);
  },
  "rule-add": () => $("perm-rules").insertAdjacentHTML("beforeend", ruleRow()),
  "rule-remove": (el) => el.closest(".rule-row").remove(),
  "approval-remove": async (el) => {
    const q = new URLSearchParams({ action: el.dataset.action, resource: el.dataset.resource });
    await commit(`/api/approvals?${q}`, null, tr("Approval removed", "Aprovação removida"), "DELETE");
  },
  "hub-toggle": async (el) => {
    try {
      await api("/api/hub/toggle", { body: { kind: el.dataset.kind, id: el.dataset.id, enabled: el.checked } });
      await loadStatus();
    } catch (err) {
      el.checked = !el.checked;
      throw err;
    }
  },
  "hub-toggle-all": async (el, ev) => {
    if (ev) {
      ev.preventDefault();
      ev.stopPropagation();
    }
    const kind = el.dataset.kind || "skill";
    const enabled = el.dataset.enabled === "1";
    const res = await api("/api/hub/toggle-all", { body: { kind, enabled } });
    await loadStatus();
    await refreshSettings();
    const label = kind === "skill" ? tr("skills", "skills") : kind === "instruction" ? tr("instructions", "instruções") : kind === "mcp" ? "MCPs" : tr("items", "itens");
    toast(
      enabled ? tr(`Enabled all ${label}`, `Todas as ${label} ativadas`) : tr(`Disabled all ${label}`, `Todas as ${label} desativadas`),
      tr(`${res.updated || 0} updated`, `${res.updated || 0} atualizado(s)`)
    );
  },
  "hub-status-filter": (el) => {
    hubStatusFilter = el.dataset.status || "all";
    return render();
  },
  "hub-preview": async (el) => {
    const { kind, id } = el.dataset;
    const { content } = await api(`/api/hub/content?kind=${encodeURIComponent(kind)}&id=${encodeURIComponent(id)}`);
    openModal(`${id} (${kind})`, `<pre class="code-preview mono">${esc(content || tr("(no local content in ~/.sweat/packages/)", "(sem conteúdo em ~/.sweat/packages/)"))}</pre>`, true);
  },
  "hub-mcp-tools": async (el) => {
    const id = el.dataset.id;
    toast(tr(`Probing MCP ${id}…`, `Consultando MCP ${id}…`));
    const res = await api(`/api/mcp/tools?server=${encodeURIComponent(id)}`);
    const tools = res.tools || [];
    const warns = res.warnings || [];
    const bodyHtml = tools.length
      ? tools.map((t) => `<div class="modal-card"><div class="mono strong">${esc(t.name)}</div><div class="muted-xs">${esc(t.description || tr("No description", "Sem descrição"))}</div></div>`).join("")
      : empty(warns.length ? warns.join(" · ") : tr("No tools returned by this MCP server.", "Nenhuma tool retornada por este servidor MCP."));
    openModal(`MCP Tools · ${id} (${tools.length})`, bodyHtml, true);
  },
  "hook-add-preset": (el) => commit("/api/config/hook", {
    id: el.dataset.id,
    event: el.dataset.event,
    matcher: el.dataset.matcher,
    command: el.dataset.command,
    enabled: true,
  }, tr(`Hook ${el.dataset.id} added`, `Hook ${el.dataset.id} adicionado`)),
  "hook-toggle": async (el) => {
    const h = ((manifest().hooks || []).find((x) => x.id === el.dataset.id));
    if (!h) return;
    await commit("/api/config/hook", { ...h, enabled: el.checked });
  },
  "hook-delete": (el) => commit(`/api/config/hook?id=${encodeURIComponent(el.dataset.id)}`, null, tr("Hook removed", "Hook removido"), "DELETE"),
  "hook-test": async (el) => {
    const id = el.dataset.id;
    const res = await api("/api/hooks/test", { raw: true, body: { id } });
    const ex = res.execution || {};
    testResults.set(`hook:${id}`, {
      ok: !!res.ok,
      summary: `exit ${ex.exit_code ?? "?"} · ${ex.elapsed_ms || 0}ms${ex.output ? ` — ${ex.output.slice(0, 140)}` : ""}`,
    });
    await refreshSettings();
  },
  "init-project": () => commit("/api/config/init-project", {}, tr("sweat.yaml created", "sweat.yaml criado")),
  "check-update": async () => {
    updateInfo = null;
    updateInfo = (await api("/api/update/check")).update;
    syncUpdatePill();
    await refreshSettings();
  },
  "toggle-auto-update": (el) => {
    prefs.set("autoCheckUpdates", !!el.checked);
    toast(
      el.checked
        ? tr("Automatic update check enabled", "Verificação automática de atualizações ativada")
        : tr("Automatic update check disabled", "Verificação automática de atualizações desativada")
    );
  },
  "apply-update": async () => {
    if (updateBusy) return;
    updateBusy = true;
    await refreshSettings();
    try {
      const res = await api("/api/update/apply", { body: {} });
      updateBusy = false;
      updateInfo = null;
      syncUpdatePill();
      const desc = res.mode === "installer"
        ? tr("Verified Windows installer launched. Follow it to finish updating.", "Instalador Windows verificado (SHA-256 OK) iniciado. Conclua a instalação para reabrir na nova versão.")
        : tr("Restart Sweat Harness to use the new version.", "Feche e abra o Sweat Harness de novo para usar a nova versão.");
      toast(tr(`Updating to ${res.version}`, `Atualizando para ${res.version}`), desc);
      await refreshSettings();
    } catch (err) {
      updateBusy = false;
      toast(tr("Update failed", "Falha ao atualizar"), err.message || tr("try again", "tente de novo"), false);
      await refreshSettings();
    }
  },
  "open-setup": async () => { const m = await import("/setup.js"); m.openSetup(); },
  "reload-config": () => commit("/api/config/reload", {}, tr("Configuration reloaded", "Configuração recarregada")),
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

function syncUpdatePill() {
  const pill = $("btn-update-pill");
  if (!pill) return;
  if (updateInfo && updateInfo.available) {
    pill.hidden = false;
    const lbl = $("update-pill-label");
    if (lbl) lbl.textContent = `↑ ${updateInfo.latest}`;
    pill.title = tr(`New version ${updateInfo.latest} available — click to update`, `Nova versão ${updateInfo.latest} disponível — clique para atualizar`);
  } else {
    pill.hidden = true;
  }
}

export async function checkUpdatesSilently() {
  if (prefs.get("autoCheckUpdates", true) === false) return;
  try {
    const res = await api("/api/update/check");
    if (!res || !res.update) return;
    updateInfo = res.update;
    syncUpdatePill();
    if (updateInfo.available && prefs.get("notifiedUpdateTag", "") !== updateInfo.latest) {
      prefs.set("notifiedUpdateTag", updateInfo.latest);
      toast(
        tr(`Sweat Harness ${updateInfo.latest} available`, `Sweat Harness ${updateInfo.latest} disponível`),
        tr("Click the ↑ pill in the top bar or Settings → System to update.", "Clique na pílula ↑ no topo ou em Configurações → Sistema para atualizar.")
      );
    }
  } catch {
    // Offline or GitHub rate-limited — stay silent on startup.
  }
}

export function openUpdateDialog() {
  openSettings("system");
}

function updateBlock(version) {
  const autoOn = prefs.get("autoCheckUpdates", true) !== false;
  const autoToggle = `<div style="margin-top:10px;padding-top:10px;border-top:1px solid var(--line)">${check("autoCheckUpdates", tr("Check for updates automatically on startup", "Verificar atualizações automaticamente ao abrir"), autoOn, 'data-change="toggle-auto-update"')}</div>`;
  if (!updateInfo) {
    return `<div class="item-row flat"><div class="item-main"><div><span class="strong">Sweat Harness</span> <span class="badge">v${esc(version)}</span></div><div class="muted-xs">${tr("Checks GitHub for a newer release.", "Verifica no GitHub se saiu uma versão nova.")}</div></div><div class="item-actions">${btn("check-update", tr("Check for updates", "Verificar atualizações"), {}, "btn btn-secondary sm")}</div></div>${autoToggle}`;
  }
  const i = updateInfo;
  if (i.error) {
    return `<div class="item-row flat"><div class="item-main"><div><span class="strong">Sweat Harness</span> <span class="badge">v${esc(version)}</span></div><div class="muted-xs bad">${esc(i.error)}</div></div><div class="item-actions">${btn("check-update", tr("Try again", "Tentar de novo"), {}, "btn btn-ghost sm")}</div></div>${autoToggle}`;
  }
  if (!i.available) {
    return `<div class="item-row flat"><div class="item-main"><div><span class="strong">Sweat Harness</span> <span class="badge ok">${tr(`v${i.current} is up to date`, `v${i.current} é a mais recente`)}</span></div><div class="muted-xs">${tr("Latest published release:", "Última versão publicada:")} ${esc(i.latest)}</div></div><div class="item-actions">${btn("check-update", tr("Check again", "Verificar de novo"), {}, "btn btn-ghost sm")}</div></div>${autoToggle}`;
  }
  const modeNote = i.mode === "installer"
    ? tr("Desktop installer (SHA-256 verified)", "Instalador desktop (SHA-256 verificado)")
    : tr("Portable binary + UI (SHA-256 verified)", "Binário portátil + UI (SHA-256 verificado)");
  return `<div class="item-row flat"><div class="item-main"><div><span class="strong">Sweat Harness</span> <span class="badge ok">${tr("new version", "nova versão")} ${esc(i.latest)}</span> <span class="muted-xs">(${tr("installed:", "você tem")} v${esc(i.current)})</span></div>
      <div class="muted-xs">${modeNote} · <span class="mono">${esc(i.asset_name)}</span>${i.size ? ` · ${(i.size / 1048576).toFixed(1)} MB` : ""}</div>
      ${i.notes ? `<div class="muted-xs" style="white-space:pre-wrap">${esc(i.notes.slice(0, 600))}</div>` : ""}</div>
      <div class="item-actions"><button type="button" class="btn btn-primary sm" data-act="apply-update" ${updateBusy ? "disabled" : ""}>${updateBusy ? tr("Updating…", "Atualizando…") : tr("Update now", "Atualizar agora")}</button></div></div>${autoToggle}`;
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
    return `<div class="modal-card"><div class="item-row flat"><div class="item-main"><div><span class="strong">${tr("Local LLM", "LLM local")}</span></div><div class="muted-xs">${tr("Ollama, LM Studio, llama.cpp, vLLM and other local servers", "Ollama, LM Studio, llama.cpp, vLLM e outros servidores locais")}</div></div><div class="item-actions"><button type="button" class="btn btn-ghost sm" data-act="detect-local-llms">${tr("Detect", "Detectar")}</button></div></div></div>`;
  }
  const up = localLlms.filter((x) => x.up);
  const down = localLlms.filter((x) => !x.up);
  return `<div class="modal-card"><div class="item-row flat"><div class="item-main"><div><span class="strong">${tr("Local LLM", "LLM local")}</span> ${up.length ? `<span class="badge ok">${tr(`${up.length} running`, `${up.length} rodando`)}</span>` : `<span class="badge">${tr("none running", "nenhum rodando")}</span>`}</div>
      <div class="muted-xs">${tr("OpenAI-compatible local servers on default ports. Nothing is installed.", "Servidores locais compatíveis com OpenAI, nas portas padrão. Nada é instalado.")}</div></div>
      <div class="item-actions"><button type="button" class="btn btn-ghost sm" data-act="detect-local-llms">${tr("Scan again", "Procurar de novo")}</button></div></div>
    ${up.map((srv) => `<div class="item-row"><div class="item-main"><div><span class="mono strong">${esc(srv.label)}</span> <span class="muted-xs mono">${esc(srv.base_url)}</span> ${srv.models.length ? `<span class="badge ok">${tr(`${srv.models.length} model(s)`, `${srv.models.length} modelo(s)`)}</span>` : `<span class="badge warn">${tr("no models", "sem modelos")}</span>`}</div>
      ${srv.models.length ? `<div class="muted-xs">${srv.models.slice(0, 6).map(esc).join(", ")}${srv.models.length > 6 ? "…" : ""}</div>` : `<div class="muted-xs">${tr("Download a model on the server to use it.", "Baixe um modelo no servidor para usá-lo.")}</div>`}</div>
      <div class="item-actions">${srv.models.length ? `<select class="mini-input" data-llm-model="${esc(srv.kind)}" aria-label="${tr("Model", "Modelo")}">${srv.models.map((m) => `<option value="${esc(m)}">${esc(m)}</option>`).join("")}</select>${btn("add-local-llm", tr("Use as worker", "Usar como worker"), { kind: srv.kind, url: srv.base_url })} ` : ""}</div></div>`).join("")}
    ${down.length ? `<div class="muted-xs">${tr("Not found:", "Não encontrados:")} ${down.map((x) => `${esc(x.label)} (${esc(x.base_url)}) ${x.error ? "— " + esc(x.error) : ""}`).join(" · ")}</div>` : ""}</div>`;
}

function renderForge() {
  const areas = ["Backend", "Frontend", "DevOps", tr("SQL/Data", "SQL/Dados"), "Game Dev", "Security", tr("General", "Geral")];
  openModal(
    "Instruction Forge",
    draft
      ? `<form class="forge-editor" data-form="forge-save">
          <div class="muted-xs">${draft.worker ? tr(`Draft by ${esc(draft.worker)}. `, `Rascunho de ${esc(draft.worker)}. `) : ""}${tr("Review and edit: nothing has been saved yet.", "Revise e ajuste: nada foi salvo ainda.")}</div>
          <div class="row-2">${field(tr("Profile name", "Nome do perfil"), `<input name="id" class="mono" required value="${esc(draft.id)}" />`)}${field(tr("Area", "Área"), `<input name="area" value="${esc(draft.area)}" />`)}</div>
          ${field(tr("Goal", "Objetivo"), `<input name="goal" value="${esc(draft.goal)}" />`)}
          ${field(tr("Instructions", "Instruções"), `<textarea name="system_prompt" class="mono" rows="14" required>${esc(draft.system_prompt)}</textarea>`)}
          <div class="row-2">${field(tr("Recommended skills (one per line)", "Skills recomendadas (uma por linha)"), `<textarea name="recommended_skills" data-list="1" class="mono" rows="3">${esc(draft.recommended_skills.join("\n"))}</textarea>`)}
          ${field(tr("Recommended MCPs (one per line)", "MCPs recomendados (um por linha)"), `<textarea name="recommended_mcps" data-list="1" class="mono" rows="3">${esc(draft.recommended_mcps.join("\n"))}</textarea>`)}</div>
          <div class="inline-row"><input id="registry-q" class="mini-input" placeholder="${tr("Search local sweat-registry…", "Buscar no sweat-registry local…")}" aria-label="${tr("Search registry", "Buscar no registro")}" /><button type="button" class="btn btn-ghost sm" data-act="registry-search">${tr("Search", "Buscar")}</button></div>
          <div id="registry-results" class="mini-list"></div>
          <div class="btn-row"><button type="button" class="btn btn-ghost" data-act="forge-back">${tr("Back", "Voltar")}</button><button type="submit" class="btn btn-primary">${tr("Save profile", "Salvar perfil")}</button></div>
        </form>`
      : `<div class="modal-card" id="forge-ask">
          <div class="row-2">${field(tr("Area", "Área"), `<select name="area">${options(areas.map((a) => [a, a]))}</select>`)}${field(tr("Drafted by", "Escrito por"), `<select name="worker">${workerOptions("", "Auto-Failover")}</select>`)}</div>
          ${field(tr("What should this specialist do?", "O que este especialista deve fazer?"), `<textarea name="goal" rows="3" placeholder="${tr("e.g., review Postgres migrations for long locks and missing indexes", "Ex.: revisar migrações Postgres procurando locks longos e índices ausentes")}">${esc(forgePrefill || "")}</textarea>`)}
          <div class="btn-row"><button class="btn btn-ghost" data-act="forge-blank">${tr("Write it myself", "Escrever eu mesmo")}</button><button class="btn btn-primary" data-act="forge-generate">${tr("Generate with AI", "Gerar com IA")}</button></div>
        </div>
        <div class="group-label">${tr("Profiles", "Perfis")}</div>
        ${state.profiles.map((p) => `<div class="item-row"><div class="item-main"><div><span class="strong">${esc(p.name)}</span> <span class="badge">${p.source === "custom" ? tr("custom", "seu") : tr("built-in", "nativo")}</span></div><div class="muted-xs">${esc(p.description)}</div></div>
          <div class="item-actions">${btn("forge-use", tr("Use", "Usar"), { id: p.id })}${btn("forge-edit", p.source === "custom" ? tr("Edit", "Editar") : tr("Copy", "Copiar"), { id: p.id })}${p.source === "custom" ? btn("forge-delete", tr("Remove", "Remover"), { id: p.id, confirm: tr("Confirm?", "Confirmar?") }, "btn btn-danger sm") : ""}</div></div>`).join("")}`,
    true
  );
}

async function saveForge(form) {
  const f = readForm(form);
  const { profile } = await api("/api/forge", { body: { ...f, overwrite: draft.editing === f.id } });
  await loadProfiles();
  $("composer-profile").value = profile.id;
  $("composer-profile").dispatchEvent(new Event("change"));
  closeModal();
  toast(tr(`Profile ${profile.id} saved and selected`, `Perfil ${profile.id} salvo e selecionado`), profile.file_path);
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
    if (!f.goal) return toast(tr("Describe what the specialist should do", "Descreva o que o especialista deve fazer"), "", false);
    const note = document.createElement("div");
    note.className = "working-line";
    const run_id = newRunId();
    note.innerHTML = `<span class="spinner-dot"></span><span>${tr("Drafting profile…", "Escrevendo o perfil…")}</span><button class="link-btn" data-act="cancel-run" data-id="${run_id}">${tr("Cancel", "Cancelar")}</button>`;
    $("forge-ask").appendChild(note);
    try {
      const res = await api("/api/forge/generate", { body: { ...f, run_id } });
      if (!note.isConnected) return toast(tr("Profile finished, but the dialog was closed", "O perfil ficou pronto, mas a janela foi fechada"), "", false);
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
    draft = { ...emptyDraft({ area: p.area, goal: p.description }), id: own ? p.id : `${p.id}-custom`, editing: own ? p.id : "", system_prompt: p.system_prompt, recommended_skills: p.recommended_skills, recommended_mcps: p.recommended_mcps };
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
      .join("") || empty(tr("Nothing found in local registry.", "Nada encontrado no registro local."));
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
      <div class="muted-xs">${tr("If you forget this password, Vault keys cannot be recovered.", "Se você esquecer a senha, as chaves do Cofre não podem ser recuperadas.")}</div>
      <div class="btn-row"><button class="btn btn-ghost" type="button" data-act="close-modal">${tr("Cancel", "Cancelar")}</button><button class="btn ${danger ? "btn-danger" : "btn-primary"}" type="submit">${esc(submitLabel)}</button></div>
    </form>`
  );
}

function modalPasswordChange() {
  openVaultModal(tr("Change Vault password", "Trocar senha do Cofre"), "vault-change", `
    <div class="row-2">
      ${field(tr("Current password", "Senha atual"), `<input name="current" type="password" class="mono" autocomplete="current-password" />`)}
      ${field(tr("New password", "Nova senha"), `<input name="password" type="password" class="mono" autocomplete="new-password" placeholder="${tr("at least 4 characters", "mínimo 4 caracteres")}" />`)}
    </div>
    ${field(tr("Confirm new password", "Confirmar nova senha"), `<input name="confirm" type="password" class="mono" autocomplete="new-password" />`)}`, tr("Change password", "Trocar senha"));
}

function modalVaultUnprotect() {
  openVaultModal(tr("Remove Vault password", "Remover senha do Cofre"), "vault-unprotect-form",
    field(tr("Current password", "Senha atual"), `<input name="password" type="password" class="mono" autocomplete="current-password" />`),
    tr("Remove password and store plain JSON", "Remover senha e gravar em texto puro"), true);
}

// ---- Swarm launcher ----

export function openSwarm() {
  const s = manifest().swarm || {};
  const enabled = Object.entries(workers()).filter(([, w]) => w.enabled !== false);
  const pool = enabled.length ? enabled : Object.entries(workers());
  const sameOptions = [["", `${tr("Each from pool", "Cada um do pool")} (` + ((s.workers || []).join(", ") || tr("failover chain", "cadeia de failover")) + ")"]]
    .concat(pool.map(([id, w]) => [id, id + " · " + (w.model || w.preset || w.command || w.type)]));
  openModal(
    "Universal Swarm",
    `${field(tr("Goal", "Objetivo"), `<textarea id="m-goal" rows="4" placeholder="${tr("e.g., build the search endpoint, unit tests, and docs", "Ex.: criar o endpoint de busca, os testes e a documentação")}"></textarea>`, tr("The orchestrator splits the task; each worker edits an isolated copy.", "O orquestrador divide o trabalho; cada worker edita uma cópia isolada."))}
     <div class="row-2">
       ${field(tr("Model / worker", "Modelo / worker"), `<select id="m-swarm-worker">${options(sameOptions, "")}</select>`, tr("Pick one worker to force the same model across all lanes, or leave the mixed pool.", "Escolha um worker para todos usarem o mesmo modelo, ou deixe o pool misto."))}
       ${field(tr("Processes (lanes)", "Processos (lanes)"), `<input id="m-swarm-count" type="number" min="0" max="64" step="1" value="0" inputmode="numeric" />`, tr("0 = orchestrator decides (1–5). 1–64 = N parallel copies of the same task.", "0 = o orquestrador decide (1 a 5). 1 a 64 = N cópias da mesma tarefa, com o mesmo prompt."))}
     </div>
     <div class="muted-xs">Pool: ${esc((s.workers || []).join(", ") || tr("failover chain", "cadeia de failover"))} · ${tr("up to", "até")} ${s.max_parallel || 4} ${tr("in parallel", "em paralelo")} · ${btn("settings-open", tr("edit", "alterar"), { tab: "swarm" }, "link-btn")}</div>
     <div id="m-swarm-warn" class="muted-xs bad" role="alert" hidden></div>
     ${check("merge", tr("Auto-merge completed lanes at the end (when approved by reviewer, if configured)", "Mesclar sozinho no fim o que for concluído (e aprovado pelo revisor, se houver)"), false, 'id="m-merge"')}
     <div class="btn-row"><button class="btn btn-ghost" data-act="close-modal">${tr("Cancel", "Cancelar")}</button><button class="btn btn-primary" data-act="swarm-go">${tr("Launch", "Iniciar")}</button></div>`
  );
  const countEl = $("m-swarm-count");
  const warnEl = $("m-swarm-warn");
  const refreshWarn = () => {
    const n = Math.max(0, Math.min(64, Number(countEl.value || 0) || 0));
    const same = !!$("m-swarm-worker").value;
    const heavy = n >= 3 || (same && n >= 2);
    warnEl.hidden = !heavy;
    warnEl.textContent = n >= 8
      ? tr(
          `⚠ ${n} parallel processes may freeze your machine, exhaust memory, and burn many tokens. Continue only if you're sure (up to ${s.max_parallel || 4} run concurrently).`,
          `⚠ ${n} processos em paralelo podem travar o computador, esgotar a memória e gastar muitos tokens. Só continue se tiver certeza (até ${s.max_parallel || 4} rodam ao mesmo tempo).`
        )
      : tr(
          `⚠ Multiple parallel copies${same ? " of the same model" : ""} may slow down your machine and consume many tokens.`,
          `⚠ Várias cópias${same ? " do mesmo modelo" : ""} em paralelo podem causar travamentos e consumir muitos tokens.`
        );
  };
  countEl.addEventListener("input", refreshWarn);
  $("m-swarm-worker").addEventListener("change", refreshWarn);
  refreshWarn();
}

actions["settings-open"] = (el) => openSettings(el.dataset.tab);
actions["colony-new-manual"] = () => openSwarm();
actions["swarm-go"] = async () => {
  const goal = $("m-goal").value.trim();
  if (!goal) return toast(tr("Describe the goal", "Descreva o objetivo"), "", false);
  const merge = $("m-merge").checked;
  const worker = $("m-swarm-worker").value;
  const count = Math.max(0, Math.min(64, Number($("m-swarm-count").value || 0) || 0));
  if (count >= 3 || (worker && count >= 2)) {
    const fine = window.confirm(
      tr(
        `Launch ${count} parallel processes${worker ? " with the same model (" + worker + ")" : ""}?\n\nThis may slow down your machine, exhaust memory, and consume many tokens.`,
        `Iniciar ${count} processos em paralelo${worker ? " com o mesmo modelo (" + worker + ")" : ""}?\n\nIsso pode causar travamentos, esgotar a memória e consumir muitos tokens.`
      )
    );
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
    tr("Images", "Imagens"),
    `${list.length ? `<div class="modal-card" id="image-form">
      ${field(tr("What should be drawn?", "O que desenhar?"), `<textarea name="prompt" rows="3" placeholder="${tr("Minimalist dark-mode architecture diagram", "Diagrama de arquitetura minimalista em tons escuros")}"></textarea>`)}
      <div class="row-2">${field(tr("Provider", "Provedor"), `<select name="worker">${options(list.map(([id, w]) => [id, `${id} · ${w.model || w.provider}`]), def)}</select>`)}
      ${field(tr("Aspect ratio", "Proporção"), `<select name="aspect_ratio">${options(["1:1", "16:9", "9:16", "4:3", "3:4"].map((a) => [a, a]))}</select>`)}</div>
      <div class="btn-row">${btn("settings-open", tr("Providers", "Provedores"), { tab: "images" }, "btn btn-ghost")}<button class="btn btn-primary" data-act="image-go">${tr("Generate image", "Gerar imagem")}</button></div></div>`
      : empty(`${tr("No active image provider.", "Nenhum provedor de imagem ativo.")} ${btn("settings-open", tr("Configure", "Configurar"), { tab: "images" }, "link-btn")}`)}
     <div class="gallery-grid" id="gallery">${gallery()}</div>`,
    true
  );
}

const gallery = () =>
  state.images.map((i) => `<button class="gallery-card" data-act="zoom-image" data-path="${esc(i.output_path)}" title="${esc(i.prompt)}"><img src="${esc(imageUrl(i.output_path))}" alt="${esc(i.prompt)}" loading="lazy" /><span class="cap mono clip">${esc(i.model || i.provider)} · ${esc(i.aspect_ratio)}</span></button>`).join("") ||
  empty(tr("No images generated yet.", "Nenhuma imagem gerada ainda."));

/** Redraws the open gallery, e.g. when an agent has just generated an image. */
export function drawGallery() {
  if ($("gallery")) $("gallery").innerHTML = gallery();
}

actions["image-go"] = async () => {
  const f = readForm($("image-form"));
  if (!f.prompt) return toast(tr("Describe the image", "Descreva a imagem"), "", false);
  const { image } = await api("/api/image", { body: f });
  await loadImages();
  drawGallery();
  toast(tr("Image saved", "Imagem salva"), image.output_path);
};
