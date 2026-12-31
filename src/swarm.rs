use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::config::HarnessManifest;
use crate::forge::resolve_profile_prompt;
use crate::proc::std_command;
use crate::providers::{execute_chain_with_failover, ChainRequest, FailoverChainOutcome};
use crate::run_ctx::RunCtx;
use crate::snapshot::capture_workspace_git_diff;
use crate::store::{new_id, now_epoch_ms, TelemetryEntry};
use crate::tools::{builtin_tool_schemas, dispatch_tool};

const COPY_MAX_FILES: usize = 5_000;
const COPY_MAX_BYTES: u64 = 200 * 1024 * 1024;
const COPY_SKIP: &[&str] = &[".git", ".sweat-tmp", "node_modules", "target", ".venv", ".blood"];

/// Per-run overrides chosen in the launcher UI (or CLI / chat tool). Missing fields fall back to the manifest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SwarmOptions {
    /// Restrict the pool to these workers or model names (empty = manifest pool / failover chain).
    pub workers: Vec<String>,
    /// How many lanes to run. When set, the orchestrator plan is not used and every lane gets the
    /// same goal in its own copy, so N identical processes compete on the same task.
    pub count: Option<usize>,
    /// Concurrency cap for this run (lane semaphore); falls back to `swarm.max_parallel`.
    pub max_parallel: Option<usize>,
    /// Optional explicit orchestrator worker/model override.
    pub orchestrator: Option<String>,
}

/// Hard ceiling for lanes in one run: each lane is a full copy/worktree plus a model process.
pub const SWARM_MAX_LANES: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmSubtask {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub worker: String,
    /// Optional explicit model name (e.g. `claude-sonnet-4-6`, `gpt-4.1`, `qwen2.5-coder:14b`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmBoardPost {
    pub id: String,
    pub ts_ms: u64,
    pub author: String,
    pub role: String, // "coordinator" | "worker" | "reviewer"
    pub kind: String, // "plan" | "started" | "report" | "review" | "merge" | "error"
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneReview {
    pub reviewer: String,
    pub approved: bool,
    pub notes: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SwarmWorkerOutcome {
    pub task_id: String,
    pub title: String,
    pub assigned_worker: String,
    pub winner_worker: String,
    #[serde(default)]
    pub model: String,
    /// "git-worktree" | "subdir"
    pub isolation_mode: String,
    pub workdir: String,
    pub branch: Option<String>,
    #[serde(default)]
    pub lane_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_gate_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_gate_output: Option<String>,
    pub status: String, // "completed" | "rate_limited" | "failed" | "cancelled"
    pub failover_timeline: String,
    pub output: String,
    pub git_diff: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub cost_usd: f64,
    pub elapsed_ms: u64,
    pub review: Option<LaneReview>,
    /// Content hashes of the copied workspace, to merge back only what the lane changed.
    #[serde(skip)]
    pub baseline: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmRunResult {
    pub swarm_id: String,
    pub goal: String,
    pub root: String,
    pub orchestrator: String,
    pub isolation: String,
    pub status: String,
    pub merged: bool,
    pub discarded: bool,
    pub merge_summary: String,
    #[serde(default)]
    pub total_cost_usd: f64,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub board: Vec<SwarmBoardPost>,
    pub workers: Vec<SwarmWorkerOutcome>,
}

struct Lane {
    dir: PathBuf,
    mode: &'static str,
    branch: Option<String>,
    baseline: BTreeMap<String, String>,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = std_command("git")
        .current_dir(dir)
        .args(["-c", "core.quotepath=false"])
        .args(args)
        .output()
        .map_err(|e| format!("git não disponível: {}", e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            err
        })
    }
}

/// Resolves a worker name, CLI alias (e.g. "claude" -> "claude-sub"), or probed API model name
/// into an enabled worker ID on a mutable working manifest. When a user/AI asks for a model from
/// a configured router (e.g. `claude-sonnet-4-6` or `gpt-4.1`), creates an ephemeral in-memory
/// API worker for that swarm run without mutating `sweat.yaml`.
pub fn resolve_or_synthesize_worker(
    manifest: &mut HarnessManifest,
    probed: &BTreeMap<String, crate::store::ProbedRouterRecord>,
    spec: &str,
    explicit_model: Option<&str>,
) -> Option<String> {
    let raw = spec.trim();
    let model_override = explicit_model.map(str::trim).filter(|s| !s.is_empty());

    // Helper: clone a base worker with a specific model override.
    let clone_with_model = |m: &mut HarnessManifest, base_id: &str, model: &str| -> String {
        let slug: String = model
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
            .collect();
        let synth = format!("{}-{}", base_id, slug.trim_matches('-'));
        if !m.workers.contains_key(&synth) {
            if let Some(mut cfg) = m.workers.get(base_id).cloned() {
                cfg.model = Some(model.to_string());
                cfg.enabled = true;
                m.workers.insert(synth.clone(), cfg);
            }
        }
        synth
    };

    // 1. Exact worker ID match
    if !raw.is_empty() {
        if manifest.workers.get(raw).is_some_and(|w| w.enabled) {
            return Some(match model_override {
                Some(m) => clone_with_model(manifest, raw, m),
                None => raw.to_string(),
            });
        }
        // 2. Case-insensitive worker ID / preset / command / model match among existing workers
        let low = raw.to_ascii_lowercase();
        if let Some(id) = manifest
            .workers
            .iter()
            .find(|(id, w)| {
                w.enabled
                    && (id.eq_ignore_ascii_case(&low)
                        || w.preset.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(&low))
                        || w.command.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(&low))
                        || w.model.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(&low))
                        || id.to_ascii_lowercase().starts_with(&format!("{}-", low)))
            })
            .map(|(id, _)| id.clone())
        {
            return Some(match model_override {
                Some(m) => clone_with_model(manifest, &id, m),
                None => id,
            });
        }
        // 3. Router ID + explicit model (e.g. worker="openrouter", model="anthropic/claude-sonnet-4")
        if let Some(model) = model_override {
            if let Some(rid) = manifest.routers.keys().find(|r| r.eq_ignore_ascii_case(&low)).cloned() {
                let synth = format!("api-{}-{}", rid, model.replace('/', "-"));
                manifest.workers.entry(synth.clone()).or_insert_with(|| crate::config::WorkerConfig {
                    worker_type: "api".into(),
                    router: Some(rid),
                    model: Some(model.to_string()),
                    enabled: true,
                    ..Default::default()
                });
                return Some(synth);
            }
        }
    }

    // 4. Match a probed or manual model name across configured routers (either in `explicit_model` or `spec`)
    let wanted_model = model_override.unwrap_or(raw);
    if !wanted_model.is_empty() {
        let low = wanted_model.to_ascii_lowercase();
        // Exact match first, then substring match
        for pass in [true, false] {
            for (rid, rec) in probed {
                if !manifest.routers.contains_key(rid) {
                    continue;
                }
                if let Some(found) = rec.models.iter().find(|m| {
                    let ml = m.to_ascii_lowercase();
                    if pass {
                        ml == low || ml.rsplit('/').next() == Some(low.as_str())
                    } else {
                        ml.contains(&low)
                    }
                }) {
                    let slug: String = found
                        .rsplit('/')
                        .next()
                        .unwrap_or(found)
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '.') { c.to_ascii_lowercase() } else { '-' })
                        .collect();
                    let synth = format!("api-{}", slug.trim_matches('-'));
                    manifest.workers.entry(synth.clone()).or_insert_with(|| crate::config::WorkerConfig {
                        worker_type: "api".into(),
                        router: Some(rid.clone()),
                        model: Some(found.clone()),
                        enabled: true,
                        ..Default::default()
                    });
                    return Some(synth);
                }
            }
            for (rid, rcfg) in &manifest.routers {
                if let Some(found) = rcfg.manual_models.iter().find(|m| {
                    let ml = m.to_ascii_lowercase();
                    if pass { ml == low } else { ml.contains(&low) }
                }) {
                    let synth = format!("api-{}-{}", rid, found.replace('/', "-"));
                    manifest.workers.entry(synth.clone()).or_insert_with(|| crate::config::WorkerConfig {
                        worker_type: "api".into(),
                        router: Some(rid.clone()),
                        model: Some(found.clone()),
                        enabled: true,
                        ..Default::default()
                    });
                    return Some(synth);
                }
            }
        }
    }
    None
}

