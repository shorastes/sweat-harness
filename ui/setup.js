// First-run Setup wizard: agents, failover order, keys/models, profile and mode.

import { $, state, esc, toast, api, options, openModal, closeModal, prefs } from "/core.js";
import { loadStatus, loadProfiles } from "/app.js";

const KEY_NAMES = ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "OPENROUTER_API_KEY", "GROQ_API_KEY", "DEEPSEEK_API_KEY", "GEMINI_API_KEY"];
const ROUTER_DEFAULTS = {
  "OPENAI_API_KEY": ["openai", "https://api.openai.com/v1"],
  "ANTHROPIC_API_KEY": ["anthropic", "https://api.anthropic.com/v1"],
  "OPENROUTER_API_KEY": ["openrouter", "https://openrouter.ai/api/v1"],
  "GROQ_API_KEY": ["groq", "https://api.groq.com/openai/v1"],
  "DEEPSEEK_API_KEY": ["deepseek", "https://api.deepseek.com/v1"],
  "GEMINI_API_KEY": ["gemini", "https://generativelanguage.googleapis.com/v1beta/openai"],
};

let wizard = null;

export function openSetup() {
  wizard = { step: 0, clis: [], selected: new Set(), order: [], keys: {}, profile: "", mode: prefs.get("mode", "ask"), busy: false, error: "" };
  openModal("Setup", `<div class="muted-xs">Carregando os agentes instalados…</div>`, true);
  Promise.all([
    api("/api/detect-clis").catch(() => ({ clis: [] })),
    api("/api/local-llms").catch(() => ({ servers: [] })),
    api("/api/profiles").catch(() => ({ profiles: [] })),
    api("/api/secrets").catch(() => ({ secrets: [] })),
  ]).then(([det, llm, prof, sec]) => {
    wizard.clis = (det.clis || []).map((c) => ({ ...c }));
    wizard.llms = (llm.servers || []).filter((s) => s.up && s.models.length);
    wizard.profiles = prof.profiles || [];
    wizard.secrets = sec.secrets || [];
    const chain = (state.status && state.status.manifest.routing.default_chain) || [];
    for (const c of wizard.clis) {
      if (c.active) wizard.selected.add(c.id);
    }
    // Default order: the existing chain order first (by worker), then the rest.
    const byWorker = {};
    for (const c of wizard.clis) byWorker[c.worker_id || `cli:${c.id}`] = c.id;
    wizard.order = chain.map((w) => byWorker[w]).filter(Boolean);
    for (const c of wizard.clis) if (wizard.selected.has(c.id) && !wizard.order.includes(c.id)) wizard.order.push(c.id);
    wizard.profile = prof.profiles && prof.profiles.length ? prof.profiles[0].id : "default-coder";
    render();
  });
}

function selectedAgents() {
  return wizard.order.filter((id) => wizard.selected.has(id));
}

