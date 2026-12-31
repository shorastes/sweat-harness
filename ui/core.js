// Shared helpers: state, HTTP, rendering primitives and the delegated action registry.

import { tr } from "/i18n.js";

export const $ = (id) => document.getElementById(id);

export const state = {
  status: null,
  sessions: [],
  projects: [], // folders opened as projects (Codex-style)
  session: null, // full record of the open conversation
  activeSessionId: null,
  profiles: [],
  models: { routers: {}, local: [] },
  telemetry: [],
  images: [],
  files: [],
  diff: null,
  swarms: [],
  runs: new Map(), // run_id -> live run
  traces: new Map(), // assistant message id -> segments captured while it streamed
  queue: new Map(), // session_id -> prompts waiting for the current run
  latestContext: null,
  swarmMode: false,
  previewFilePath: null,
  slashItems: [],
  slashIndex: 0,
};

export const manifest = () => (state.status && state.status.manifest) || {};
export const workers = () => manifest().workers || {};
export const routers = () => manifest().routers || {};
export const imageWorkers = () =>
  Object.fromEntries(Object.entries(manifest().image_workers || {}).filter(([k]) => k !== "default"));

export function esc(s) {
  return String(s ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

export function relTime(ms) {
  if (!ms) return "";
  const min = Math.floor(Math.max(0, Date.now() - ms) / 60000);
  if (min < 1) return tr("now", "agora");
  if (min < 60) return `${min}m`;
  if (min < 1440) return `${Math.floor(min / 60)}h`;
  return `${Math.floor(min / 1440)}d`;
}

export function toast(title, detail = "", ok = true) {
  const el = document.createElement("div");
  el.className = `toast ${ok ? "ok" : ""}`;
  el.setAttribute("role", ok ? "status" : "alert");
  el.innerHTML = `<div class="toast-title">${esc(title)}</div>${
    detail ? `<div class="toast-detail mono">${esc(detail)}</div>` : ""
  }`;
  $("toast-root").appendChild(el);
  setTimeout(() => el.remove(), ok ? 4200 : 8000);
}

let apiToken = null;
let tokenPromise = null;

export function currentToken() {
  return apiToken || "";
}

export function resetSessionToken() {
  apiToken = null;
  tokenPromise = null;
}

/** The per-launch token the server hands to the local UI; other origins never receive it. */
export async function sessionToken(forceRefresh = false) {
  if (forceRefresh) {
    apiToken = null;
    tokenPromise = null;
  }
  if (apiToken !== null && apiToken !== "") return apiToken;
  if (!tokenPromise) {
    tokenPromise = fetch("/api/auth/token", { cache: "no-store" })
      .then((resp) => (resp.ok ? resp.json() : {}))
      .catch(() => ({}))
      .then((data) => {
        apiToken = data.token || "";
        return apiToken;
      })
      .finally(() => {
        tokenPromise = null;
      });
  }
  return tokenPromise;
}

export async function api(path, opts = {}) {
  const send = async (forceToken) => {
    const init = {
      method: opts.method || (opts.body === undefined ? "GET" : "POST"),
      cache: "no-store",
      headers: { Authorization: "Bearer " + (await sessionToken(forceToken)) },
    };
    if (opts.body !== undefined) {
      init.headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(opts.body);
    }
    return fetch(path, init);
  };
  let resp;
  try {
    resp = await send(false);
    // If the sidecar restarted with a new per-launch token, refresh once and retry transparently.
    if (resp.status === 401) {
      resp = await send(true);
    }
  } catch {
    throw new Error(tr("Sweat Harness is not responding", "o Sweat Harness não está respondendo"));
  }
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok || (data.ok === false && !opts.raw)) {
    const err = new Error(data.error || `HTTP ${resp.status}`);
    err.status = resp.status;
    throw err;
  }
  return data;
}

export function newRunId() {
  const rnd = crypto.getRandomValues(new Uint32Array(2));
  return `run_${Date.now().toString(16)}_${rnd[0].toString(16)}${rnd[1].toString(16)}`;
}

export async function copyText(text, label = tr("Copied", "Copiado")) {
  try {
    await navigator.clipboard.writeText(text);
    toast(label);
  } catch {
    toast(tr("Could not copy", "Não foi possível copiar"), text, false);
  }
}

// Per-viewer conveniences only; the app must work when storage is blocked.
export const prefs = {
  get(key, fallback) {
    try {
      return localStorage.getItem(`sweat.${key}`) ?? fallback;
    } catch {
      return fallback;
    }
  },
  set(key, value) {
    try {
      localStorage.setItem(`sweat.${key}`, value);
    } catch {
      /* storage unavailable */
    }
  },
};

// ---- Markdown (small GitHub-flavoured subset; everything is escaped first) ----

function inlineMd(s) {
  return s
    .split(/(`[^`]+`)/)
    .map((part) => {
      if (part.length > 2 && part.startsWith("`") && part.endsWith("`")) {
        return `<code>${esc(part.slice(1, -1))}</code>`;
      }
      return esc(part)
        .replace(/\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/g, '<a href="$2" target="_blank" rel="noopener noreferrer">$1</a>')
        .replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>")
        .replace(/(^|[^\w*])\*([^*\s][^*]*)\*/g, "$1<em>$2</em>");
    })
    .join("");
}

export function renderMarkdown(raw) {
  const lines = String(raw || "").replace(/\r\n/g, "\n").split("\n");
  let html = "";
  let list = null;
  const closeList = () => {
    if (list) html += `</${list}>`;
    list = null;
  };
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const t = line.trim();
    const fence = t.match(/^(`{3,}|~{3,})\s*([\w+-]*)/);
    if (fence) {
      closeList();
      const code = [];
      // An unterminated fence is normal while streaming.
      for (i++; i < lines.length && !lines[i].trim().startsWith(fence[1]); i++) code.push(lines[i]);
      html += `<div class="code-wrap"><button class="code-copy" data-act="copy-code" title="${tr("Copy code", "Copiar código")}">${tr("Copy", "Copiar")}</button><pre><code class="lang-${esc(fence[2])}">${esc(code.join("\n"))}</code></pre></div>`;
      continue;
    }
    if (t.startsWith("|") && /^\|?[\s:|-]+\|[\s:|-]*$/.test((lines[i + 1] || "").trim()) && lines[i + 1].includes("-")) {
      closeList();
      const cells = (row) => row.trim().replace(/^\||\|$/g, "").split("|").map((c) => inlineMd(c.trim()));
      html += `<div class="table-wrap"><table><thead><tr>${cells(t).map((c) => `<th>${c}</th>`).join("")}</tr></thead><tbody>`;
      for (i += 2; i < lines.length && lines[i].trim().startsWith("|"); i++) {
        html += `<tr>${cells(lines[i]).map((c) => `<td>${c}</td>`).join("")}</tr>`;
      }
      i--;
      html += "</tbody></table></div>";
      continue;
    }
    const heading = t.match(/^(#{1,6})\s+(.*)/);
    if (heading) {
      closeList();
      const lvl = Math.min(heading[1].length, 4);
      html += `<h${lvl}>${inlineMd(heading[2])}</h${lvl}>`;
      continue;
    }
    const item = t.match(/^(?:[-*+]|(\d+)[.)])\s+(.*)/);
    if (item) {
      const kind = item[1] ? "ol" : "ul";
      if (list !== kind) {
        closeList();
        html += kind === "ol" ? `<ol start="${Number(item[1])}">` : "<ul>";
        list = kind;
      }
      const depth = Math.min(Math.floor(line.search(/\S/) / 2), 4);
      html += `<li${depth ? ` style="margin-left:${depth * 14}px"` : ""}>${inlineMd(item[2])}</li>`;
      continue;
    }
    if (!t) {
      // A blank line between numbered items must not restart the list.
      if (list && !/^\s*(?:[-*+]|\d+[.)])\s/.test(lines[i + 1] || "")) closeList();
      continue;
    }
    closeList();
    if (/^(-{3,}|\*{3,}|_{3,})$/.test(t)) html += "<hr />";
    else if (t.startsWith(">")) html += `<blockquote>${inlineMd(t.replace(/^>\s?/, ""))}</blockquote>`;
    else html += `<p>${inlineMd(line)}</p>`;
  }
  closeList();
  return html;
}