/// Universal Swarm Orchestrator (Part 2.3):
/// 1. The chosen orchestrator splits `goal` into subtasks (or explicit subtasks are used)
/// 2. Every worker gets its own `git worktree`, or a private copy outside Git repositories
/// 3. Lanes run concurrently (bounded by `max_parallel`) with per-lane Auto-Failover
/// 4. The reviewer checks each diff; merging is explicit and never loses a lane's work
pub async fn run_universal_swarm(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    workdir: &Path,
    goal: &str,
    explicit_tasks: Option<Vec<SwarmSubtask>>,
    auto_merge: bool,
    options: &SwarmOptions,
) -> Result<SwarmRunResult, String> {
    if goal.trim().is_empty() {
        return Err("informe o objetivo do Swarm".into());
    }
    let mut work_manifest = manifest.clone();
    let probed = ctx.store.load_probed_routers();

    // Resolve requested pool entries (may be worker IDs, CLI aliases, or probed API model names).
    let resolved_requested: Vec<String> = options
        .workers
        .iter()
        .filter_map(|w| resolve_or_synthesize_worker(&mut work_manifest, &probed, w, None))
        .collect();

    // Resolve explicit subtasks' worker/model specs before validating the pool.
    let resolved_tasks: Option<Vec<SwarmSubtask>> = explicit_tasks.map(|list| {
        let fallback_pool = worker_pool_with(&work_manifest, &resolved_requested);
        list.into_iter()
            .enumerate()
            .filter(|(_, t)| !t.prompt.trim().is_empty())
            .take(SWARM_MAX_LANES)
            .map(|(i, mut t)| {
                if t.id.trim().is_empty() {
                    t.id = format!("t{}", i + 1);
                }
                if t.title.trim().is_empty() {
                    t.title = format!("Subtask {}", i + 1);
                }
                if let Some(wid) = resolve_or_synthesize_worker(
                    &mut work_manifest,
                    &probed,
                    &t.worker,
                    t.model.as_deref(),
                ) {
                    t.worker = wid;
                } else if !fallback_pool.is_empty() {
                    t.worker = fallback_pool[i % fallback_pool.len()].clone();
                }
                t
            })
            .collect()
    });

    let pool = worker_pool_with(&work_manifest, &resolved_requested);
    if pool.is_empty() {
        return Err("nenhum worker ativo no pool do Swarm".into());
    }
    let fixed_count = options.count.map(|n| n.clamp(1, SWARM_MAX_LANES));
    let explicit_orch = options
        .orchestrator
        .as_deref()
        .and_then(|o| resolve_or_synthesize_worker(&mut work_manifest, &probed, o, None));
    let orchestrator = explicit_orch
        .or_else(|| {
            let id = &work_manifest.swarm.orchestrator;
            work_manifest
                .workers
                .get(id)
                .is_some_and(|w| w.enabled)
                .then(|| id.clone())
        })
        .unwrap_or_else(|| pool[0].clone());
    let swarm_id = new_id("swm");
    let created_at_ms = now_epoch_ms();
    let mut board: Vec<SwarmBoardPost> = Vec::new();
    let push_board = |board: &mut Vec<SwarmBoardPost>, author: &str, role: &str, kind: &str, text: String| {
        let post = SwarmBoardPost {
            id: new_id("post"),
            ts_ms: now_epoch_ms(),
            author: author.to_string(),
            role: role.to_string(),
            kind: kind.to_string(),
            text,
        };
        ctx.emit("swarm.board", json!({ "swarm_id": swarm_id, "post": post }));
        board.push(post);
    };

    ctx.emit(
        "swarm.started",
        json!({ "swarm_id": swarm_id, "orchestrator": orchestrator, "goal": goal }),
    );
    push_board(
        &mut board,
        "coordinator",
        "coordinator",
        "plan",
        format!("Dispatched Swarm via {} — {}", orchestrator, goal),
    );

    let subtasks = match (resolved_tasks, fixed_count) {
        (Some(list), _) if !list.is_empty() => list,
        // Fixed N lanes: everyone gets the same goal, so the user picks "same model, N processes"
        // and every lane competes on the whole task.
        (_, Some(n)) => fixed_lanes(&pool, goal, n),
        _ => plan_subtasks(ctx, &work_manifest, workdir, &orchestrator, goal, &pool).await,
    };
    if ctx.cancel.is_cancelled() {
        return Err("cancelado pelo usuário".into());
    }
    ctx.emit("swarm.planned", json!({ "swarm_id": swarm_id, "subtasks": subtasks }));
    push_board(
        &mut board,
        "coordinator",
        "coordinator",
        "plan",
        format!(
            "Planned {} subagent(s): {}",
            subtasks.len(),
            subtasks
                .iter()
                .map(|t| format!("{} [{}]", t.title, t.worker))
                .collect::<Vec<_>>()
                .join(" · ")
        ),
    );

    let use_worktree = work_manifest.swarm.isolation != "subdir"
        && git(workdir, &["rev-parse", "--verify", "HEAD"]).is_ok();
    if use_worktree || git(workdir, &["rev-parse", "--git-dir"]).is_ok() {
        ignore_lane_dir(workdir);
    }

    // Shared Colony Board file readable/appendable by CLI workers (Claude, Codex, OpenCode, Gemini, Agy, Hermes...)
    let board_path = workdir
        .join(".sweat-tmp")
        .join("worktrees")
        .join(&swarm_id)
        .join("BOARD.md");
    init_board_file(&board_path, &swarm_id, &orchestrator, goal, &subtasks);

    // Precompute peer-lane summary so every CLI/API worker knows what its siblings own and avoids collisions.
    let peer_overview: Vec<(String, String, String, Vec<String>)> = subtasks
        .iter()
        .map(|t| (t.id.clone(), t.title.clone(), t.worker.clone(), t.files.clone()))
        .collect();

    let parallelism = options
        .max_parallel
        .unwrap_or(work_manifest.swarm.max_parallel)
        .clamp(1, SWARM_MAX_LANES);
    let slots = Arc::new(tokio::sync::Semaphore::new(parallelism));
    let mut handles = Vec::new();
    for (idx, task) in subtasks.into_iter().enumerate() {
        let mut lane_ctx = ctx.clone();
        lane_ctx.lane = Some(task.id.clone());
        lane_ctx.swarm_id = Some(swarm_id.clone());
        lane_ctx.swarm_board_path = Some(board_path.clone());
        let manifest = work_manifest.clone();
        let root = workdir.to_path_buf();
        let swarm_id = swarm_id.clone();
        let goal_s = goal.to_string();
        let peers = peer_overview.clone();
        let bpath = board_path.clone();
        let slots = slots.clone();
        handles.push(tokio::spawn(async move {
            let _slot = slots.acquire_owned().await;
            run_lane(lane_ctx, manifest, root, swarm_id, goal_s, idx + 1, task, peers, bpath, use_worktree).await
        }));
    }
    let mut workers = Vec::new();
    for h in handles {
        match h.await {
            Ok(res) => workers.push(res),
            Err(e) => workers.push(SwarmWorkerOutcome {
                task_id: "?".into(),
                status: "failed".into(),
                output: format!("falha interna na lane: {}", e),
                ..Default::default()
            }),
        }
    }

    for w in &workers {
        // Surface any explicit <swarm-note>...</swarm-note> updates posted by CLI or API workers.
        let (clean_out, notes) = extract_swarm_notes(&w.output);
        for note in notes {
            push_board(&mut board, &w.task_id, "worker", "note", note.clone());
            append_board_file(&board_path, &w.task_id, &note);
        }
        let snippet: String = clean_out.chars().take(240).collect();
        let cost_note = if w.cost_usd > 0.0 {
            format!(" · ${:.4}", w.cost_usd)
        } else {
            String::new()
        };
        let report_line = format!(
            "{} ({} · {} · {:.1}s{}): {}",
            w.title,
            if w.winner_worker.is_empty() { &w.assigned_worker } else { &w.winner_worker },
            w.status,
            w.elapsed_ms as f64 / 1000.0,
            cost_note,
            snippet.replace('\n', " ")
        );
        append_board_file(&board_path, &w.task_id, &report_line);
        push_board(
            &mut board,
            &w.task_id,
            "worker",
            if w.status == "completed" { "report" } else { "error" },
            report_line,
        );
        if let Some(ref rev) = w.review {
            push_board(
                &mut board,
                &rev.reviewer,
                "reviewer",
                "review",
                format!(
                    "[{}] {} — {}",
                    w.task_id,
                    if rev.approved { "Approved" } else { "Rejected" },
                    rev.notes
                ),
            );
        }
    }

    let total_cost_usd: f64 = workers.iter().map(|w| w.cost_usd).sum();
    let all_ok = workers.iter().all(|w| w.status == "completed");
    let mut result = SwarmRunResult {
        swarm_id: swarm_id.clone(),
        goal: goal.to_string(),
        root: workdir.to_string_lossy().into(),
        orchestrator,
        isolation: if use_worktree { "git-worktree" } else { "subdir" }.into(),
        status: if ctx.cancel.is_cancelled() {
            "cancelled"
        } else if all_ok {
            "completed"
        } else {
            "partial"
        }
        .into(),
        merged: false,
        discarded: false,
        merge_summary: "Diffs ready for review; nothing merged yet.".into(),
        total_cost_usd,
        created_at_ms,
        board,
        workers,
    };
    if auto_merge && !ctx.cancel.is_cancelled() {
        merge_swarm(&mut result, None);
        push_board(
            &mut result.board,
            "coordinator",
            "coordinator",
            "merge",
            result.merge_summary.clone(),
        );
    }
    ctx.emit(
        "swarm.finished",
        json!({
            "swarm_id": result.swarm_id,
            "status": result.status,
            "merge_summary": result.merge_summary,
            "total_cost_usd": result.total_cost_usd
        }),
    );
    Ok(result)
}

