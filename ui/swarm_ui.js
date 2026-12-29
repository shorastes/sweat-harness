// Pixel-art Bat Swarm Studio UI — inspired by Antigravity's Overview / Board / Members / Graph pane,
// customized with gothic obsidian + crimson pixel-art bats ("The Colony").

import { $, state, manifest, workers, esc, relTime, api, renderMarkdown, renderDiff, actions, openModal, closeModal } from "/core.js";
import { tr, onLangChange } from "/i18n.js";

export function formatUsd(usd) {
  const n = Number(usd || 0);
  if (!Number.isFinite(n) || n <= 0) return "$0.00";
  if (n < 0.0001) return "<$0.0001";
  if (n < 0.01) return `$${n.toFixed(4)}`;
  if (n < 1) return `$${n.toFixed(3)}`;
  return `$${n.toFixed(2)}`;
}

// 16x16 pixel-art bat avatars with crispEdges, dark patterned cell tile background,
// crimson glowing eyes, and optional golden crown for the Coordinator bat!
const BAT_PALETTES = [
  { name: "crimson", wing: "#991b1b", wingHi: "#dc2626", body: "#27141a", bodyHi: "#4c1d29", eye: "#fb7185", fang: "#f8fafc" },
  { name: "amethyst", wing: "#5b21b6", wingHi: "#7c3aed", body: "#1e162e", bodyHi: "#3b235a", eye: "#f43f5e", fang: "#f8fafc" },
  { name: "teal", wing: "#115e59", wingHi: "#14b8a6", body: "#132226", bodyHi: "#1f3a40", eye: "#fda4af", fang: "#f8fafc" },
  { name: "amber", wing: "#92400e", wingHi: "#d97706", body: "#261b12", bodyHi: "#422c1a", eye: "#fb7185", fang: "#f8fafc" },
  { name: "cobalt", wing: "#1e40af", wingHi: "#3b82f6", body: "#141b2d", bodyHi: "#243252", eye: "#f43f5e", fang: "#f8fafc" },
  { name: "emerald", wing: "#065f46", wingHi: "#10b981", body: "#12241d", bodyHi: "#1d3d31", eye: "#fda4af", fang: "#f8fafc" },
];

const COORDINATOR_PALETTE = {
  wing: "#7f1d1d",
  wingHi: "#e11d48",
  body: "#1f1624",
  bodyHi: "#3a233d",
  eye: "#ff2d55",
  fang: "#ffffff",
  crown: "#fbbf24",
  crownHi: "#fef08a",
};