function render() {
  const clis = wizard.clis;
  const steps = ["Boas-vindas", "Agentes", "Ordem do failover", "Chaves e modelos", "Perfil e modo"];
  const head = `<div class="setup-steps">${steps.map((s, i) => `<span class="setup-step ${i === wizard.step ? "is-current" : ""} ${i < wizard.step ? "is-done" : ""}">${i + 1}. ${esc(s)}</span>`).join("")}</div>`;
  let body = "";
  if (wizard.step === 0) {
    body = `<div class="modal-card"><p>O Sweat Harness orquestra os agentes de código que você já usa — CLIs com a sua assinatura, modelos via API key e servidores locais (Ollama…) — e troca de um para o outro automaticamente quando um falha.</p>
      <p>Em 4 passos rápidos escolhemos quem você quer conectar, a ordem do failover, suas chaves e o jeito de trabalhar. Você pode mudar tudo depois em Configurações.</p></div>`;
  } else if (wizard.step === 1) {
    const list = clis.length ? clis.map((c) => {
      const on = wizard.selected.has(c.id);
      return `<label class="item-row setup-agent"><input type="checkbox" data-setup-agent="${esc(c.id)}" ${on ? "checked" : ""} />
        <div class="item-main"><div><span class="strong">${esc(c.label)}</span> <span class="muted-xs mono">${esc(c.version || "")}</span></div>
        <div class="muted-xs mono clip">${esc(c.path || c.command)}</div></div></label>`;
    }).join("") : `<div class="muted-xs">Nenhum CLI conhecido foi encontrado no PATH. Você pode conectar chaves ou um LLM local nos próximos passos.</div>`;
    const llms = wizard.llms.length ? `<div class="group-label">Servidores locais rodando</div>${wizard.llms.map((s) => `<div class="muted-xs">${esc(s.label)} — ${esc(s.models.slice(0, 4).join(", "))}</div>`).join("")}` : "";
    body = `<div class="modal-card"><div class="muted-xs">Marque os agentes que você quer conectar. Os que você não marcar ficam desligados.</div>${list}${llms}</div>`;
  } else if (wizard.step === 2) {
    const sel = selectedAgents();
    body = `<div class="modal-card">${sel.length ? `<div class="muted-xs">O primeiro é quem responde primeiro. Se ele falhar ou ficar sem cota, o próximo continua de onde ele parou.</div>${sel.map((id, i) => {
      const c = clis.find((x) => x.id === id);
      return `<div class="chain-row"><span class="muted-xs mono">${i + 1}</span><span class="mono strong">${esc(id)}</span><span class="muted-xs">${esc((c && c.label) || "")}</span>
        <span class="item-actions"><button type="button" class="icon-btn" data-setup-move="${esc(id)}" data-d="-1" ${i ? "" : "disabled"}>↑</button><button type="button" class="icon-btn" data-setup-move="${esc(id)}" data-d="1" ${i < sel.length - 1 ? "" : "disabled"}>↓</button></span></div>`;
    }).join("")}` : `<div class="muted-xs">Nenhum agente marcado no passo anterior. Volte e escolha pelo menos um.</div>`}</div>`;
  } else if (wizard.step === 3) {
    const known = wizard.secrets.map((s) => s.name);
    const keyRows = KEY_NAMES.map((k) => `<div class="chain-row"><span class="mono">${esc(k)}</span><input class="mini-input mono" type="password" autocomplete="off" placeholder="${known.includes(k) ? "salva no cofre — deixe em branco" : "cole a chave (fica no cofre local)"}" data-setup-key="${esc(k)}" /></div>`).join("");
    body = `<div class="modal-card"><div class="muted-xs">As chaves ficam só neste computador (cofre local) e nunca vão para o sweat.yaml. Deixe em branco as que não usa.</div>${keyRows}
      <div class="muted-xs">Ao salvar, criamos um router por chave preenchida e descobrimos os modelos disponíveis (sem gastar tokens). Ainda pode adicionar Ollama/LLM local depois em Configurações → Routers.</div></div>`;
  } else {
    body = `<div class="modal-card">
      <label class="field"><span class="field-label">Perfil de instruções</span><select id="setup-profile">${options(wizard.profiles.map((p) => [p.id, p.name || p.id]), wizard.profile)}</select></label>
      <label class="field"><span class="field-label">Modo</span><select id="setup-mode">${options([["ask", "Ask — pede aprovação antes de agir"], ["turbo", "Turbo — executa sem perguntar"]], wizard.mode)}</select></label>
      <div class="muted-xs">Tudo isso pode ser mudado depois em Configurações, inclusive a ordem do failover.</div></div>`;
  }
  const nav = `<div class="btn-row setup-nav">
      ${wizard.step > 0 ? `<button type="button" class="btn btn-ghost" data-setup-nav="-1">Voltar</button>` : `<button type="button" class="btn btn-ghost" data-setup-skip>Pular por agora</button>`}
      ${wizard.step < 4 ? `<button type="button" class="btn btn-primary" data-setup-nav="1">Continuar</button>` : `<button type="button" class="btn btn-primary" data-setup-finish ${wizard.busy ? "disabled" : ""}>${wizard.busy ? "Salvando…" : "Começar a usar"}</button>`}
    </div>`;
  $("modal-body").innerHTML = `<div class="setup-wizard">${head}${body}${wizard.error ? `<div class="muted-xs bad">${esc(wizard.error)}</div>` : ""}${nav}</div>`;
  $("modal-body").querySelectorAll("[data-setup-agent]").forEach((el) => el.addEventListener("change", () => {
    const id = el.dataset.setupAgent;
    if (el.checked) { wizard.selected.add(id); if (!wizard.order.includes(id)) wizard.order.push(id); }
    else { wizard.selected.delete(id); wizard.order = wizard.order.filter((x) => x !== id); }
  }));
  $("modal-body").querySelectorAll("[data-setup-move]").forEach((el) => el.addEventListener("click", () => {
    const id = el.dataset.setupMove;
    const i = wizard.order.indexOf(id);
    const j = i + Number(el.dataset.d);
    if (i < 0 || j < 0 || j >= wizard.order.length) return;
    [wizard.order[i], wizard.order[j]] = [wizard.order[j], wizard.order[i]];
    render();
  }));
  $("modal-body").querySelectorAll("[data-setup-key]").forEach((el) => el.addEventListener("input", () => { wizard.keys[el.dataset.setupKey] = el.value; }));
  const prof = $("setup-profile"); if (prof) prof.addEventListener("change", () => { wizard.profile = prof.value; });
  const mode = $("setup-mode"); if (mode) mode.addEventListener("change", () => { wizard.mode = mode.value; });
  const navBtns = $("modal-body").querySelectorAll("[data-setup-nav]");
  navBtns.forEach((el) => el.addEventListener("click", () => {
    const d = Number(el.dataset.setupNav);
    if (d > 0 && wizard.step === 1 && selectedAgents().length === 0 && wizard.llms.length === 0 && Object.values(wizard.keys).every((v) => !v.trim())) {
      wizard.error = "Escolha pelo menos um agente para conectar (ou pule o Setup).";
      return render();
    }
    wizard.error = "";
    wizard.step = Math.max(0, Math.min(4, wizard.step + d));
    render();
  }));
  const skip = $("modal-body").querySelector("[data-setup-skip]");
  if (skip) skip.addEventListener("click", async () => {
    await api("/api/setup", { body: { chain: selectedAgents(), profile: wizard.profile, mode: wizard.mode } }).catch(() => {});
    closeModal();
  });
  const fin = $("modal-body").querySelector("[data-setup-finish]");
  if (fin) fin.addEventListener("click", finish);
}