/// Swarm pool restricted to enabled workers; an explicit run selection wins over the manifest pool,
/// and an empty selection means the failover chain.
fn worker_pool_with(manifest: &HarnessManifest, requested: &[String]) -> Vec<String> {
    let usable = |id: &&String| manifest.workers.get(*id).is_some_and(|w| w.enabled);
    let pick = |ids: &[String]| ids.iter().filter(usable).cloned().collect::<Vec<_>>();
    let chosen = pick(requested);
    if !chosen.is_empty() {
        return chosen;
    }
    let pool = pick(&manifest.swarm.workers);
    if !pool.is_empty() {
        return pool;
    }
    let chain = pick(&manifest.routing.default_chain);
    if !chain.is_empty() {
        return chain;
    }
    manifest.workers.keys().filter(usable).cloned().collect()
}

#[allow(clippy::too_many_arguments)]
async fn run_lane(
    ctx: RunCtx,
    mut manifest: HarnessManifest,
    root: PathBuf,
    swarm_id: String,
    goal: String,
    index: usize,
    task: SwarmSubtask,
    peers: Vec<(String, String, String, Vec<String>)>,
    board_path: PathBuf,
    use_worktree: bool,
) -> SwarmWorkerOutcome {
    let started = Instant::now();
    let mut res = SwarmWorkerOutcome {
        task_id: task.id.clone(),
        title: task.title.clone(),
        assigned_worker: task.worker.clone(),
        status: "cancelled".into(),
        ..Default::default()
    };
    if ctx.cancel.is_cancelled() {
        return res;
    }
    let prepared = {
        let (root, id) = (root.clone(), swarm_id.clone());
        tokio::task::spawn_blocking(move || prepare_lane(&root, &id, index, use_worktree))
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
    };
    let lane = match prepared {
        Ok(l) => l,
        Err(e) => {
            res.status = "failed".into();
            res.output = format!("não foi possível isolar a lane: {}", e);
            ctx.emit("swarm.worker.finished", serde_json::to_value(&res).unwrap_or_default());
            return res;
        }
    };
    let lane_port = manifest.swarm.lane_base_port.unwrap_or(3100).saturating_add((index as u16) + 1);
    res.isolation_mode = lane.mode.into();
    res.workdir = lane.dir.to_string_lossy().into();
    res.branch = lane.branch.clone();
    res.lane_port = lane_port;
    ctx.emit(
        "swarm.worker.started",
        json!({ "swarm_id": swarm_id, "task_id": task.id, "title": task.title, "worker": task.worker,
                "isolation": lane.mode, "workdir": res.workdir, "lane_port": lane_port }),
    );
    ctx.emit(
        "swarm.board",
        json!({
            "swarm_id": swarm_id,
            "post": SwarmBoardPost {
                id: new_id("post"),
                ts_ms: now_epoch_ms(),
                author: task.id.clone(),
                role: "worker".into(),
                kind: "started".into(),
                text: format!("Started {} via {} ({})", task.title, task.worker, lane.mode),
            }
        }),
    );

    manifest.routing.default_chain.retain(|w| w != &task.worker);
    manifest.routing.default_chain.insert(0, task.worker.clone());
    let peer_lines: Vec<String> = peers
        .iter()
        .filter(|(pid, _, _, _)| pid != &task.id)
        .map(|(pid, ptitle, pworker, pfiles)| {
            let owned = if pfiles.is_empty() {
                "other files".to_string()
            } else {
                pfiles.join(", ")
            };
            format!("- {} ({}) [{}]: owns {}", pid, ptitle, pworker, owned)
        })
        .collect();
    let peers_block = if peer_lines.is_empty() {
        String::new()
    } else {
        format!("\n<peer-lanes>\n{}\n</peer-lanes>", peer_lines.join("\n"))
    };
    let prompt = format!(
        "<swarm-context>\nSwarm ID: {}\nOverall Goal: {}\nYour Lane: {} — {}\nAssigned Worker: {}\nAssigned Isolated Port: {} (env PORT={} / SWEAT_LANE_PORT={})\nOwned Files: {}\nShared Colony Board (read-only/append): {}{}\nRules:\n- Work strictly inside your current isolated directory ({}).\n- If you start a dev server or local test server, bind to port {} so sibling lanes never collide.\n- Do NOT edit files owned by sibling lanes.\n- You may include `<swarm-note>short decision or status update</swarm-note>` in your final response to publish a clear note to the Colony Board.\n</swarm-context>\n\n{}",
        swarm_id,
        goal,
        task.id,
        task.title,
        task.worker,
        lane_port,
        lane_port,
        lane_port,
        if task.files.is_empty() { "(not restricted)".into() } else { task.files.join(", ") },
        board_path.display(),
        peers_block,
        lane.mode,
        lane_port,
        task.prompt
    );
    let lane_env = vec![
        ("SWEAT_LANE_PORT".to_string(), lane_port.to_string()),
        ("PORT".to_string(), lane_port.to_string()),
        ("SWEAT_SWARM_ID".to_string(), swarm_id.clone()),
        ("SWEAT_LANE_ID".to_string(), task.id.clone()),
    ];
    let outcome = agent_loop_with_env(&ctx, &manifest, &lane.dir, &prompt, &lane_env).await;

    res.status = if outcome.succeeded {
        "completed"
    } else if outcome.cancelled {
        "cancelled"
    } else if outcome.saw_rate_limit {
        "rate_limited"
    } else {
        "failed"
    }
    .into();
    res.winner_worker = outcome.winner_worker;
    res.model = outcome.winner_model;
    res.failover_timeline = outcome.timeline;
    res.output = if outcome.output.is_empty() {
        outcome.last_error
    } else {
        outcome.output
    };
    res.prompt_tokens = outcome.prompt_tokens;
    res.completion_tokens = outcome.completion_tokens;
    res.cost_usd = outcome.cost_usd;
    res.git_diff = match lane.mode {
        "git-worktree" => capture_workspace_git_diff(&lane.dir, 64 * 1024),
        _ => copy_diff(&root, &lane.dir, &lane.baseline),
    };
    res.baseline = lane.baseline;

    if res.status == "completed" && manifest.swarm.review_diffs && !res.git_diff.trim().is_empty() {
        res.review = review_lane(&ctx, &manifest, &lane.dir, &task, &res.git_diff).await;
    }
    res.elapsed_ms = started.elapsed().as_millis() as u64;
    ctx.store.record_telemetry(TelemetryEntry {
        id: new_id("tel"),
        ts_ms: now_epoch_ms(),
        session_id: None,
        category: "swarm".into(),
        name: format!("{}:{}", task.id, task.worker),
        status: res.status.clone(),
        elapsed_ms: res.elapsed_ms,
        tokens: res.prompt_tokens + res.completion_tokens,
        detail: task.title.clone(),
    });
    ctx.emit("swarm.worker.finished", serde_json::to_value(&res).unwrap_or_default());
    res
}