/** Renders a crisp pixel-art SVG bat inside a dark gothic-grid tile (like the bee tile, but bats!). */
export function batAvatarSvg({ coordinator = false, index = 0, size = 48, animated = false, status = "idle" } = {}) {
  const p = coordinator ? COORDINATOR_PALETTE : BAT_PALETTES[Math.abs(index) % BAT_PALETTES.length];
  const uid = `bg_${coordinator ? "c" : index}_${size}_${Math.floor(Math.random() * 1e5)}`;
  const cls = [
    "bat-tile",
    animated ? "is-flying" : "",
    status === "failed" || status === "rate_limited" ? "is-error" : "",
    status === "completed" || status === "merged" ? "is-done" : "",
  ].filter(Boolean).join(" ");

  const crownPixels = coordinator
    ? `<rect x="6" y="2" width="1" height="2" fill="${p.crown}"/>
       <rect x="8" y="1" width="1" height="3" fill="${p.crownHi}"/>
       <rect x="10" y="2" width="1" height="2" fill="${p.crown}"/>
       <rect x="6" y="3" width="5" height="1" fill="${p.crown}"/>`
    : "";

  return `<span class="${cls}" style="width:${size}px;height:${size}px" aria-hidden="true">
    <svg viewBox="0 0 16 16" width="${size}" height="${size}" shape-rendering="crispEdges" xmlns="http://www.w3.org/2000/svg">
      <defs>
        <pattern id="${uid}" width="4" height="4" patternUnits="userSpaceOnUse">
          <path d="M2 0 L4 2 L2 4 L0 2 Z" fill="none" stroke="rgba(255,255,255,0.06)" stroke-width="0.5"/>
        </pattern>
      </defs>
      <rect x="0" y="0" width="16" height="16" rx="3" fill="#151419"/>
      <rect x="0" y="0" width="16" height="16" rx="3" fill="url(#${uid})"/>
      <g class="bat-sprite">
        ${crownPixels}
        <!-- Pointed pixel ears -->
        <rect x="6" y="4" width="1" height="2" fill="${p.bodyHi}"/>
        <rect x="10" y="4" width="1" height="2" fill="${p.bodyHi}"/>
        <!-- Left wing -->
        <rect x="1" y="6" width="2" height="1" fill="${p.wingHi}"/>
        <rect x="1" y="7" width="4" height="2" fill="${p.wing}"/>
        <rect x="2" y="6" width="3" height="1" fill="${p.wingHi}"/>
        <rect x="2" y="9" width="3" height="1" fill="${p.wing}"/>
        <rect x="1" y="9" width="1" height="1" fill="${p.wingHi}"/>
        <rect x="3" y="10" width="1" height="1" fill="${p.wing}"/>
        <!-- Right wing -->
        <rect x="13" y="6" width="2" height="1" fill="${p.wingHi}"/>
        <rect x="11" y="7" width="4" height="2" fill="${p.wing}"/>
        <rect x="11" y="6" width="3" height="1" fill="${p.wingHi}"/>
        <rect x="11" y="9" width="3" height="1" fill="${p.wing}"/>
        <rect x="14" y="9" width="1" height="1" fill="${p.wingHi}"/>
        <rect x="12" y="10" width="1" height="1" fill="${p.wing}"/>
        <!-- Head & body -->
        <rect x="6" y="5" width="5" height="5" fill="${p.body}"/>
        <rect x="5" y="6" width="7" height="4" fill="${p.body}"/>
        <rect x="6" y="6" width="5" height="1" fill="${p.bodyHi}"/>
        <rect x="6" y="10" width="5" height="2" fill="${p.body}"/>
        <rect x="7" y="12" width="3" height="1" fill="${p.bodyHi}"/>
        <!-- Crimson glowing eyes -->
        <rect x="6" y="7" width="1" height="1" fill="${p.eye}"/>
        <rect x="10" y="7" width="1" height="1" fill="${p.eye}"/>
        <!-- Tiny white fangs -->
        <rect x="7" y="9" width="1" height="1" fill="${p.fang}"/>
        <rect x="9" y="9" width="1" height="1" fill="${p.fang}"/>
        <!-- Tiny feet -->
        <rect x="7" y="13" width="1" height="1" fill="${p.wingHi}"/>
        <rect x="9" y="13" width="1" height="1" fill="${p.wingHi}"/>
      </g>
    </svg>
  </span>`;
}

// ---- Colony View State ----

let viewState = {
  open: false,
  tab: "overview", // "overview" | "board" | "members" | "graph"
  selectedSwarmId: null, // null = live swarm if running, else latest saved swarm
  expandedTasks: false,
  selectedLaneId: null,
};

onLangChange(() => {
  if (viewState.open) renderColonyModal();
});

function liveSwarmRun() {
  return [...state.runs.values()].find((r) => r.kind === "swarm") || null;
}

function resolveSwarmModel() {
  const live = liveSwarmRun();
  if (viewState.selectedSwarmId === "__live__" && live) {
    return buildLiveModel(live);
  }
  if (viewState.selectedSwarmId) {
    const found = (state.swarms || []).find((s) => s.swarm_id === viewState.selectedSwarmId);
    if (found) return buildSavedModel(found);
  }
  if (live) return buildLiveModel(live);
  if (state.swarms && state.swarms.length) return buildSavedModel(state.swarms[0]);
  return null;
}

