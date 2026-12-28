// First-run Setup wizard — OpenCode-inspired onboarding:
// one focused choice per screen, selectable cards, clear connection states,
// discrete progress bar, sticky footer navigation, zero inline styles.

import { $, state, manifest, workers, routers, esc, toast, api, openModal, closeModal, prefs } from "/core.js";
import { loadStatus, loadSessions, loadProjects, loadProfiles, loadModels } from "/app.js";

const STEPS = [
  { id: "welcome", label: "Boas-vindas" },
  { id: "agents", label: "Agentes e locais" },
  { id: "failover", label: "Ordem do failover" },
  { id: "keys", label: "Chaves e modelos" },
  { id: "prefs", label: "Perfil e modo" },
];

const KEY_PROVIDERS = [
  { env: "OPENAI_API_KEY", label: "OpenAI", routerId: "openai", url: "https://api.openai.com/v1", hint: "GPT-4.1, o3, o4-mini, gpt-image-1" },
  { env: "ANTHROPIC_API_KEY", label: "Anthropic", routerId: "anthropic", url: "https://api.anthropic.com/v1", hint: "Claude Sonnet e Opus" },
  { env: "OPENROUTER_API_KEY", label: "OpenRouter", routerId: "openrouter", url: "https://openrouter.ai/api/v1", hint: "Centenas de modelos em uma única chave" },
  { env: "GEMINI_API_KEY", label: "Google Gemini", routerId: "gemini", url: "https://generativelanguage.googleapis.com/v1beta/openai", hint: "Gemini 2.5 Pro / Flash e Imagen" },
  { env: "GROQ_API_KEY", label: "Groq", routerId: "groq", url: "https://api.groq.com/openai/v1", hint: "Inferência ultrarrápida open-weight" },
  { env: "DEEPSEEK_API_KEY", label: "DeepSeek", routerId: "deepseek", url: "https://api.deepseek.com/v1", hint: "DeepSeek R1 e V3" },
];

const MODES = [
  {
    id: "ask",
    title: "Ask",
    badge: "Recomendado",
    desc: "Pede sua aprovação antes de editar arquivos, rodar comandos ou iniciar agentes.",
  },
  {
    id: "turbo",
    title: "Turbo",
    badge: "Rápido",
    desc: "Executa tarefas sem pausar para confirmação. Regras deny continuam sempre bloqueadas.",
  },
];

let wizard = null;

const normUrl = (u) => String(u || "").trim().replace(/\/+$/, "").toLowerCase();

function existingRouterFor(envName, baseUrl) {
  const map = routers();
  const targetUrl = normUrl(baseUrl);
  for (const [id, r] of Object.entries(map)) {
    if (targetUrl && normUrl(r.base_url) === targetUrl) return id;
    if (envName && r.api_key_env === envName) return id;
  }
  return null;
}

function uniqueRouterId(preferred, baseUrl) {
  const map = routers();
  const clean = String(preferred || "custom-api")
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, "-")
    .replace(/^-+|-+$/g, "") || "custom-api";
  if (!map[clean] || normUrl(map[clean].base_url) === normUrl(baseUrl)) return clean;
  for (let n = 2; n < 100; n++) {
    const candidate = `${clean}-${n}`;
    if (!map[candidate]) return candidate;
  }
  return `${clean}-${Date.now().toString(36)}`;
}

function buildInitialOrder(clis, localServers, selectedCliIds, selectedLocals) {
  const currentChain = (manifest().routing && manifest().routing.default_chain) || [];
  const workerMap = workers();
  const cliByWorker = new Map();
  for (const c of clis) {
    if (c.worker_id) cliByWorker.set(c.worker_id, `cli:${c.id}`);
  }
  const localByWorker = new Map();
  for (const srv of localServers) {
    localByWorker.set(`local-${srv.kind}`, `local:${srv.kind}`);
  }

  const order = [];
  const pushUnique = (key) => {
    if (key && !order.includes(key)) order.push(key);
  };

  for (const wid of currentChain) {
    if (cliByWorker.has(wid)) {
      const key = cliByWorker.get(wid);
      if (selectedCliIds.has(key.slice(4))) pushUnique(key);
    } else if (localByWorker.has(wid)) {
      const key = localByWorker.get(wid);
      if (selectedLocals.has(key.slice(6))) pushUnique(key);
    } else if (workerMap[wid] && workerMap[wid].enabled !== false && workerMap[wid].type !== "cli-bridge") {
      pushUnique(`worker:${wid}`);
    }
  }
  for (const c of clis) {
    if (selectedCliIds.has(c.id)) pushUnique(`cli:${c.id}`);
  }
  for (const srv of localServers) {
    if (selectedLocals.has(srv.kind)) pushUnique(`local:${srv.kind}`);
  }
  return order;
}

function syncOrderWithSelections() {
  const valid = new Set();
  for (const id of wizard.selectedClis) valid.add(`cli:${id}`);
  for (const kind of wizard.selectedLocals.keys()) valid.add(`local:${kind}`);
  const workerMap = workers();
  for (const key of wizard.order) {
    if (key.startsWith("worker:")) {
      const wid = key.slice(7);
      if (workerMap[wid] && workerMap[wid].enabled !== false) valid.add(key);
    }
  }
  wizard.order = wizard.order.filter((k) => valid.has(k));
  for (const key of valid) {
    if (!wizard.order.includes(key)) wizard.order.push(key);
  }
}