/// API workers need the harness to run their tools; CLI workers finish in a single step.
pub async fn agent_loop(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    dir: &Path,
    prompt: &str,
) -> FailoverChainOutcome {
    agent_loop_with_env(ctx, manifest, dir, prompt, &[]).await
}

pub async fn agent_loop_with_env(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    dir: &Path,
    prompt: &str,
    extra_env: &[(String, String)],
) -> FailoverChainOutcome {
    let base_sys = resolve_profile_prompt("default-coder");
    let env_ctx = crate::context::build_workspace_environment_context(dir);
    let system = format!("{}\n\n{}", base_sys, env_ctx);
    let tools = builtin_tool_schemas(manifest.mcp_gateway.enable_image_tool);
    let mut messages = vec![json!({ "role": "user", "content": prompt })];
    let (mut pt, mut ct, mut usd) = (0u64, 0u64, 0.0f64);
    let mut last_sig = String::new();
    let mut repeat_count = 0usize;
    loop {
        let mut out = execute_chain_with_failover(
            ctx,
            manifest,
            dir,
            &ChainRequest {
                system_prompt: &system,
                messages: &messages,
                tools: &tools,
                explicit_worker: None,
                smart_route: false,
                handoffs: false,
            },
        )
        .await;
        pt += out.prompt_tokens;
        ct += out.completion_tokens;
        usd += out.cost_usd;
        out.prompt_tokens = pt;
        out.completion_tokens = ct;
        out.cost_usd = usd;
        if !out.succeeded || out.tool_calls.is_empty() {
            return out;
        }
        if ctx.cancel.is_cancelled() {
            out.succeeded = false;
            out.cancelled = true;
            out.last_error = "cancelado pelo usuário".into();
            return out;
        }
        messages.push(json!({
            "role": "assistant", "content": out.output,
            "tool_calls": out.tool_calls.iter().map(|tc| json!({
                "id": tc.id, "type": "function",
                "function": { "name": tc.name, "arguments": tc.arguments.to_string() }
            })).collect::<Vec<_>>()
        }));
        let mut sig_parts = Vec::with_capacity(out.tool_calls.len());
        for tc in &out.tool_calls {
            sig_parts.push(format!("{}:{}", tc.name, tc.arguments));
            let tr = dispatch_tool(ctx, manifest, dir, &tc.id, &tc.name, &tc.arguments, extra_env).await;
            messages.push(json!({ "role": "tool", "tool_call_id": tc.id, "content": tr.output }));
        }
        let sig = sig_parts.join("|");
        if !sig.is_empty() && sig == last_sig {
            repeat_count += 1;
            if repeat_count >= 4 {
                messages.push(json!({
                    "role": "user",
                    "content": "<system-update kind=\"loop-guard\">You repeated the exact same tool call multiple times. Try a different approach or summarize your work and finish.</system-update>"
                }));
                repeat_count = 0;
            }
        } else {
            last_sig = sig;
            repeat_count = 0;
        }
    }
}

async fn review_lane(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    dir: &Path,
    task: &SwarmSubtask,
    diff: &str,
) -> Option<LaneReview> {
    let reviewer = manifest.routing.reviewer_worker.clone()?;
    if !manifest.workers.get(&reviewer)?.enabled {
        return None;
    }
    let mut ctx = ctx.clone();
    ctx.read_only = true;
    let prompt = format!(
        "Review this diff for the subtask \"{}\".\nTask: {}\n\n```diff\n{}\n```\n\nReject only for real defects: bugs, regressions, security problems or work that does not do the task. Do not edit files. Reply ONLY with JSON: {{\"approved\": true|false, \"notes\": \"short explanation\"}}",
        task.title, task.prompt, diff
    );
    let out = execute_chain_with_failover(
        &ctx,
        manifest,
        dir,
        &ChainRequest {
            system_prompt: "You are a meticulous code reviewer.",
            messages: &[json!({ "role": "user", "content": prompt })],
            tools: &[],
            explicit_worker: Some(&reviewer),
            smart_route: false,
            handoffs: false,
        },
    )
    .await;
    let verdict = extract_json(&out.output, '{', '}');
    Some(match verdict {
        Some(v) if v["approved"].is_boolean() => LaneReview {
            reviewer,
            approved: v["approved"] == true,
            notes: v["notes"].as_str().unwrap_or("").to_string(),
        },
        // An unreadable verdict must not count as approval.
        _ => LaneReview {
            reviewer,
            approved: false,
            notes: if out.succeeded {
                format!("revisão sem veredito claro: {}", out.output.chars().take(400).collect::<String>())
            } else {
                format!("revisor falhou: {}", out.last_error)
            },
        },
    })
}

fn extract_json(raw: &str, open: char, close: char) -> Option<Value> {
    let start = raw.find(open)?;
    let end = raw.rfind(close)?;
    (end > start).then(|| serde_json::from_str(&raw[start..=end]).ok())?
}