function buildLiveModel(run) {
  const lanes = [...run.lanes.entries()].map(([id, l], idx) => ({
    id,
    title: l.title || id,
    worker: l.worker || "worker",
    model: l.model || "",
    status: l.status || "working",
    detail: l.tool || (l.text || "").slice(-140) || tr("Working in isolated worktree…", "Trabalhando em worktree isolado…"),
    output: l.text || "",
    git_diff: "",
    tokens: 0,
    cost_usd: 0,
    elapsed_ms: 0,
    review: null,
    index: idx,
  }));
  const done = lanes.filter((l) => ["completed", "merged"].includes(l.status)).length;
  const failed = lanes.filter((l) => ["failed", "rate_limited", "cancelled"].includes(l.status)).length;
  const running = Math.max(lanes.length - done - failed, 0);
  return {
    isLive: true,
    runId: run.run_id,
    swarmId: run.swarm_id || "__live__",
    title: run.prompt || tr("Active Bat Swarm", "Swarm de Morcegos Ativo"),
    orchestrator: run.orchestrator || (manifest().swarm && manifest().swarm.orchestrator) || "coordinator",
    status: "live",
    isolation: (manifest().swarm && manifest().swarm.isolation) || "git-worktree",
    mergeSummary: "",
    merged: false,
    discarded: false,
    totalCostUsd: 0,
    done,
    total: lanes.length,
    running,
    failed,
    lanes,
    board: run.board || [],
    raw: null,
  };
}

function buildSavedModel(s) {
  const lanes = (s.workers || []).map((w, idx) => ({
    id: w.task_id,
    title: w.title || w.task_id,
    worker: w.winner_worker || w.assigned_worker || "worker",
    model: w.model || "",
    status: w.status || "completed",
    detail: w.review
      ? `${w.review.approved ? tr("Approved", "Aprovada") : tr("Rejected", "Reprovada")}: ${w.review.notes}`
      : (w.output || "").split("\n").find((x) => x.trim()) || w.failover_timeline || w.status,
    output: w.output || "",
    git_diff: w.git_diff || "",
    tokens: (w.prompt_tokens || 0) + (w.completion_tokens || 0),
    cost_usd: w.cost_usd || 0,
    elapsed_ms: w.elapsed_ms || 0,
    review: w.review || null,
    branch: w.branch || "",
    isolation: w.isolation_mode || s.isolation,
    workdir: w.workdir || "",
    failover: w.failover_timeline || "",
    index: idx,
  }));
  const done = lanes.filter((l) => ["completed", "merged"].includes(l.status)).length;
  const failed = lanes.filter((l) => ["failed", "rate_limited", "cancelled"].includes(l.status)).length;
  const board = (s.board && s.board.length)
    ? s.board
    : [
        {
          id: "plan",
          ts_ms: s.created_at_ms || 0,
          author: "coordinator",
          role: "coordinator",
          kind: "plan",
          text: `${s.goal} (${lanes.length} subagent(s))`,
        },
        ...lanes.map((l) => ({
          id: `r_${l.id}`,
          ts_ms: s.created_at_ms || 0,
          author: l.id,
          role: "worker",
          kind: ["completed", "merged"].includes(l.status) ? "report" : "error",
          text: `${l.title} [${l.worker}] — ${l.detail.slice(0, 220)}`,
        })),
      ];
  return {
    isLive: false,
    runId: null,
    swarmId: s.swarm_id,
    title: s.goal || s.swarm_id,
    orchestrator: s.orchestrator || "coordinator",
    status: s.status || "completed",
    isolation: s.isolation || "git-worktree",
    mergeSummary: s.merge_summary || "",
    merged: !!s.merged,
    discarded: !!s.discarded,
    totalCostUsd: s.total_cost_usd || lanes.reduce((a, b) => a + (b.cost_usd || 0), 0),
    done,
    total: lanes.length,
    running: 0,
    failed,
    lanes,
    board,
    raw: s,
  };
}