function describeOrderKey(key) {
  if (key.startsWith("cli:")) {
    const id = key.slice(4);
    const cli = wizard.clis.find((c) => c.id === id);
    return {
      key,
      title: (cli && cli.label) || id,
      sub: (cli && (cli.worker_id || cli.command)) || id,
      badge: "CLI",
    };
  }
  if (key.startsWith("local:")) {
    const kind = key.slice(6);
    const srv = wizard.llms.find((s) => s.kind === kind);
    const model = wizard.selectedLocals.get(kind) || "";
    return {
      key,
      title: (srv && srv.label) || kind,
      sub: model ? `${model} · local-${kind}` : `local-${kind}`,
      badge: "Local",
    };
  }
  const wid = key.slice(7);
  const w = workers()[wid] || {};
  return {
    key,
    title: wid,
    sub: w.model ? `${w.model}${w.router ? ` · ${w.router}` : ""}` : w.type || "worker",
    badge: w.type === "local" ? "Local" : "API",
  };
}

export async function openSetup() {
  wizard = {
    step: 0,
    loading: true,
    scanning: false,
    probing: false,
    busy: false,
    error: "",
    notice: "",
    clis: [],
    missingClis: [],
    llms: [],
    allLlms: [],
    profiles: [],
    secrets: [],
    vault: { protected: false, locked: false },
    selectedClis: new Set(),
    selectedLocals: new Map(), // kind -> model
    order: [],
    keys: {}, // envName -> typed value
    customKeys: [], // [{ env, url, value }]
    showCustomKey: false,
    probedCounts: {}, // routerId -> { count, error }
    profile: "",
    mode: (manifest().routing && manifest().routing.default_mode) || prefs.get("mode", "ask") || "ask",
  };

  openModal(
    "Configuração inicial",
    `<div class="setup-wizard setup-loading"><div class="working-line"><span class="spinner-dot"></span><span>Detectando CLIs instalados, servidores locais e chaves…</span></div></div>`,
    true
  );

  await loadWizardData(true);
}

async function loadWizardData(initial = false) {
  wizard.scanning = !initial;
  if (!initial) render();
  try {
    const [det, llm, prof, sec] = await Promise.all([
      api("/api/detect-clis").catch(() => ({ clis: [], missing: [] })),
      api("/api/local-llms").catch(() => ({ servers: [] })),
      api("/api/profiles").catch(() => ({ profiles: [] })),
      api("/api/secrets").catch(() => ({ secrets: [], vault: { protected: false, locked: false } })),
    ]);

    wizard.clis = (det.clis || []).map((c) => ({ ...c }));
    wizard.missingClis = det.missing || [];
    wizard.allLlms = llm.servers || [];
    wizard.llms = wizard.allLlms.filter((s) => s.up);
    wizard.profiles = prof.profiles || [];
    wizard.secrets = sec.secrets || [];
    wizard.vault = sec.vault || { protected: false, locked: false };

    const workerMap = workers();
    if (initial) {
      for (const c of wizard.clis) {
        // Select CLIs that are already active and enabled; if none active yet, preselect verified ones.
        const enabled = c.worker_id && workerMap[c.worker_id] ? workerMap[c.worker_id].enabled !== false : false;
        if (c.active && enabled) wizard.selectedClis.add(c.id);
      }
      if (wizard.selectedClis.size === 0 && wizard.clis.length > 0) {
        const verified = wizard.clis.filter((c) => c.verified);
        const picks = verified.length ? verified : wizard.clis;
        picks.forEach((c) => wizard.selectedClis.add(c.id));
      }
      for (const srv of wizard.llms) {
        const existing = workerMap[`local-${srv.kind}`];
        if (existing && existing.enabled !== false && srv.models && srv.models.length) {
          const chosen = existing.model && srv.models.includes(existing.model) ? existing.model : srv.models[0];
          wizard.selectedLocals.set(srv.kind, chosen);
        }
      }
      wizard.order = buildInitialOrder(wizard.clis, wizard.llms, wizard.selectedClis, wizard.selectedLocals);

      const currentProf =
        (manifest().routing && manifest().routing.default_profile) ||
        prefs.get("profile", "") ||
        (wizard.profiles[0] && wizard.profiles[0].id) ||
        "default-coder";
      wizard.profile = wizard.profiles.some((p) => p.id === currentProf)
        ? currentProf
        : (wizard.profiles[0] && wizard.profiles[0].id) || "default-coder";
    } else {
      // Keep user's current selections and just drop any disappeared server.
      for (const kind of [...wizard.selectedLocals.keys()]) {
        if (!wizard.llms.some((s) => s.kind === kind && s.models && s.models.length)) {
          wizard.selectedLocals.delete(kind);
        }
      }
      syncOrderWithSelections();
    }

    // Seed already-probed router model counts from status.
    const probed = (state.status && state.status.probed_routers) || {};
    for (const [rid, rec] of Object.entries(probed)) {
      wizard.probedCounts[rid] = { count: (rec.models || []).length, error: rec.error || "" };
    }
  } finally {
    wizard.loading = false;
    wizard.scanning = false;
  }
  render();
}