/// Robust JSON array extractor for CLI orchestrators (Claude Code, Codex, OpenCode, Gemini) that
/// often emit log prefixes (`[INFO]`, `[codex]`) or Markdown prose around the JSON plan.
fn extract_json_array(raw: &str) -> Option<Value> {
    // 1. Check fenced ```json ... ``` or ``` ... ``` blocks first (preferring the last valid array).
    let mut best: Option<Value> = None;
    let mut rest = raw;
    while let Some(fence) = rest.find("```") {
        let after = &rest[fence + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let body = &after[body_start..];
        let Some(end) = body.find("```") else { break };
        let candidate = body[..end].trim();
        if let Ok(v) = serde_json::from_str::<Value>(candidate) {
            if v.is_array() {
                best = Some(v);
            }
        }
        rest = &body[end + 3..];
    }
    if best.is_some() {
        return best;
    }

    // 2. Scan balanced `[...]` slices respecting JSON string quotes and escapes.
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let mut depth = 0usize;
            let mut in_str = false;
            let mut esc = false;
            let mut j = i;
            while j < bytes.len() {
                let b = bytes[j];
                if in_str {
                    if esc {
                        esc = false;
                    } else if b == b'\\' {
                        esc = true;
                    } else if b == b'"' {
                        in_str = false;
                    }
                } else if b == b'"' {
                    in_str = true;
                } else if b == b'[' {
                    depth += 1;
                } else if b == b']' {
                    depth -= 1;
                    if depth == 0 {
                        if let Ok(v) = serde_json::from_str::<Value>(&raw[i..=j]) {
                            if v.as_array().is_some_and(|a| a.iter().any(|x| x.is_object())) {
                                best = Some(v);
                            }
                        }
                        i = j;
                        break;
                    }
                }
                j += 1;
            }
        }
        i += 1;
    }
    best.or_else(|| extract_json(raw, '[', ']'))
}

/// Extracts optional `<swarm-note>...</swarm-note>` tags from a CLI/API worker reply so agents can
/// publish crisp decisions/updates onto the Swarm Colony Board without polluting summaries.
pub fn extract_swarm_notes(raw: &str) -> (String, Vec<String>) {
    const OPEN: &str = "<swarm-note>";
    const CLOSE: &str = "</swarm-note>";
    let mut cleaned = String::new();
    let mut notes = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find(OPEN) {
        let body = &rest[start + OPEN.len()..];
        let Some(end) = body.find(CLOSE) else { break };
        cleaned.push_str(&rest[..start]);
        let note = body[..end].trim();
        if !note.is_empty() {
            notes.push(note.chars().take(500).collect());
        }
        rest = &body[end + CLOSE.len()..];
    }
    cleaned.push_str(rest);
    (cleaned.trim().to_string(), notes)
}

fn init_board_file(path: &Path, swarm_id: &str, orchestrator: &str, goal: &str, subtasks: &[SwarmSubtask]) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut md = format!(
        "# Sweat Colony Board ({swarm_id})\n\n- **Coordinator:** `{orchestrator}`\n- **Goal:** {goal}\n\n## Planned Lanes\n"
    );
    for t in subtasks {
        let files = if t.files.is_empty() { "(unrestricted)".into() } else { t.files.join(", ") };
        md.push_str(&format!("- **{}** (`{}` · `{}`): {}\n", t.id, t.worker, files, t.title));
    }
    md.push_str("\n## Activity\n");
    let _ = fs::write(path, md);
}

fn append_board_file(path: &Path, author: &str, text: &str) {
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "- **[{}]** {}", author, text.replace('\n', " "));
    }
}

async fn plan_subtasks(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    workdir: &Path,
    orchestrator: &str,
    goal: &str,
    pool: &[String],
) -> Vec<SwarmSubtask> {
    let mut plan_ctx = ctx.clone();
    plan_ctx.read_only = true;
    plan_ctx.lane = Some("orchestrator".into());
    let described: Vec<String> = pool
        .iter()
        .map(|id| {
            let role = manifest.workers.get(id).and_then(|w| w.role.clone()).unwrap_or_default();
            let kind = manifest.workers.get(id).map(|w| w.worker_type.as_str()).unwrap_or("worker");
            format!("- {} (type: {}, role: {})", id, kind, if role.is_empty() { "general".into() } else { role })
        })
        .collect();
    let env_ctx = crate::context::build_workspace_environment_context(workdir);
    let system_prompt = format!("{}\n\n{}", resolve_profile_prompt("swarm-orchestrator"), env_ctx);
    let prompt = format!(
        "Goal: {}\n\nAvailable workers:\n{}\n\nPlan only; do not edit files. Return ONLY a JSON array of 1-5 subtasks that touch non-overlapping files: [{{\"id\":\"t1\",\"title\":\"...\",\"worker\":\"<one of the workers>\",\"files\":[\"...\"],\"prompt\":\"self-contained instructions\"}}]",
        goal,
        described.join("\n")
    );
    let out = execute_chain_with_failover(
        &plan_ctx,
        manifest,
        workdir,
        &ChainRequest {
            system_prompt: &system_prompt,
            messages: &[json!({ "role": "user", "content": prompt })],
            tools: &[],
            explicit_worker: Some(orchestrator),
            smart_route: false,
            handoffs: false,
        },
    )
    .await;
    if out.succeeded {
        if let Some(tasks) = parse_subtasks(&out.output, pool) {
            return tasks;
        }
    }
    // Inventing a split without a plan makes lanes collide, so fall back to one honest lane.
    vec![SwarmSubtask {
        id: "t1".into(),
        title: "Full task (orchestrator did not return a structured plan)".into(),
        worker: pool[0].clone(),
        model: None,
        prompt: goal.to_string(),
        files: vec![],
    }]
}

/// N lanes with the same goal. With one worker in the pool every lane uses that same model/program;
/// with several, they are handed out round-robin. `n` is clamped to [1, SWARM_MAX_LANES].
fn fixed_lanes(pool: &[String], goal: &str, n: usize) -> Vec<SwarmSubtask> {
    let n = n.clamp(1, SWARM_MAX_LANES);
    (1..=n)
        .map(|i| SwarmSubtask {
            id: format!("t{}", i),
            title: if n == 1 { "Full task".into() } else { format!("Lane {}/{}", i, n) },
            worker: pool[(i - 1) % pool.len()].clone(),
            model: None,
            prompt: goal.to_string(),
            files: vec![],
        })
        .collect()
}