function progressRingSvg(done, total, live) {
  const pct = total > 0 ? Math.min(1, done / total) : (live ? 0.25 : 0);
  const r = 9;
  const circ = 2 * Math.PI * r;
  const dash = circ * pct;
  return `<svg class="colony-ring ${live ? "is-live" : ""}" width="22" height="22" viewBox="0 0 24 24" aria-hidden="true">
    <circle cx="12" cy="12" r="${r}" fill="none" stroke="rgba(255,255,255,0.12)" stroke-width="2.4"/>
    <circle cx="12" cy="12" r="${r}" fill="none" stroke="${live ? "#4ade80" : "#22c55e"}" stroke-width="2.4"
      stroke-dasharray="${dash.toFixed(1)} ${circ.toFixed(1)}" stroke-linecap="round" transform="rotate(-90 12 12)"/>
  </svg>`;
}

function statusPillHtml(m) {
  if (m.isLive) {
    return `<span class="colony-live-pill is-live"><i class="live-dot"></i>${tr("Live", "Ao vivo")}</span>`;
  }
  if (m.status === "completed") {
    return `<span class="colony-live-pill is-done"><i class="live-dot"></i>${m.merged ? tr("Merged", "Mesclado") : tr("Done", "Concluído")}</span>`;
  }
  if (m.status === "cancelled") {
    return `<span class="colony-live-pill is-warn"><i class="live-dot"></i>${tr("Stopped", "Parado")}</span>`;
  }
  return `<span class="colony-live-pill is-warn"><i class="live-dot"></i>${esc(m.status)}</span>`;
}