function secretInfo(envName) {
  return wizard.secrets.find((s) => s.name === envName) || null;
}

function configuredKeyCount() {
  const saved = wizard.secrets.filter((s) => s.source === "vault" || s.source === "env").length;
  const typed =
    Object.entries(wizard.keys).filter(([env, v]) => v.trim() && !secretInfo(env)).length +
    wizard.customKeys.filter((k) => k.env.trim() && k.value.trim()).length;
  return saved + typed;
}

function renderProgress() {
  return `<div class="setup-header">
    <div class="setup-progress-meta">
      <span class="setup-step-kicker">Passo ${wizard.step + 1} de ${STEPS.length}</span>
      <span class="setup-step-current">${esc(STEPS[wizard.step].label)}</span>
    </div>
    <div class="setup-progress-track" role="tablist" aria-label="Etapas do Setup">
      ${STEPS.map((s, i) => {
        const cls = i === wizard.step ? "is-current" : i < wizard.step ? "is-done" : "";
        const disabled = i > wizard.step && wizard.busy ? "disabled" : "";
        return `<button type="button" class="setup-track-seg ${cls}" data-setup-jump="${i}" ${disabled} title="${esc(`${i + 1}. ${s.label}`)}" aria-label="${esc(`Passo ${i + 1}: ${s.label}`)}" aria-selected="${i === wizard.step}"><span class="setup-track-bar"></span><span class="setup-track-label">${esc(s.label)}</span></button>`;
      }).join("")}
    </div>
  </div>`;
}

function renderWelcome() {
  const activeClis = wizard.clis.filter((c) => c.active).length;
  const runningLlms = wizard.llms.filter((s) => s.models && s.models.length).length;
  const keysReady = wizard.secrets.filter((s) => s.source === "vault" || s.source === "env").length;

  return `<section class="setup-stage setup-welcome">
    <div class="setup-hero">
      <img src="/assets/logo.svg" alt="" class="setup-hero-logo" />
      <h3 class="setup-title">Configure seu Sweat Harness</h3>
      <p class="setup-lead">Conecte os agentes de código que você já usa — CLIs com sua assinatura, LLMs locais ou chaves de API — e deixe o failover automático cuidar da continuidade.</p>
    </div>
    <div class="setup-summary-grid">
      <div class="setup-stat-card">
        <span class="setup-stat-label">CLIs detectados</span>
        <strong class="setup-stat-value">${wizard.clis.length}</strong>
        <span class="setup-stat-sub">${activeClis ? `${activeClis} já conectado(s)` : wizard.clis.length ? "prontos para ativar" : "nenhum encontrado no PATH"}</span>
      </div>
      <div class="setup-stat-card">
        <span class="setup-stat-label">LLMs locais</span>
        <strong class="setup-stat-value">${runningLlms}</strong>
        <span class="setup-stat-sub">${runningLlms ? wizard.llms.filter((s) => s.models && s.models.length).map((s) => s.label).join(", ") : "Ollama / LM Studio não detectados"}</span>
      </div>
      <div class="setup-stat-card">
        <span class="setup-stat-label">Cofre de chaves</span>
        <strong class="setup-stat-value">${keysReady}</strong>
        <span class="setup-stat-sub">${keysReady ? "chave(s) já disponível(is)" : "opcional · sempre local"}</span>
      </div>
    </div>
    <div class="setup-callout">
      <strong>Tudo fica só neste computador.</strong> Suas assinaturas de CLI mantêm o login original, chaves de API ficam no Cofre local (nunca no <code class="mono">sweat.yaml</code>) e tudo pode ser ajustado depois em Configurações.
    </div>
  </section>`;
}