fn parse_subtasks(raw: &str, pool: &[String]) -> Option<Vec<SwarmSubtask>> {
    let v = extract_json_array(raw)?;
    let mut out: Vec<SwarmSubtask> = Vec::new();
    for (i, item) in v.as_array()?.iter().take(8).enumerate() {
        let prompt = item["prompt"].as_str().unwrap_or("").trim();
        if prompt.is_empty() {
            continue;
        }
        let mut id = item["id"].as_str().unwrap_or("").to_string();
        if id.is_empty() || out.iter().any(|t| t.id == id) {
            id = format!("t{}", i + 1);
        }
        out.push(SwarmSubtask {
            id,
            title: item["title"].as_str().unwrap_or("Subtask").to_string(),
            // The orchestrator may name a worker outside the pool the user chose.
            worker: item["worker"]
                .as_str()
                .filter(|w| pool.iter().any(|p| p == w))
                .map(str::to_string)
                .unwrap_or_else(|| pool[i % pool.len()].clone()),
            model: item["model"].as_str().map(str::to_string),
            prompt: prompt.to_string(),
            files: item["files"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
        });
    }
    (!out.is_empty()).then_some(out)
}

// ---- Isolation ----

/// Keeps lanes out of `git status` without touching the project's own `.gitignore`.
fn ignore_lane_dir(root: &Path) {
    let Ok(rel) = git(root, &["rev-parse", "--git-path", "info/exclude"]) else {
        return;
    };
    let path = root.join(rel.trim());
    let current = fs::read_to_string(&path).unwrap_or_default();
    if !current.lines().any(|l| l.trim() == ".sweat-tmp/") {
        if let Some(p) = path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let sep = if current.is_empty() || current.ends_with('\n') { "" } else { "\n" };
        let _ = fs::write(&path, format!("{}{}.sweat-tmp/\n", current, sep));
    }
}

fn prepare_lane(root: &Path, swarm_id: &str, index: usize, worktree: bool) -> Result<Lane, String> {
    let base = root.join(".sweat-tmp").join("worktrees").join(swarm_id);
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let dir = base.join(format!("w{}", index));
    if worktree {
        let branch = format!("sweat/{}-w{}", swarm_id, index);
        git(root, &["worktree", "add", "-b", &branch, &dir.to_string_lossy(), "HEAD"])?;
        return Ok(Lane { dir, mode: "git-worktree", branch: Some(branch), baseline: BTreeMap::new() });
    }
    let mut files = Vec::new();
    list_files(root, root, &mut files)?;
    let mut total = 0u64;
    let mut baseline = BTreeMap::new();
    for rel in files {
        let bytes = fs::read(root.join(&rel)).map_err(|e| format!("{}: {}", rel, e))?;
        total += bytes.len() as u64;
        if total > COPY_MAX_BYTES {
            return Err("projeto grande demais para copiar; use um repositório Git com ao menos um commit".into());
        }
        write_file(&dir.join(&rel), &bytes)?;
        baseline.insert(rel, hash(&bytes));
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(Lane { dir, mode: "subdir", branch: None, baseline })
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    fs::write(path, bytes).map_err(|e| format!("{}: {}", path.display(), e))
}

fn list_files(dir: &Path, root: &Path, out: &mut Vec<String>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() && !COPY_SKIP.contains(&name.as_str()) {
            list_files(&entry.path(), root, out)?;
        } else if kind.is_file() {
            if out.len() >= COPY_MAX_FILES {
                return Err(format!(
                    "mais de {} arquivos; use um repositório Git com ao menos um commit",
                    COPY_MAX_FILES
                ));
            }
            if let Ok(rel) = entry.path().strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(())
}

/// Files the lane added, changed or removed relative to the copy it started from.
fn copy_changes(lane: &Path, baseline: &BTreeMap<String, String>) -> Vec<String> {
    let mut now = Vec::new();
    let _ = list_files(lane, lane, &mut now);
    let mut changed: Vec<String> = now
        .iter()
        .filter(|rel| fs::read(lane.join(rel)).ok().map(|b| hash(&b)).as_ref() != baseline.get(*rel))
        .cloned()
        .collect();
    changed.extend(baseline.keys().filter(|k| !now.contains(k)).cloned());
    changed.sort();
    changed
}

fn copy_diff(root: &Path, lane: &Path, baseline: &BTreeMap<String, String>) -> String {
    let mut text = String::new();
    for rel in copy_changes(lane, baseline) {
        let side = |base: &Path| {
            let p = base.join(&rel);
            if p.is_file() { p.to_string_lossy().to_string() } else { "/dev/null".into() }
        };
        let out = std_command("git")
            .args(["diff", "--no-color", "--no-index", "--", &side(root), &side(lane)])
            .output();
        match out {
            Ok(o) if !o.stdout.is_empty() => text.push_str(&String::from_utf8_lossy(&o.stdout)),
            _ => text.push_str(&format!("alterado: {}\n", rel)),
        }
        if crate::proc::truncate_utf8(&mut text, 64 * 1024) {
            text.push_str("\n... [diff truncated]");
            break;
        }
    }
    text
}

// ---- Persistence ----

#[derive(Serialize, Deserialize)]
struct SavedRun {
    run: SwarmRunResult,
    baselines: BTreeMap<String, BTreeMap<String, String>>,
}

/// Keeps lanes mergeable after the app is closed.
pub fn save_run(store_root: &Path, run: &SwarmRunResult) -> Result<(), String> {
    let saved = SavedRun {
        run: run.clone(),
        baselines: run.workers.iter().map(|w| (w.task_id.clone(), w.baseline.clone())).collect(),
    };
    let body = serde_json::to_vec(&saved).map_err(|e| e.to_string())?;
    crate::proc::atomic_write(&store_root.join("swarms").join(format!("{}.json", run.swarm_id)), &body)
}

pub fn list_runs(store_root: &Path, limit: usize) -> Vec<SwarmRunResult> {
    let mut files: Vec<PathBuf> = fs::read_dir(store_root.join("swarms"))
        .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect())
        .unwrap_or_default();
    // Ids start with a hex timestamp, so names sort chronologically.
    files.sort();
    files
        .iter()
        .rev()
        .take(limit)
        .filter_map(|p| serde_json::from_slice::<SavedRun>(&fs::read(p).ok()?).ok())
        .map(|mut s| {
            for w in &mut s.run.workers {
                w.baseline = s.baselines.remove(&w.task_id).unwrap_or_default();
            }
            s.run
        })
        .collect()
}

// ---- Merge / discard ----

/// Merges approved, completed lanes. Anything that cannot be merged keeps its branch or folder.
///
/// `only` merges a single lane even when the reviewer rejected it: the person has the last word.
pub fn merge_swarm(run: &mut SwarmRunResult, only: Option<&str>) {
    merge_swarm_with_gate(run, only, None);
}

fn is_generated_lockfile(path: &str) -> bool {
    let name = Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(path);
    matches!(
        name,
        "Cargo.lock"
            | "package-lock.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "uv.lock"
            | "Gemfile.lock"
    )
}

fn run_merge_gate(lane: &Path, gate_cmd: &str) -> Result<String, String> {
    let mut cmd = if cfg!(windows) {
        let mut c = std_command("powershell");
        let script = format!(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; {}\nif ($null -ne $LASTEXITCODE) {{ exit $LASTEXITCODE }}",
            gate_cmd
        );
        c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        c
    } else {
        let mut c = std_command("sh");
        c.args(["-lc", gate_cmd]);
        c
    };
    let out = cmd
        .current_dir(lane)
        .output()
        .map_err(|e| format!("merge gate spawn error: {}", e))?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .trim()
    .chars()
    .take(1_500)
    .collect::<String>();
    if out.status.success() {
        Ok(combined)
    } else {
        Err(if combined.is_empty() {
            format!("merge gate exited with {:?}", out.status.code())
        } else {
            combined
        })
    }
}

/// Merges completed lanes after running an optional fail-closed Merge Gate command inside each lane
/// and auto-handling trivial generated lockfile conflicts (`Cargo.lock`, `package-lock.json`, etc.).
pub fn merge_swarm_with_gate(run: &mut SwarmRunResult, only: Option<&str>, gate_cmd: Option<&str>) {
    let root = PathBuf::from(&run.root);
    let gate = gate_cmd.map(str::trim).filter(|s| !s.is_empty());
    let mut merged = Vec::new();
    let mut notes = Vec::new();
    for w in &mut run.workers {
        if w.status == "merged" || only.is_some_and(|id| id != w.task_id) {
            continue;
        }
        if w.status != "completed" {
            notes.push(format!("{}: ignorada ({})", w.task_id, w.status));
            continue;
        }
        if let Some(r) = w.review.as_ref().filter(|r| !r.approved && only.is_none()) {
            notes.push(format!("{}: reprovada por {} — {}", w.task_id, r.reviewer, r.notes));
            continue;
        }
        let lane = PathBuf::from(&w.workdir);
        if let Some(cmd_str) = gate {
            match run_merge_gate(&lane, cmd_str) {
                Ok(out) => {
                    w.merge_gate_passed = Some(true);
                    w.merge_gate_output = Some(out);
                }
                Err(err) => {
                    w.merge_gate_passed = Some(false);
                    w.merge_gate_output = Some(err.clone());
                    notes.push(format!("{}: Merge Gate falhou ({})", w.task_id, err.lines().next().unwrap_or("")));
                    continue;
                }
            }
        }
        let result = match &w.branch {
            Some(branch) => merge_branch(&root, &lane, branch, w),
            None => merge_copy(&root, &lane, &w.baseline),
        };
        match result {
            Ok(note) => {
                merged.push(w.task_id.clone());
                if let Some(extra) = note {
                    notes.push(format!("{}: {}", w.task_id, extra));
                }
                remove_lane(&root, w);
                w.status = "merged".into();
            }
            Err(e) => notes.push(format!("{}: {}", w.task_id, e)),
        }
    }
    run.merged |= !merged.is_empty();
    run.merge_summary = format!(
        "{} lane(s) mesclada(s){}{}",
        merged.len(),
        if merged.is_empty() { String::new() } else { format!(": {}", merged.join(", ")) },
        if notes.is_empty() { String::new() } else { format!(". Notas: {}", notes.join("; ")) }
    );
}

fn merge_branch(root: &Path, lane: &Path, branch: &str, w: &SwarmWorkerOutcome) -> Result<Option<String>, String> {
    git(lane, &["add", "-A"])?;
    if !git(lane, &["status", "--porcelain"])?.trim().is_empty() {
        let msg = format!("swarm({}): {}", w.task_id, w.title);
        let identity = ["-c", "user.name=Sweat Swarm", "-c", "user.email=swarm@localhost"];
        git(lane, &["commit", "-q", "-m", &msg]).or_else(|_| {
            // Machines without a configured Git identity.
            git(lane, &[&identity[..], &["commit", "-q", "-m", &msg]].concat())
        })?;
    }
    match git(root, &["merge", "--no-ff", "--no-edit", branch]) {
        Ok(_) => Ok(None),
        Err(e) => {
            // Check whether every conflicted file is a generated lockfile; if so, keep main's copy
            // and finish the merge cleanly instead of blocking the entire lane.
            let conflicted: Vec<String> = git(root, &["diff", "--name-only", "--diff-filter=U"])
                .unwrap_or_default()
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            if !conflicted.is_empty() && conflicted.iter().all(|f| is_generated_lockfile(f)) {
                let mut ok = true;
                for lf in &conflicted {
                    if git(root, &["checkout", "--ours", "--", lf]).is_err()
                        || git(root, &["add", "--", lf]).is_err()
                    {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let identity = ["-c", "user.name=Sweat Swarm", "-c", "user.email=swarm@localhost"];
                    let committed = git(root, &["commit", "--no-edit"]).or_else(|_| {
                        git(root, &[&identity[..], &["commit", "--no-edit"]].concat())
                    });
                    if committed.is_ok() {
                        return Ok(Some(format!(
                            "lockfile(s) mantidos de main ({}); rode o gerenciador de pacotes para regenerar",
                            conflicted.join(", ")
                        )));
                    }
                }
            }
            let _ = git(root, &["merge", "--abort"]);
            Err(format!("conflito, branch {} preservada ({})", branch, e.lines().next().unwrap_or("")))
        }
    }
}

fn merge_copy(root: &Path, lane: &Path, baseline: &BTreeMap<String, String>) -> Result<Option<String>, String> {
    let changes = copy_changes(lane, baseline);
    let conflicts: Vec<&String> = changes
        .iter()
        .filter(|rel| fs::read(root.join(rel)).ok().map(|b| hash(&b)).as_ref() != baseline.get(*rel))
        .collect();
    if !conflicts.is_empty() {
        return Err(format!("conflito em {:?}; cópia preservada em {}", conflicts, lane.display()));
    }
    for rel in &changes {
        match fs::read(lane.join(rel)) {
            Ok(bytes) => write_file(&root.join(rel), &bytes)?,
            Err(_) => fs::remove_file(root.join(rel)).map_err(|e| format!("{}: {}", rel, e))?,
        }
    }
    Ok(None)
}

fn remove_lane(root: &Path, w: &SwarmWorkerOutcome) {
    let lane = PathBuf::from(&w.workdir);
    // Defence in depth: only ever delete inside the folder the Swarm itself created.
    if w.workdir.is_empty() || !lane.starts_with(root.join(".sweat-tmp").join("worktrees")) {
        return;
    }
    match &w.branch {
        Some(b) => {
            let _ = git(root, &["worktree", "remove", "--force", &w.workdir]);
            let _ = git(root, &["branch", "-D", b]);
        }
        None => {
            let _ = fs::remove_dir_all(&lane);
        }
    }
    if let Some(parent) = lane.parent() {
        let _ = fs::remove_dir(parent);
    }
}

pub fn discard_swarm(run: &mut SwarmRunResult) {
    let root = PathBuf::from(&run.root);
    for w in &run.workers {
        remove_lane(&root, w);
    }
    run.discarded = true;
    run.merge_summary = "Lanes descartadas.".into();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(git_repo: bool) -> PathBuf {
        let root = std::env::temp_dir().join(new_id("sweat_swarm"));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), "a\n").unwrap();
        fs::write(root.join("b.txt"), "b\n").unwrap();
        if git_repo {
            git(&root, &["init", "-q"]).unwrap();
            git(&root, &["config", "core.autocrlf", "false"]).unwrap();
            git(&root, &["config", "user.name", "t"]).unwrap();
            git(&root, &["config", "user.email", "t@t"]).unwrap();
            git(&root, &["add", "-A"]).unwrap();
            git(&root, &["commit", "-q", "-m", "init"]).unwrap();
        }
        root
    }

    fn run_with(root: &Path, worktree: bool, edits: &[(&str, &str)]) -> SwarmRunResult {
        let workers = edits
            .iter()
            .enumerate()
            .map(|(i, (file, text))| {
                let lane = prepare_lane(root, "swm_t", i + 1, worktree).unwrap();
                fs::write(lane.dir.join(file), text).unwrap();
                SwarmWorkerOutcome {
                    task_id: format!("t{}", i + 1),
                    title: "x".into(),
                    workdir: lane.dir.to_string_lossy().into(),
                    branch: lane.branch,
                    baseline: lane.baseline,
                    status: "completed".into(),
                    ..Default::default()
                }
            })
            .collect();
        SwarmRunResult {
            swarm_id: "swm_t".into(),
            goal: "g".into(),
            root: root.to_string_lossy().into(),
            orchestrator: "o".into(),
            isolation: "x".into(),
            status: "completed".into(),
            merged: false,
            discarded: false,
            merge_summary: String::new(),
            total_cost_usd: 0.0,
            created_at_ms: 0,
            board: vec![],
            workers,
        }
    }

    #[test]
    fn merges_clean_lanes_and_preserves_conflicts() {
        for worktree in [true, false] {
            let root = setup(worktree);
            if worktree {
                ignore_lane_dir(&root);
                assert!(!git(&root, &["status", "--porcelain"]).unwrap().contains(".sweat-tmp"));
            }
            let run = run_with(&root, worktree, &[("a.txt", "a1\n"), ("new.txt", "n\n"), ("a.txt", "a2\n")]);
            save_run(&root, &run).unwrap();
            let mut run = list_runs(&root, 5).remove(0);
            merge_swarm(&mut run, None);
            assert!(run.merged, "{}", run.merge_summary);
            assert!(run.merge_summary.starts_with("2 lane"), "{}", run.merge_summary);
            assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a1\n");
            assert!(root.join("new.txt").exists());
            let kept = PathBuf::from(&run.workers[2].workdir);
            assert_eq!(fs::read_to_string(kept.join("a.txt")).unwrap(), "a2\n");
            discard_swarm(&mut run);
            assert!(!kept.exists());
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn rejected_lane_is_not_merged() {
        let root = setup(false);
        let mut run = run_with(&root, false, &[("a.txt", "ruim\n")]);
        run.workers[0].review = Some(LaneReview {
            reviewer: "r".into(),
            approved: false,
            notes: "bug".into(),
        });
        merge_swarm(&mut run, None);
        assert!(!run.merged);
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a\n");
        // The person can still accept that lane explicitly.
        let id = run.workers[0].task_id.clone();
        merge_swarm(&mut run, Some("outra"));
        assert!(!run.merged);
        merge_swarm(&mut run, Some(&id));
        assert!(run.merged, "{}", run.merge_summary);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn fixed_count_lanes_use_the_same_worker_and_goal() {
        let same = vec!["codex-sub".to_string()];
        let lanes = fixed_lanes(&same, "criar endpoint", 5);
        assert_eq!(lanes.len(), 5);
        assert!(lanes.iter().all(|t| t.worker == "codex-sub" && t.prompt == "criar endpoint"));
        assert_ne!(lanes[0].id, lanes[4].id);
        assert_eq!(fixed_lanes(&same, "x", 0).len(), 1);
        assert_eq!(fixed_lanes(&same, "x", 999).len(), SWARM_MAX_LANES);
        let mixed = vec!["a".to_string(), "b".to_string()];
        let round = fixed_lanes(&mixed, "x", 3);
        assert_eq!((round[0].worker.as_str(), round[1].worker.as_str(), round[2].worker.as_str()), ("a", "b", "a"));
    }

    #[test]
    fn run_worker_selection_overrides_the_manifest_pool() {
        let mut m = HarnessManifest::default();
        for id in ["a", "b", "c"] {
            m.workers.insert(id.into(), crate::config::WorkerConfig { worker_type: "api".into(), model: Some(format!("m-{id}")), enabled: true, ..Default::default() });
        }
        m.swarm.workers = vec!["a".into(), "b".into(), "c".into()];
        // Same model for every lane: a single chosen worker.
        assert_eq!(worker_pool_with(&m, &["b".into()]), vec!["b".to_string()]);
        // No choice: the manifest pool; an unknown/disabled name is ignored.
        assert_eq!(worker_pool_with(&m, &[]), vec!["a".to_string(), "b".to_string(), "c".to_string()]);
        assert_eq!(worker_pool_with(&m, &["zzz".into()]), vec!["a".to_string(), "b".to_string(), "c".to_string()]);
    }

    #[test]
    fn plan_only_uses_workers_from_the_pool() {
        let pool = vec!["a".to_string(), "b".to_string()];
        let raw = "Plano:\n[{\"id\":\"t1\",\"worker\":\"zzz\",\"prompt\":\"x\"},{\"id\":\"t1\",\"worker\":\"b\",\"prompt\":\"y\"},{\"prompt\":\"\"}]";
        let t = parse_subtasks(raw, &pool).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!((t[0].worker.as_str(), t[1].worker.as_str()), ("a", "b"));
        assert_ne!(t[0].id, t[1].id);
    }

    #[test]
    fn resolve_or_synthesize_worker_matches_aliases_and_probed_models() {
        let mut m = HarnessManifest::default();
        m.workers.insert(
            "claude-sub".into(),
            crate::config::WorkerConfig {
                worker_type: "cli-bridge".into(),
                preset: Some("claude".into()),
                command: Some("claude".into()),
                enabled: true,
                ..Default::default()
            },
        );
        m.routers.insert(
            "openrouter".into(),
            crate::config::RouterConfig {
                base_url: "https://openrouter.ai/api/v1".into(),
                api_key_env: "OPENROUTER_API_KEY".into(),
                ..Default::default()
            },
        );
        let mut probed = BTreeMap::new();
        probed.insert(
            "openrouter".into(),
            crate::store::ProbedRouterRecord {
                router_id: "openrouter".into(),
                base_url: "https://openrouter.ai/api/v1".into(),
                endpoint_used: "https://openrouter.ai/api/v1/models".into(),
                provider_format: "openrouter".into(),
                models: vec!["openai/gpt-4.1".into(), "anthropic/claude-sonnet-4-6".into()],
                probed_at_ms: 0,
                elapsed_ms: 10,
                error: None,
            },
        );
        // CLI shorthand resolves to claude-sub
        assert_eq!(
            resolve_or_synthesize_worker(&mut m, &probed, "claude", None).as_deref(),
            Some("claude-sub")
        );
        // Probed API model synthesizes an ephemeral API worker on openrouter
        let synth = resolve_or_synthesize_worker(&mut m, &probed, "gpt-4.1", None).unwrap();
        let w = m.workers.get(&synth).unwrap();
        assert_eq!(w.worker_type, "api");
        assert_eq!(w.router.as_deref(), Some("openrouter"));
        assert_eq!(w.model.as_deref(), Some("openai/gpt-4.1"));
    }

    #[test]
    fn cli_orchestrator_plan_with_log_brackets_and_swarm_notes_parse_cleanly() {
        let pool = vec!["claude-sub".to_string(), "codex-sub".to_string()];
        let noisy_cli_out = "[INFO] Inspecting workspace [2 files]\nSure! Here is the plan:\n```json\n[\n  {\"id\":\"t1\",\"title\":\"Backend\",\"worker\":\"claude-sub\",\"files\":[\"src/a.rs\"],\"prompt\":\"Build API\"},\n  {\"id\":\"t2\",\"title\":\"Tests\",\"worker\":\"codex-sub\",\"files\":[\"tests/b.rs\"],\"prompt\":\"Add tests\"}\n]\n```\nDone [ok].";
        let tasks = parse_subtasks(noisy_cli_out, &pool).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].worker, "claude-sub");
        assert_eq!(tasks[1].worker, "codex-sub");

        let (cleaned, notes) = extract_swarm_notes(
            "Implemented endpoint.\n<swarm-note>Added /api/search returning JSON array</swarm-note>\nAll tests pass.",
        );
        assert_eq!(notes, vec!["Added /api/search returning JSON array".to_string()]);
        assert!(cleaned.contains("Implemented endpoint.") && cleaned.contains("All tests pass."));
    }

    #[test]
    fn merge_gate_blocks_failing_lane_and_allows_passing_lane() {
        let root = setup(true);
        let mut run = run_with(&root, true, &[("a.txt", "changed-by-lane\n")]);
        let fail_cmd = if cfg!(windows) { "Write-Error 'tests failed'; exit 1" } else { "echo tests failed >&2; exit 1" };
        merge_swarm_with_gate(&mut run, None, Some(fail_cmd));
        assert!(!run.merged);
        assert_eq!(run.workers[0].status, "completed");
        assert_eq!(run.workers[0].merge_gate_passed, Some(false));
        assert!(run.merge_summary.contains("Merge Gate"));

        let pass_cmd = if cfg!(windows) { "Write-Output 'ok'; exit 0" } else { "echo ok; exit 0" };
        merge_swarm_with_gate(&mut run, None, Some(pass_cmd));
        assert!(run.merged);
        assert_eq!(run.workers[0].status, "merged");
        assert_eq!(run.workers[0].merge_gate_passed, Some(true));
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap().trim(), "changed-by-lane");
        assert!(is_generated_lockfile("Cargo.lock"));
        assert!(is_generated_lockfile("web/package-lock.json"));
        assert!(!is_generated_lockfile("src/main.rs"));
        let _ = fs::remove_dir_all(&root);
    }
}