function renderOverviewTab(m) {
  const pct = m.total > 0 ? Math.round((m.done / m.total) * 100) : 0;
  const statusLine = m.isLive
    ? tr(`${m.running} flying · ${m.done} done`, `${m.running} voando · ${m.done} concluída(s)`)
    : m.failed > 0
    ? tr(`${m.failed} stopped`, `${m.failed} com falha`)
    : m.merged
    ? tr("all merged", "tudo mesclado")
    : tr("ready to review", "pronto para revisar");

  const coordSummary = m.isLive
    ? tr(`Coordinating ${m.total} subagent bat(s) in parallel…`, `Coordenando ${m.total} morcego(s) subagentes em paralelo…`)
    : m.mergeSummary || tr(`Coordinated ${m.total} subagent(s) via ${m.orchestrator}`, `Coordenou ${m.total} subagente(s) via ${m.orchestrator}`);

  const pendingMerge = !m.isLive && !m.discarded && m.lanes.some((l) => l.status === "completed" && l.workdir);

  return `
    <div class="colony-progress-card" data-act="colony-toggle-tasks">
      <div class="colony-progress-left">
        ${progressRingSvg(m.done, m.total, m.isLive)}
        <span><strong>${m.done} ${tr("of", "de")} ${m.total}</strong> ${tr("tasks done", "tarefas concluídas")} · <span class="muted-xs">${esc(statusLine)}</span></span>
      </div>
      <span class="colony-chev">${viewState.expandedTasks ? "⌃" : "⌄"}</span>
    </div>

    ${viewState.expandedTasks ? `<div class="colony-tasks-expand">
      ${m.lanes.map((l) => `<div class="colony-task-mini">
        <span class="badge ${["completed", "merged"].includes(l.status) ? "ok" : l.status === "working" ? "" : "bad"}">${esc(l.status)}</span>
        <span class="strong">${esc(l.title)}</span>
        <span class="muted-xs mono">${esc(l.worker)}${l.model ? ` · ${esc(l.model)}` : ""}</span>
        ${l.cost_usd > 0 ? `<span class="cost-pill mono">${formatUsd(l.cost_usd)}</span>` : ""}
      </div>`).join("") || `<div class="muted-xs">${tr("Planning tasks…", "Planejando tarefas…")}</div>`}
    </div>` : ""}

    <div class="colony-section">
      <div class="colony-section-title">${tr("Threads", "Tarefas")}</div>
      <button type="button" class="colony-thread-row" data-act="colony-tab" data-tab="members">
        <div class="colony-thread-left">
          <span class="colony-dot ${m.isLive ? "live" : m.failed ? "warn" : "done"}"></span>
          <strong>${tr("Tasks", "Tarefas")}</strong>
          <span class="muted-xs">${esc(statusLine)}</span>
        </div>
        <div class="colony-thread-right">
          <span class="colony-bar"><i style="width:${pct}%"></i></span>
          <span class="mono muted-xs">${m.done}/${m.total}</span>
          <span class="muted-xs">›</span>
        </div>
      </button>
    </div>

    <div class="colony-section">
      <div class="colony-section-title">${tr("The colony", "A colônia")}</div>
      <div class="colony-team-grid">
        <div class="colony-member-card is-coordinator">
          ${batAvatarSvg({ coordinator: true, size: 52, animated: m.isLive, status: m.status })}
          <div class="colony-member-info">
            <div class="colony-member-head">
              <strong>${tr("Coordinator", "Coordenador")}</strong>
              <span class="badge">${esc(m.orchestrator)}</span>
              ${m.totalCostUsd > 0 ? `<span class="cost-pill mono" title="${tr("Total API spend for this Swarm", "Gasto total de API neste Swarm")}">${formatUsd(m.totalCostUsd)}</span>` : ""}
            </div>
            <div class="colony-member-sub clip">${esc(coordSummary)}</div>
          </div>
        </div>

        ${m.lanes.map((l) => `<button type="button" class="colony-member-card" data-act="colony-inspect-lane" data-lane="${esc(l.id)}">
          ${batAvatarSvg({ coordinator: false, index: l.index, size: 48, animated: l.status === "working", status: l.status })}
          <div class="colony-member-info">
            <div class="colony-member-head">
              <strong>${esc(l.title)}</strong>
              <span class="badge ${["completed", "merged"].includes(l.status) ? "ok" : l.status === "working" ? "" : "bad"}">${esc(l.status)}</span>
              <span class="muted-xs mono">${esc(l.worker)}${l.model && l.model !== l.worker ? ` · ${esc(l.model)}` : ""}</span>
              ${l.cost_usd > 0 ? `<span class="cost-pill mono">${formatUsd(l.cost_usd)}</span>` : ""}
            </div>
            <div class="colony-member-sub clip">${esc(l.detail)}</div>
          </div>
        </button>`).join("")}
      </div>
    </div>

    ${pendingMerge ? `<div class="colony-actions-bar">
      <span class="muted-xs">${esc(m.mergeSummary)}</span>
      <div class="btn-row">
        <button type="button" class="btn btn-ghost sm" data-act="swarm-discard" data-id="${esc(m.swarmId)}" data-confirm="${tr("Discard all?", "Descartar tudo?")}">${tr("Discard", "Descartar")}</button>
        <button type="button" class="btn btn-primary sm" data-act="swarm-merge" data-id="${esc(m.swarmId)}">${tr("Merge approved", "Mesclar aprovadas")}</button>
      </div>
    </div>` : ""}
  `;
}

function renderBoardTab(m) {
  const posts = m.board || [];
  if (!posts.length) {
    return `<div class="empty-note">${tr("No board activity recorded yet.", "Nenhuma atividade no mural ainda.")}</div>`;
  }
  return `<div class="colony-board-list">${posts.map((p, idx) => {
    const isCoord = p.role === "coordinator" || p.author === "coordinator";
    const laneIdx = m.lanes.findIndex((l) => l.id === p.author);
    return `<div class="colony-board-item">
      ${batAvatarSvg({ coordinator: isCoord, index: laneIdx >= 0 ? laneIdx : idx, size: 34, animated: false })}
      <div class="colony-board-body">
        <div class="colony-board-head">
          <strong>${esc(isCoord ? tr("Coordinator", "Coordenador") : p.author)}</strong>
          <span class="badge">${esc(p.kind)}</span>
          ${p.ts_ms ? `<span class="muted-xs mono">${relTime(p.ts_ms)}</span>` : ""}
        </div>
        <div class="colony-board-text">${esc(p.text)}</div>
      </div>
    </div>`;
  }).join("")}</div>`;
}