function renderAgents() {
  const cliCards = wizard.clis.length
    ? `<div class="setup-card-list">${wizard.clis.map((c) => {
        const selected = wizard.selectedClis.has(c.id);
        let statusBadge = `<span class="badge">Desligado</span>`;
        if (selected && c.active) statusBadge = `<span class="badge ok">Conectado</span>`;
        else if (selected) statusBadge = `<span class="badge ok">Será conectado</span>`;
        else if (c.active) statusBadge = `<span class="badge warn">Será desligado</span>`;

        return `<label class="setup-card ${selected ? "is-selected" : ""}">
          <input type="checkbox" class="setup-card-check" data-setup-cli="${esc(c.id)}" ${selected ? "checked" : ""} />
          <div class="setup-card-main">
            <div class="setup-card-head">
              <span class="setup-card-title">${esc(c.label)}</span>
              ${c.version ? `<span class="muted-xs mono">${esc(c.version)}</span>` : ""}
              <div class="setup-card-badges">
                ${statusBadge}
                ${c.verified ? "" : `<span class="badge warn">não verificado</span>`}
              </div>
            </div>
            <div class="setup-card-path mono clip" title="${esc(c.path || c.command)}">${esc(c.path || c.command)}</div>
            ${c.note ? `<div class="setup-card-note">${esc(c.note)}</div>` : ""}
          </div>
        </label>`;
      }).join("")}</div>`
    : `<div class="setup-empty">Nenhum CLI suportado foi encontrado no PATH. Você ainda pode conectar um LLM local abaixo ou chaves de API no passo 4.</div>`;

  const llmCards = wizard.llms.length
    ? `<div class="setup-card-list">${wizard.llms.map((srv) => {
        const hasModels = srv.models && srv.models.length > 0;
        const selected = wizard.selectedLocals.has(srv.kind);
        const pickedModel = wizard.selectedLocals.get(srv.kind) || (hasModels ? srv.models[0] : "");
        return `<div class="setup-card setup-llm-card ${selected ? "is-selected" : ""} ${hasModels ? "" : "is-muted"}">
          <label class="setup-llm-toggle">
            <input type="checkbox" class="setup-card-check" data-setup-llm="${esc(srv.kind)}" ${selected ? "checked" : ""} ${hasModels ? "" : "disabled"} />
            <div class="setup-card-main">
              <div class="setup-card-head">
                <span class="setup-card-title">${esc(srv.label)}</span>
                <span class="muted-xs mono">${esc(srv.base_url)}</span>
                <div class="setup-card-badges">
                  ${hasModels ? (selected ? `<span class="badge ok">Selecionado</span>` : `<span class="badge ok">${srv.models.length} modelo(s)</span>`) : `<span class="badge warn">Sem modelos baixados</span>`}
                </div>
              </div>
              ${hasModels ? "" : `<div class="setup-card-note">Servidor ativo, mas sem modelos instalados ainda.</div>`}
            </div>
          </label>
          ${hasModels ? `<div class="setup-llm-picker">
            <label class="setup-inline-label" for="setup-llm-model-${esc(srv.kind)}">Modelo</label>
            <select id="setup-llm-model-${esc(srv.kind)}" class="setup-model-select mono" data-setup-llm-model="${esc(srv.kind)}">
              ${srv.models.map((m) => `<option value="${esc(m)}" ${m === pickedModel ? "selected" : ""}>${esc(m)}</option>`).join("")}
            </select>
          </div>` : ""}
        </div>`;
      }).join("")}</div>`
    : `<div class="setup-empty">Nenhum servidor local (Ollama, LM Studio, llama.cpp, vLLM…) foi detectado rodando agora.</div>`;

  const missingLine = wizard.missingClis.length
    ? `<p class="setup-footnote">Não encontrados neste computador: ${esc(wizard.missingClis.map((c) => c.label).join(", "))}.</p>`
    : "";

  return `<section class="setup-stage">
    <div class="setup-section-head">
      <div>
        <h3 class="setup-title">Escolha quem conectar</h3>
        <p class="setup-desc">Marque os CLIs instalados e servidores locais que devem participar do Sweat Harness.</p>
      </div>
      <button type="button" class="btn btn-secondary sm" data-setup-rescan ${wizard.scanning ? "disabled" : ""}>${wizard.scanning ? "Procurando…" : "Procurar de novo"}</button>
    </div>

    <div class="setup-group">
      <div class="setup-group-title">CLIs com sua assinatura</div>
      ${cliCards}
      ${missingLine}
    </div>

    <div class="setup-group">
      <div class="setup-group-title">LLMs locais (sem custo)</div>
      ${llmCards}
    </div>
  </section>`;
}

function renderFailover() {
  syncOrderWithSelections();
  const items = wizard.order.map(describeOrderKey);

  return `<section class="setup-stage">
    <div class="setup-section-head">
      <div>
        <h3 class="setup-title">Defina a ordem do failover</h3>
        <p class="setup-desc">O 1º agente responde primeiro. Se falhar ou bater o limite de cota, o próximo assume com o contexto e o git diff atual.</p>
      </div>
    </div>

    ${items.length
      ? `<div class="setup-order-list">${items.map((it, i) => `<div class="setup-order-row ${i === 0 ? "is-primary" : ""}">
          <span class="setup-rank mono">${i + 1}º</span>
          <div class="setup-order-main">
            <div class="setup-order-head">
              <span class="setup-card-title">${esc(it.title)}</span>
              <span class="badge ${i === 0 ? "ok" : ""}">${i === 0 ? "Principal" : "Reserva"}</span>
              <span class="badge">${esc(it.badge)}</span>
            </div>
            <div class="muted-xs mono clip">${esc(it.sub)}</div>
          </div>
          <div class="setup-order-actions">
            <button type="button" class="icon-btn setup-move-btn" data-setup-move="${esc(it.key)}" data-dir="-1" ${i === 0 ? "disabled" : ""} title="Subir na prioridade" aria-label="Subir ${esc(it.title)}">↑</button>
            <button type="button" class="icon-btn setup-move-btn" data-setup-move="${esc(it.key)}" data-dir="1" ${i === items.length - 1 ? "disabled" : ""} title="Descer na prioridade" aria-label="Descer ${esc(it.title)}">↓</button>
          </div>
        </div>`).join("")}</div>`
      : `<div class="setup-empty">Nenhum agente ou LLM local selecionado ainda. Você pode voltar para marcar um agente ou avançar para conectar provedores via chave de API.</div>`}
  </section>`;
}