export function renderDiff(raw) {
  let curFile = "";
  let newLine = 0;
  return String(raw || "")
    .split("\n")
    .map((line) => {
      if (line.startsWith("+++ b/")) {
        curFile = line.slice(6).trim();
        return `<span class="diff-file-hdr">${esc(line)}</span>`;
      }
      if (line.startsWith("@@")) {
        const m = line.match(/\+(\d+)/);
        if (m) newLine = Number(m[1]) - 1;
        return `<span class="diff-hunk">${esc(line)}</span>`;
      }
      const isAdd = line.startsWith("+") && !line.startsWith("+++");
      const isDel = line.startsWith("-") && !line.startsWith("---");
      if (isAdd || (!isDel && curFile && !line.startsWith("diff ") && !line.startsWith("index ") && !line.startsWith("---"))) {
        newLine++;
      }
      const cls = isAdd ? "diff-add" : isDel ? "diff-del" : "";
      if (curFile && (isAdd || isDel || line.startsWith(" "))) {
        const ln = Math.max(1, newLine);
        return `<span class="diff-line ${cls}" data-act="diff-comment-line" data-file="${esc(curFile)}" data-line="${ln}" data-text="${esc(line.slice(0, 220))}" title="Click to comment on ${esc(curFile)}:${ln}">${esc(line)}</span>`;
      }
      return cls ? `<span class="${cls}">${esc(line)}</span>` : esc(line);
    })
    .join("\n");
}