function renderMembersTab(m) {
  const pending = !m.isLive && !m.discarded;
  return `<div class="colony-members-list">
    <div class="colony-member-detail is-coordinator">
      <div class="colony-member-row">
        ${batAvatarSvg({ coordinator: true, size: 42, animated: m.isLive })}
        <div class="colony-member-info">
          <div class="colony-member-head">
            <strong>${tr("Coordinator", "Coordenador")}</strong>
            <span class="badge">${esc(m.orchestrator)}</span>
            <span class="badge">${esc(m.isolation)}</span>
            ${m.totalCostUsd > 0 ? `<span class="cost-pill mono">${formatUsd(m.totalCostUsd)}</span>` : ""}
          </div>
          <div class="muted-xs">${esc(m.title)}</div>
        </div>
      </div>
    </div>

    ${m.lanes.map((l) => {
      const open = viewState.selectedLaneId === l.id;
      const rejected = l.status === "completed" && l.review && !l.review.approved;
      return `<details class="colony-member-detail" ${open ? "open" : ""}>
        <summary class="colony-member-row">
          ${batAvatarSvg({ coordinator: false, index: l.index, size: 40, animated: l.status === "working", status: l.status })}
          <div class="colony-member-info">
            <div class="colony-member-head">
              <strong>${esc(l.title)}</strong>
              <span class="badge ${["completed", "merged"].includes(l.status) && !rejected ? "ok" : l.status === "working" ? "" : "bad"}">${esc(rejected ? tr("rejected", "reprovada") : l.status)}</span>
              <span class="muted-xs mono">${esc(l.worker)}${l.model && l.model !== l.worker ? ` · ${esc(l.model)}` : ""}</span>
              ${l.tokens ? `<span class="muted-xs mono">${l.tokens.toLocaleString()} tok</span>` : ""}
              ${l.cost_usd > 0 ? `<span class="cost-pill mono">${formatUsd(l.cost_usd)}</span>` : ""}
              ${l.elapsed_ms ? `<span class="muted-xs mono">${(l.elapsed_ms / 1000).toFixed(1)}s</span>` : ""}
            </div>
            <div class="colony-member-sub clip">${esc(l.detail)}</div>
          </div>
        </summary>
        <div class="colony-member-expanded">
          ${l.failover ? `<div class="muted-xs mono">${esc(l.failover)}</div>` : ""}
          ${l.branch ? `<div class="muted-xs mono">branch: ${esc(l.branch)}</div>` : ""}
          ${l.review ? `<div class="muted-xs"><strong>${l.review.approved ? tr("Approved", "Aprovada") : tr("Rejected", "Reprovada")} (${esc(l.review.reviewer)}):</strong> ${esc(l.review.notes)}</div>` : ""}
          ${l.output ? `<div class="md-body small">${renderMarkdown(l.output.slice(0, 4000))}</div>` : ""}
          ${l.git_diff ? `<pre class="diff-viewer mono">${renderDiff(l.git_diff)}</pre>` : `<div class="muted-xs">${tr("No file diff captured.", "Nenhum diff de arquivo capturado.")}</div>`}
          ${pending && l.status === "completed" && l.workdir ? `<div class="btn-row">
            <button type="button" class="btn btn-primary sm" data-act="swarm-merge" data-id="${esc(m.swarmId)}" data-task="${esc(l.id)}">${rejected ? tr("Merge anyway", "Mesclar mesmo assim") : tr("Merge this bat", "Mesclar este morcego")}</button>
          </div>` : ""}
        </div>
      </details>`;
    }).join("")}
  </div>`;
}