function renderKeys() {
  const lockedBanner = wizard.vault.locked
    ? `<div class="banner warn setup-vault-banner">
        <div>
          <strong>Cofre bloqueado</strong>
          <div class="muted-xs">Digite a senha para salvar novas chaves agora, ou avance sem adicionar chaves.</div>
        </div>
        <div class="setup-unlock-row">
          <input type="password" id="setup-vault-pwd" class="mini-input mono" placeholder="Senha do cofre" autocomplete="current-password" />
          <button type="button" class="btn btn-primary sm" data-setup-unlock>Desbloquear</button>
        </div>
      </div>`
    : "";

  const rows = KEY_PROVIDERS.map((p) => {
    const info = secretInfo(p.env);
    const typed = wizard.keys[p.env] || "";
    const existingRid = existingRouterFor(p.env, p.url);
    const probed = existingRid ? wizard.probedCounts[existingRid] : null;
    let statusBadge = `<span class="badge">Opcional</span>`;
    if (typed.trim()) statusBadge = `<span class="badge ok">Será salva no Cofre</span>`;
    else if (info && info.source === "vault") statusBadge = `<span class="badge ok">No Cofre</span>`;
    else if (info && info.source === "env") statusBadge = `<span class="badge">Variável de ambiente</span>`;

    const modelBadge = probed
      ? probed.error
        ? `<span class="badge bad" title="${esc(probed.error)}">erro no probe</span>`
        : `<span class="badge ok">${probed.count} modelo(s)</span>`
      : "";

    return `<div class="setup-key-row">
      <div class="setup-key-meta">
        <div class="setup-key-head">
          <span class="setup-card-title">${esc(p.label)}</span>
          <span class="muted-xs mono">${esc(p.env)}</span>
          ${statusBadge}
          ${modelBadge}
        </div>
        <div class="muted-xs">${esc(p.hint)}</div>
      </div>
      <div class="setup-key-input-wrap">
        <input
          type="password"
          class="setup-key-input mono"
          data-setup-key="${esc(p.env)}"
          value="${esc(typed)}"
          autocomplete="new-password"
          spellcheck="false"
          ${wizard.vault.locked ? "disabled" : ""}
          placeholder="${info && info.source !== "missing" ? "já configurada — digite para substituir" : "cole sua chave aqui"}"
          aria-label="Chave ${esc(p.label)}"
        />
      </div>
    </div>`;
  }).join("");

  const customList = wizard.customKeys.map((ck, idx) => `<div class="setup-custom-item">
    <div class="setup-custom-fields">
      <input type="text" class="mini-input mono" data-custom-idx="${idx}" data-custom-field="env" value="${esc(ck.env)}" placeholder="NOME_DA_CHAVE" aria-label="Nome da chave" />
      <input type="url" class="mini-input mono" data-custom-idx="${idx}" data-custom-field="url" value="${esc(ck.url)}" placeholder="https://api.exemplo.com/v1 (opcional)" aria-label="URL base do router" />
      <input type="password" class="mini-input mono" data-custom-idx="${idx}" data-custom-field="value" value="${esc(ck.value)}" autocomplete="new-password" placeholder="valor da chave" aria-label="Valor da chave" />
    </div>
    <button type="button" class="icon-btn" data-setup-remove-custom="${idx}" title="Remover" aria-label="Remover chave personalizada">✕</button>
  </div>`).join("");

  return `<section class="setup-stage">
    <div class="setup-section-head">
      <div>
        <h3 class="setup-title">Chaves de API e descoberta</h3>
        <p class="setup-desc">Opcional — CLIs com assinatura não precisam de chave. Toda chave vai direto para o Cofre local e nunca para o <code class="mono">sweat.yaml</code>.</p>
      </div>
      <button type="button" class="btn btn-secondary sm" data-setup-probe-now ${wizard.probing || wizard.vault.locked ? "disabled" : ""}>${wizard.probing ? "Sondando…" : "Descobrir modelos (0 tokens)"}</button>
    </div>

    ${lockedBanner}

    <div class="setup-key-list">${rows}</div>

    <div class="setup-custom-block">
      ${customList}
      <button type="button" class="btn btn-ghost sm" data-setup-add-custom ${wizard.vault.locked ? "disabled" : ""}>+ Adicionar chave personalizada</button>
    </div>
    ${wizard.notice ? `<div class="setup-notice">${esc(wizard.notice)}</div>` : ""}
  </section>`;
}