async function finish() {
  if (wizard.busy) return;
  wizard.busy = true;
  wizard.error = "";
  render();
  try {
    // 1) Keys → vault, then a router per key + probe (models appear right away).
    for (const [name, value] of Object.entries(wizard.keys)) {
      const v = (value || "").trim();
      if (!v) continue;
      await api("/api/secrets", { body: { name, value: v } });
      const [rid, url] = ROUTER_DEFAULTS[name] || [name.toLowerCase(), ""];
      if (url) {
        await api("/api/config/router", { body: { id: rid, base_url: url, api_key_env: name } }).catch(() => {});
      }
    }
    for (const c of wizard.clis) {
      if (wizard.selected.has(c.id) && !c.active) {
        await api("/api/detect-clis/activate", { body: { id: c.id } }).catch(() => {});
      }
    }
    const chain = selectedAgents().map((id) => (wizard.clis.find((c) => c.id === id) || {}).worker_id || id);
    await api("/api/setup", { body: { chain, profile: wizard.profile, mode: wizard.mode } });
    prefs.set("profile", wizard.profile);
    prefs.set("mode", wizard.mode);
    wizard.busy = false;
    closeModal();
    toast("Setup concluído", `Failover: ${chain.join(" → ") || "vazio"}`);
    await loadStatus();
    await loadProfiles();
    const sel = $("composer-mode");
    if (sel) sel.value = wizard.mode;
    // Probe the routers just created so the model picker in the chat fills up.
    api("/api/probe", { body: {} }).then(() => loadStatus()).catch(() => {});
  } catch (err) {
    wizard.busy = false;
    wizard.error = err.message || "Falha ao salvar o Setup";
    render();
  }
}