function renderGraphTab(m) {
  const n = Math.max(m.lanes.length, 1);
  const colW = 190;
  const width = Math.max(620, n * colW + 40);
  const height = 270;
  const cx = width / 2;
  const topY = 44;
  const botY = 195;

  const nodes = m.lanes.map((l, i) => {
    const x = n === 1 ? cx : 95 + (i * (width - 190)) / (n - 1);
    const color = ["completed", "merged"].includes(l.status)
      ? "#22c55e"
      : l.status === "working"
      ? "#e11d48"
      : "#f59e0b";
    return { l, x, y: botY, color };
  });

  return `<div class="colony-graph-wrap">
    <svg class="colony-graph-svg" viewBox="0 0 ${width} ${height}" width="100%" height="${height}">
      ${nodes.map((nd) => `
        <path d="M ${cx} ${topY + 26} C ${cx} ${(topY + botY) / 2}, ${nd.x} ${(topY + botY) / 2}, ${nd.x} ${nd.y - 30}"
          fill="none" stroke="${nd.color}" stroke-width="2" stroke-opacity="0.7"
          ${nd.l.status === "working" ? 'stroke-dasharray="6 4" class="graph-flow"' : ""} />
      `).join("")}

      <!-- Coordinator node -->
      <g transform="translate(${cx - 88}, ${topY - 24})">
        <rect width="176" height="52" rx="10" fill="#18171d" stroke="#e11d48" stroke-width="1.5"/>
        <text x="88" y="22" text-anchor="middle" fill="#f4f4f5" font-size="12" font-weight="600">${esc(tr("Coordinator Bat", "Morcego Coordenador"))}</text>
        <text x="88" y="39" text-anchor="middle" fill="#a1a1aa" font-size="10.5" font-family="monospace">${esc(m.orchestrator)}</text>
      </g>

      <!-- Worker Bat nodes -->
      ${nodes.map((nd) => `
        <g transform="translate(${nd.x - 80}, ${nd.y - 28})" class="graph-node" data-act="colony-inspect-lane" data-lane="${esc(nd.l.id)}">
          <rect width="160" height="62" rx="10" fill="#151419" stroke="${nd.color}" stroke-width="1.4"/>
          <text x="80" y="21" text-anchor="middle" fill="#f4f4f5" font-size="11.5" font-weight="600">${esc(nd.l.title.slice(0, 20))}</text>
          <text x="80" y="37" text-anchor="middle" fill="#a1a1aa" font-size="10" font-family="monospace">${esc(nd.l.worker.slice(0, 20))}</text>
          <text x="80" y="52" text-anchor="middle" fill="${nd.color}" font-size="10" font-family="monospace">${esc(nd.l.status)}${nd.l.cost_usd > 0 ? ` · ${formatUsd(nd.l.cost_usd)}` : ""}</text>
        </g>
      `).join("")}
    </svg>
    <p class="muted-xs" style="text-align:center">${tr("Click any bat node to inspect its output and git diff.", "Clique em qualquer morcego para inspecionar o output e o git diff.")}</p>
  </div>`;
}

export function openColonyModal(swarmId = null) {
  viewState.open = true;
  if (swarmId) viewState.selectedSwarmId = swarmId;
  viewState.tab = "overview";
  renderColonyModal();
}

export function refreshColonyModal() {
  if (!viewState.open) return;
  if ($("modal-backdrop").hidden || !$("modal-body").querySelector(".colony-studio")) {
    viewState.open = false;
    return;
  }
  renderColonyModal();
}