function renderPrefs() {
  syncOrderWithSelections();
  const chainPreview = wizard.order.map((k) => describeOrderKey(k).title);
  const keysTotal = configuredKeyCount();

  return `<section class="setup-stage">
    <div class="setup-section-head">
      <div>
        <h3 class="setup-title">Perfil e modo de trabalho</h3>
        <p class="setup-desc">Escolha como os agentes devem se comportar por padrão ao abrir novas conversas.</p>
      </div>
    </div>

    <div class="setup-group">
      <div class="setup-group-title">Modo de aprovação</div>
      <div class="setup-choice-grid">
        ${MODES.map((m) => `<button type="button" class="setup-choice-card ${wizard.mode === m.id ? "is-selected" : ""}" data-setup-mode="${esc(m.id)}">
          <div class="setup-card-head">
            <span class="setup-card-title">${esc(m.title)}</span>
            <span class="badge ${wizard.mode === m.id ? "ok" : ""}">${esc(m.badge)}</span>
          </div>
          <p class="setup-choice-desc">${esc(m.desc)}</p>
        </button>`).join("")}
      </div>
    </div>

    <div class="setup-group">
      <div class="setup-group-title">Perfil de instruções padrão</div>
      <div class="setup-profile-grid">
        ${wizard.profiles.map((p) => `<button type="button" class="setup-choice-card ${wizard.profile === p.id ? "is-selected" : ""}" data-setup-profile="${esc(p.id)}">
          <div class="setup-card-head">
            <span class="setup-card-title">${esc(p.name || p.id)}</span>
            <span class="badge">${p.source === "custom" ? "seu" : "nativo"}</span>
          </div>
          <p class="setup-choice-desc">${esc(p.description || "Perfil de instruções para novas conversas.")}</p>
        </button>`).join("") || `<div class="setup-empty">Perfil padrão será usado.</div>`}
      </div>
    </div>

    <div class="setup-review-bar">
      <div class="setup-review-item"><span class="muted-xs">Failover</span><strong class="mono clip">${esc(chainPreview.join(" → ") || "Configurar depois")}</strong></div>
      <div class="setup-review-item"><span class="muted-xs">Chaves no cofre</span><strong>${keysTotal}</strong></div>
      <div class="setup-review-item"><span class="muted-xs">Modo</span><strong>${wizard.mode === "turbo" ? "Turbo" : "Ask"}</strong></div>
    </div>
  </section>`;
}

function render() {
  if (!wizard) return;
  const views = [renderWelcome, renderAgents, renderFailover, renderKeys, renderPrefs];
  const stepHtml = views[wizard.step]();
  const isLast = wizard.step === STEPS.length - 1;

  const footer = `<div class="setup-footer">
    <div class="setup-footer-left">
      ${wizard.step > 0 ? `<button type="button" class="btn btn-ghost" data-setup-nav="-1" ${wizard.busy ? "disabled" : ""}>Voltar</button>` : ""}
      <button type="button" class="btn btn-ghost" data-setup-skip ${wizard.busy ? "disabled" : ""}>Pular por agora</button>
    </div>
    <div class="setup-footer-right">
      ${wizard.error ? `<span class="setup-error" role="alert">${esc(wizard.error)}</span>` : ""}
      ${isLast
        ? `<button type="button" class="btn btn-primary" data-setup-finish ${wizard.busy ? "disabled" : ""}>${wizard.busy ? "Salvando…" : "Começar a usar"}</button>`
        : `<button type="button" class="btn btn-primary" data-setup-nav="1" ${wizard.busy ? "disabled" : ""}>Continuar</button>`}
    </div>
  </div>`;

  const root = $("modal-body");
  root.innerHTML = `<div class="setup-wizard">${renderProgress()}<div class="setup-body">${stepHtml}</div>${footer}</div>`;
  bindEvents(root);
}