export const imageUrl = (path) => {
  const tok = currentToken();
  return `/api/image-file?path=${encodeURIComponent(path)}${tok ? `&token=${encodeURIComponent(tok)}` : ""}`;
};

export const options = (items, selected) =>
  items
    .map(([value, label]) => `<option value="${esc(value)}"${value === (selected ?? "") ? " selected" : ""}>${esc(label)}</option>`)
    .join("");

// ---- Actions: any element with data-act="name" runs actions[name](element, event) ----

export const actions = {};

/** Runs an async handler with the button disabled and errors shown as a toast. */
export async function busy(el, fn) {
  if (el && el.disabled) return;
  if (el) {
    el.disabled = true;
    el.classList.add("is-busy");
  }
  try {
    return await fn();
  } catch (err) {
    toast(tr("Something went wrong", "Não deu certo"), err.message, false);
  } finally {
    if (el) {
      el.disabled = false;
      el.classList.remove("is-busy");
    }
  }
}

document.addEventListener("click", (ev) => {
  const el = ev.target.closest("[data-act]");
  if (!el || el.disabled) return;
  const fn = actions[el.dataset.act];
  if (!fn) return;
  // Destructive buttons ask for a second click instead of a blocking dialog.
  if (el.dataset.confirm && !el.classList.contains("armed")) {
    const label = el.innerHTML;
    el.classList.add("armed");
    el.textContent = el.dataset.confirm;
    setTimeout(() => {
      el.classList.remove("armed");
      if (el.isConnected) el.innerHTML = label;
    }, 3000);
    return;
  }
  busy(el.tagName === "BUTTON" ? el : null, () => fn(el, ev));
});

document.addEventListener("change", (ev) => {
  const el = ev.target.closest("[data-change]");
  const fn = el && actions[el.dataset.change];
  if (fn) busy(null, () => fn(el, ev));
});

actions["copy-code"] = (el) => copyText(el.parentElement.querySelector("code").textContent, tr("Code copied", "Código copiado"));

// ---- Modal ----

let lastFocus = null;

export function openModal(title, html, wide = false) {
  if ($("modal-backdrop").hidden) lastFocus = document.activeElement;
  $("modal-title").textContent = title;
  $("modal-body").innerHTML = html;
  $("modal-dialog").classList.toggle("wide", wide);
  $("modal-backdrop").hidden = false;
  const first = $("modal-body").querySelector("input:not([type=checkbox]), textarea");
  if (first && !wide) first.focus();
}

export function closeModal() {
  if ($("modal-backdrop").hidden) return;
  $("modal-backdrop").hidden = true;
  // Typed secrets must not linger in the DOM.
  $("modal-body").innerHTML = "";
  if (lastFocus && lastFocus.isConnected) lastFocus.focus();
}

export const modalOpen = () => !$("modal-backdrop").hidden;

actions["close-modal"] = closeModal;

/** Reads every [name] inside `root`: checkboxes as booleans, data-list as arrays, numbers as numbers. */
export function readForm(root) {
  const out = {};
  root.querySelectorAll("[name]").forEach((el) => {
    if (el.type === "checkbox") out[el.name] = el.checked;
    else if (el.dataset.list) out[el.name] = el.value.split("\n").map((s) => s.trim()).filter(Boolean);
    else if (el.type === "number") out[el.name] = el.value === "" ? null : Number(el.value);
    else out[el.name] = el.value.trim();
  });
  return out;
}

export function field(label, control, hint = "") {
  return `<label class="field"><span class="field-label">${esc(label)}</span>${control}${
    hint ? `<span class="field-hint">${esc(hint)}</span>` : ""
  }</label>`;
}

export function check(name, label, checked, attrs = "") {
  return `<label class="check"><input type="checkbox" name="${esc(name)}" ${checked ? "checked" : ""} ${attrs} /><span>${esc(label)}</span></label>`;
}