function renderColonyModal() {
  const live = liveSwarmRun();
  const saved = state.swarms || [];
  const m = resolveSwarmModel();

  const switcher = (live || saved.length > 1)
    ? `<select class="mini-input colony-select" data-change="colony-pick" aria-label="${tr("Select Swarm", "Selecionar Swarm")}">
        ${live ? `<option value="__live__" ${m && m.isLive ? "selected" : ""}>● ${tr("Live", "Ao vivo")}: ${esc((live.prompt || "").slice(0, 48))}</option>` : ""}
        ${saved.map((s) => `<option value="${esc(s.swarm_id)}" ${m && !m.isLive && m.swarmId === s.swarm_id ? "selected" : ""}>${esc(s.goal.slice(0, 52))} (${s.workers.length})</option>`).join("")}
      </select>`
    : "";

  if (!m) {
    openModal(
      tr("Bat Swarm", "Colônia Swarm"),
      `<div class="colony-studio colony-empty-state">
        ${batAvatarSvg({ coordinator: true, size: 68, animated: true })}
        <h3>${tr("Your Bat Colony is ready", "Sua Colônia de Morcegos está pronta")}</h3>
        <p class="muted-xs">${tr(
          "Explain in chat how many subagents and models you want (e.g. \"create a swarm with 3 subagents: claude for backend, codex for tests, ollama for docs\") — or launch one manually below.",
          "Explique direto no chat quantos subagentes e quais modelos você quer (ex.: \"crie um swarm com 3 subagentes: claude pro backend, codex pros testes e ollama pra docs\") — ou inicie manualmente abaixo."
        )}</p>
        <div class="btn-row">
          <button type="button" class="btn btn-ghost" data-act="colony-chat-example">${tr("Try from Chat", "Testar pelo Chat")}</button>
          <button type="button" class="btn btn-primary" data-act="colony-new-manual">${tr("+ New Swarm", "+ Novo Swarm")}</button>
        </div>
      </div>`,
      true
    );
    return;
  }

  const tabs = [
    ["overview", tr("Overview", "Visão geral"), ""],
    ["board", tr("Board", "Mural"), String((m.board || []).length)],
    ["members", tr("Members", "Membros"), String(m.lanes.length + 1)],
    ["graph", tr("Graph", "Grafo"), ""],
  ];

  const bodyHtml =
    viewState.tab === "board" ? renderBoardTab(m)
    : viewState.tab === "members" ? renderMembersTab(m)
    : viewState.tab === "graph" ? renderGraphTab(m)
    : renderOverviewTab(m);

  openModal(
    tr("Bat Swarm", "Colônia Swarm"),
    `<div class="colony-studio">
      <div class="colony-top">
        <div class="colony-title-row">
          <h3 class="colony-title clip" title="${esc(m.title)}">${esc(m.title)}</h3>
          <div class="colony-top-right">
            ${statusPillHtml(m)}
            ${m.isLive ? `<button type="button" class="btn btn-danger sm" data-act="cancel-run" data-id="${esc(m.runId)}">${tr("Stop", "Parar")}</button>` : ""}
            <button type="button" class="btn btn-secondary sm" data-act="colony-new-manual">${tr("+ New Swarm", "+ Novo Swarm")}</button>
          </div>
        </div>
        ${switcher ? `<div class="colony-switcher-row">${switcher}</div>` : ""}
        <nav class="colony-tabs" role="tablist">
          ${tabs.map(([id, label, count]) => `
            <button type="button" role="tab" class="colony-tab ${viewState.tab === id ? "active" : ""}" data-act="colony-tab" data-tab="${id}" aria-selected="${viewState.tab === id}">
              <span>${esc(label)}</span>${count ? `<span class="colony-tab-count mono">${esc(count)}</span>` : ""}
            </button>
          `).join("")}
        </nav>
      </div>
      <div class="colony-pane">${bodyHtml}</div>
    </div>`,
    true
  );
}

// Wire Bat Colony actions
Object.assign(actions, {
  "open-colony": (el) => openColonyModal(el.dataset.id || null),
  "colony-tab": (el) => {
    viewState.tab = el.dataset.tab || "overview";
    renderColonyModal();
  },
  "colony-pick": (el) => {
    viewState.selectedSwarmId = el.value;
    viewState.selectedLaneId = null;
    renderColonyModal();
  },
  "colony-toggle-tasks": () => {
    viewState.expandedTasks = !viewState.expandedTasks;
    renderColonyModal();
  },
  "colony-inspect-lane": (el) => {
    viewState.selectedLaneId = el.dataset.lane;
    viewState.tab = "members";
    renderColonyModal();
  },
  "colony-chat-example": () => {
    closeModal();
    const inp = $("composer-input");
    if (inp) {
      inp.value = tr(
        "Create a Swarm with 3 subagents: one for backend, one for tests, and one for docs.",
        "Crie um Swarm com 3 subagentes: um para o backend, um para os testes e um para a documentação."
      );
      inp.focus();
    }
  },
});