function bindEvents(root) {
  root.querySelectorAll("[data-setup-jump]").forEach((btn) =>
    btn.addEventListener("click", () => {
      if (wizard.busy) return;
      const idx = Number(btn.dataset.setupJump);
      if (idx >= 0 && idx < STEPS.length) {
        wizard.error = "";
        wizard.step = idx;
        render();
      }
    })
  );

  const rescanBtn = root.querySelector("[data-setup-rescan]");
  if (rescanBtn) rescanBtn.addEventListener("click", () => loadWizardData(false));

  root.querySelectorAll("[data-setup-cli]").forEach((el) =>
    el.addEventListener("change", () => {
      const id = el.dataset.setupCli;
      if (el.checked) wizard.selectedClis.add(id);
      else wizard.selectedClis.delete(id);
      syncOrderWithSelections();
      wizard.error = "";
      render();
    })
  );

  root.querySelectorAll("[data-setup-llm]").forEach((el) =>
    el.addEventListener("change", () => {
      const kind = el.dataset.setupLlm;
      const srv = wizard.llms.find((s) => s.kind === kind);
      if (el.checked && srv && srv.models && srv.models.length) {
        const select = root.querySelector(`[data-setup-llm-model="${kind}"]`);
        wizard.selectedLocals.set(kind, (select && select.value) || srv.models[0]);
      } else {
        wizard.selectedLocals.delete(kind);
      }
      syncOrderWithSelections();
      wizard.error = "";
      render();
    })
  );

  root.querySelectorAll("[data-setup-llm-model]").forEach((el) =>
    el.addEventListener("change", () => {
      const kind = el.dataset.setupLlmModel;
      if (el.value) {
        wizard.selectedLocals.set(kind, el.value);
        syncOrderWithSelections();
        render();
      }
    })
  );

  root.querySelectorAll("[data-setup-move]").forEach((btn) =>
    btn.addEventListener("click", () => {
      const key = btn.dataset.setupMove;
      const dir = Number(btn.dataset.dir);
      const i = wizard.order.indexOf(key);
      const j = i + dir;
      if (i < 0 || j < 0 || j >= wizard.order.length) return;
      [wizard.order[i], wizard.order[j]] = [wizard.order[j], wizard.order[i]];
      render();
    })
  );

  root.querySelectorAll("[data-setup-key]").forEach((el) =>
    el.addEventListener("input", () => {
      wizard.keys[el.dataset.setupKey] = el.value;
    })
  );

  root.querySelectorAll("[data-custom-idx]").forEach((el) =>
    el.addEventListener("input", () => {
      const idx = Number(el.dataset.customIdx);
      if (wizard.customKeys[idx]) wizard.customKeys[idx][el.dataset.customField] = el.value;
    })
  );

  const addCustom = root.querySelector("[data-setup-add-custom]");
  if (addCustom) {
    addCustom.addEventListener("click", () => {
      wizard.customKeys.push({ env: "", url: "", value: "" });
      render();
    });
  }

  root.querySelectorAll("[data-setup-remove-custom]").forEach((btn) =>
    btn.addEventListener("click", () => {
      wizard.customKeys.splice(Number(btn.dataset.setupRemoveCustom), 1);
      render();
    })
  );

  const unlockBtn = root.querySelector("[data-setup-unlock]");
  if (unlockBtn) {
    unlockBtn.addEventListener("click", async () => {
      const pwd = ($("setup-vault-pwd") && $("setup-vault-pwd").value) || "";
      if (!pwd) {
        wizard.error = "Digite a senha do Cofre.";
        return render();
      }
      try {
        await api("/api/secrets/unlock", { body: { password: pwd } });
        const sec = await api("/api/secrets");
        wizard.secrets = sec.secrets || [];
        wizard.vault = sec.vault || { protected: true, locked: false };
        wizard.error = "";
        toast("Cofre desbloqueado");
        render();
      } catch (err) {
        wizard.error = err.message || "Senha incorreta";
        render();
      }
    });
  }

  const probeBtn = root.querySelector("[data-setup-probe-now]");
  if (probeBtn) probeBtn.addEventListener("click", probeEnteredKeys);

  root.querySelectorAll("[data-setup-mode]").forEach((btn) =>
    btn.addEventListener("click", () => {
      wizard.mode = btn.dataset.setupMode;
      render();
    })
  );

  root.querySelectorAll("[data-setup-profile]").forEach((btn) =>
    btn.addEventListener("click", () => {
      wizard.profile = btn.dataset.setupProfile;
      render();
    })
  );

  root.querySelectorAll("[data-setup-nav]").forEach((btn) =>
    btn.addEventListener("click", () => {
      const delta = Number(btn.dataset.setupNav);
      if (delta > 0 && wizard.step === 3) {
        const err = validateCustomKeys();
        if (err) {
          wizard.error = err;
          return render();
        }
      }
      wizard.error = "";
      wizard.step = Math.max(0, Math.min(STEPS.length - 1, wizard.step + delta));
      render();
    })
  );

  const skipBtn = root.querySelector("[data-setup-skip]");
  if (skipBtn) skipBtn.addEventListener("click", skipSetup);

  const finishBtn = root.querySelector("[data-setup-finish]");
  if (finishBtn) finishBtn.addEventListener("click", finishSetup);
}

function validateCustomKeys() {
  for (const ck of wizard.customKeys) {
    const env = ck.env.trim();
    const url = ck.url.trim();
    const val = ck.value.trim();
    if (!env && !url && !val) continue;
    if (!env || !/^[A-Za-z_][A-Za-z0-9_]*$/.test(env)) {
      return `Nome de chave inválido: "${env || "(vazio)"}" (use letras, números e _)`;
    }
    if (!val && !secretInfo(env)) {
      return `Informe o valor da chave ${env} ou remova a linha.`;
    }
    if (url && !/^https?:\/\//i.test(url)) {
      return `URL inválida para ${env}: deve começar com http:// ou https://`;
    }
  }
  return "";
}

async function saveKeysAndRouters() {
  const createdOrMatchedRouters = [];

  for (const p of KEY_PROVIDERS) {
    const val = (wizard.keys[p.env] || "").trim();
    if (!val) continue;
    await api("/api/secrets", { body: { name: p.env, value: val } });
    let rid = existingRouterFor(p.env, p.url);
    if (!rid) {
      rid = uniqueRouterId(p.routerId, p.url);
      await api("/api/config/router", { body: { id: rid, base_url: p.url, api_key_env: p.env } });
    }
    createdOrMatchedRouters.push(rid);
  }

  for (const ck of wizard.customKeys) {
    const env = ck.env.trim();
    const url = ck.url.trim();
    const val = ck.value.trim();
    if (!env) continue;
    if (val) {
      await api("/api/secrets", { body: { name: env, value: val } });
    }
    if (url) {
      let rid = existingRouterFor(env, url);
      if (!rid) {
        const baseName = env.replace(/_API_KEY$/i, "").replace(/_KEY$/i, "");
        rid = uniqueRouterId(baseName, url);
        await api("/api/config/router", { body: { id: rid, base_url: url, api_key_env: env } });
      }
      createdOrMatchedRouters.push(rid);
    }
  }

  return [...new Set(createdOrMatchedRouters)];
}

async function probeEnteredKeys() {
  if (wizard.probing || wizard.vault.locked) return;
  const err = validateCustomKeys();
  if (err) {
    wizard.error = err;
    return render();
  }
  wizard.probing = true;
  wizard.error = "";
  wizard.notice = "";
  render();
  try {
    await saveKeysAndRouters();
    await loadStatus();
    const sec = await api("/api/secrets").catch(() => null);
    if (sec) wizard.secrets = sec.secrets || wizard.secrets;
    // Clear typed secrets once persisted to vault so they aren't re-sent unnecessarily.
    wizard.keys = {};
    wizard.customKeys = wizard.customKeys.filter((c) => !c.value.trim());

    const { results } = await api("/api/probe", { body: {} });
    let totalModels = 0;
    for (const r of results || []) {
      const count = (r.models || []).length;
      totalModels += count;
      wizard.probedCounts[r.router_id] = { count, error: r.error || "" };
    }
    wizard.notice = results && results.length
      ? `${totalModels} modelo(s) descoberto(s) em ${results.length} router(s) sem gastar tokens.`
      : "Nenhum router configurado ainda. Cole uma chave acima para descobrir modelos.";
    await loadStatus();
    await loadModels();
  } catch (e) {
    wizard.error = e.message || "Falha ao descobrir modelos";
  } finally {
    wizard.probing = false;
    render();
  }
}

async function reloadWorkspaceAfterSetup() {
  await Promise.allSettled([
    loadStatus(),
    loadSessions(),
    loadProjects(),
    loadProfiles(),
    loadModels(),
  ]);
}

async function skipSetup() {
  if (wizard.busy) return;
  wizard.busy = true;
  wizard.error = "";
  render();
  try {
    await api("/api/setup", { body: { skip: true, profile: wizard.profile, mode: wizard.mode } });
    closeModal();
    await reloadWorkspaceAfterSetup();
    toast("Setup adiado", "Você pode rodar novamente em Configurações → Sistema.");
  } catch (err) {
    wizard.busy = false;
    wizard.error = err.message || "Não foi possível salvar o estado do Setup";
    render();
  }
}

async function finishSetup() {
  if (wizard.busy) return;
  const customErr = validateCustomKeys();
  if (customErr) {
    wizard.error = customErr;
    return render();
  }
  wizard.busy = true;
  wizard.error = "";
  render();
  try {
    // 1. Persist any newly typed API keys to local vault and create/reuse routers without duplicates.
    if (!wizard.vault.locked) {
      await saveKeysAndRouters();
    }

    // 2. Activate newly selected CLIs so their worker IDs exist before writing the chain.
    const activatedIds = new Map();
    for (const c of wizard.clis) {
      if (wizard.selectedClis.has(c.id)) {
        if (c.active && c.worker_id) {
          activatedIds.set(c.id, c.worker_id);
        } else {
          const res = await api("/api/detect-clis/activate", { body: { id: c.id } });
          activatedIds.set(c.id, res.worker_id || c.worker_id || c.id);
        }
      }
    }

    // 3. Connect selected local LLM servers with their chosen model.
    const localWorkerIds = new Map();
    for (const [kind, model] of wizard.selectedLocals.entries()) {
      const srv = wizard.llms.find((s) => s.kind === kind);
      if (!srv || !model) continue;
      const res = await api("/api/config/local-worker", {
        body: { kind, base_url: srv.base_url, model },
      });
      localWorkerIds.set(kind, res.worker_id || `local-${kind}`);
    }

    // 4. Resolve final ordered failover chain.
    syncOrderWithSelections();
    const chain = [];
    for (const key of wizard.order) {
      let wid = "";
      if (key.startsWith("cli:")) wid = activatedIds.get(key.slice(4)) || "";
      else if (key.startsWith("local:")) wid = localWorkerIds.get(key.slice(6)) || "";
      else if (key.startsWith("worker:")) wid = key.slice(7);
      if (wid && !chain.includes(wid)) chain.push(wid);
    }

    // 5. Commit setup in one atomic manifest update.
    await api("/api/setup", {
      body: { chain, profile: wizard.profile, mode: wizard.mode },
    });

    prefs.set("profile", wizard.profile);
    prefs.set("mode", wizard.mode);

    wizard.busy = false;
    closeModal();
    await reloadWorkspaceAfterSetup();

    const modeEl = $("composer-mode");
    if (modeEl) {
      modeEl.value = wizard.mode;
      modeEl.dispatchEvent(new Event("change"));
    }
    const profEl = $("composer-profile");
    if (profEl && wizard.profile) {
      profEl.value = wizard.profile;
      profEl.dispatchEvent(new Event("change"));
    }

    toast("Setup concluído", chain.length ? `Failover: ${chain.join(" → ")}` : "Pronto para usar");

    // 6. Background zero-token probe so newly added router models populate the chat picker.
    api("/api/probe", { body: {} })
      .then(() => Promise.allSettled([loadStatus(), loadModels()]))
      .catch(() => {});
  } catch (err) {
    wizard.busy = false;
    wizard.error = err.message || "Falha ao salvar o Setup";
    render();
  }
}
