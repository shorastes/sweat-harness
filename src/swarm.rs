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

const LANE_MAX_STEPS: usize = 24;
const COPY_MAX_FILES: usize = 5_000;
const COPY_MAX_BYTES: u64 = 200 * 1024 * 1024;
const COPY_SKIP: &[&str] = &[".git", ".sweat-tmp", "node_modules", "target", ".venv", ".blood"];

/// Per-run overrides chosen in the launcher UI (or CLI). Missing fields fall back to the manifest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SwarmOptions {
    /// Restrict the pool to these workers (empty = manifest pool / failover chain).
    pub workers: Vec<String>,
    /// How many lanes to run. When set, the orchestrator plan is not used and every lane gets the
    /// same goal in its own copy, so N identical processes compete on the same task.
    pub count: Option<usize>,
    /// Concurrency cap for this run (lane semaphore); falls back to `swarm.max_parallel`.
    pub max_parallel: Option<usize>,
}

/// Hard ceiling for lanes in one run: each lane is a full copy/worktree plus a model process.
pub const SWARM_MAX_LANES: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmSubtask {
    pub id: String,
    pub title: String,
    pub worker: String,
    pub prompt: String,
    #[serde(default)]
    pub files: Vec<String>,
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
    /// "git-worktree" | "subdir"
    pub isolation_mode: String,
    pub workdir: String,
    pub branch: Option<String>,
    pub status: String, // "completed" | "rate_limited" | "failed" | "cancelled"
    pub failover_timeline: String,
    pub output: String,
    pub git_diff: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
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
    let pool = worker_pool_with(manifest, &options.workers);
    if pool.is_empty() {
        return Err("nenhum worker ativo no pool do Swarm".into());
    }
    let fixed_count = options.count.map(|n| n.clamp(1, SWARM_MAX_LANES));
    let usable = |id: &str| manifest.workers.get(id).is_some_and(|w| w.enabled);
    let orchestrator = if usable(&manifest.swarm.orchestrator) {
        manifest.swarm.orchestrator.clone()
    } else {
        pool[0].clone()
    };
    let swarm_id = new_id("swm");
    ctx.emit(
        "swarm.started",
        json!({ "swarm_id": swarm_id, "orchestrator": orchestrator, "goal": goal }),
    );

    let subtasks = match (explicit_tasks, fixed_count) {
        (Some(list), _) if !list.is_empty() => list,
        // Fixed N lanes: everyone gets the same goal, so the user picks "same model, N processes"
        // and every lane competes on the whole task.
        (_, Some(n)) => fixed_lanes(&pool, goal, n),
        _ => plan_subtasks(ctx, manifest, workdir, &orchestrator, goal, &pool).await,
    };
    if ctx.cancel.is_cancelled() {
        return Err("cancelado pelo usuário".into());
    }
    ctx.emit("swarm.planned", json!({ "swarm_id": swarm_id, "subtasks": subtasks }));

    let use_worktree = manifest.swarm.isolation != "subdir"
        && git(workdir, &["rev-parse", "--verify", "HEAD"]).is_ok();
    if use_worktree || git(workdir, &["rev-parse", "--git-dir"]).is_ok() {
        ignore_lane_dir(workdir);
    }

    let parallelism = options
        .max_parallel
        .unwrap_or(manifest.swarm.max_parallel)
        .clamp(1, SWARM_MAX_LANES);
    let slots = Arc::new(tokio::sync::Semaphore::new(parallelism));
    let mut handles = Vec::new();
    for (idx, task) in subtasks.into_iter().enumerate() {
        let mut lane_ctx = ctx.clone();
        lane_ctx.lane = Some(task.id.clone());
        let manifest = manifest.clone();
        let root = workdir.to_path_buf();
        let swarm_id = swarm_id.clone();
        let slots = slots.clone();
        handles.push(tokio::spawn(async move {
            let _slot = slots.acquire_owned().await;
            run_lane(lane_ctx, manifest, root, swarm_id, idx + 1, task, use_worktree).await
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

    let all_ok = workers.iter().all(|w| w.status == "completed");
    let mut result = SwarmRunResult {
        swarm_id,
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
        merge_summary: "Diffs prontos para revisão; nada foi mesclado ainda.".into(),
        workers,
    };
    if auto_merge && !ctx.cancel.is_cancelled() {
        merge_swarm(&mut result, None);
    }
    ctx.emit(
        "swarm.finished",
        json!({ "swarm_id": result.swarm_id, "status": result.status, "merge_summary": result.merge_summary }),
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

async fn run_lane(
    ctx: RunCtx,
    mut manifest: HarnessManifest,
    root: PathBuf,
    swarm_id: String,
    index: usize,
    task: SwarmSubtask,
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
    res.isolation_mode = lane.mode.into();
    res.workdir = lane.dir.to_string_lossy().into();
    res.branch = lane.branch.clone();
    ctx.emit(
        "swarm.worker.started",
        json!({ "swarm_id": swarm_id, "task_id": task.id, "title": task.title, "worker": task.worker,
                "isolation": lane.mode, "workdir": res.workdir }),
    );

    manifest.routing.default_chain.retain(|w| w != &task.worker);
    manifest.routing.default_chain.insert(0, task.worker.clone());
    let prompt = format!(
        "Swarm subtask [{} — {}]\nOwned files: {}\nWork only inside the current directory; other agents own the remaining files.\n\n{}",
        task.id,
        task.title,
        if task.files.is_empty() { "(not restricted)".into() } else { task.files.join(", ") },
        task.prompt
    );
    let outcome = agent_loop(&ctx, &manifest, &lane.dir, &prompt).await;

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
    res.failover_timeline = outcome.timeline;
    res.output = if outcome.output.is_empty() {
        outcome.last_error
    } else {
        outcome.output
    };
    res.prompt_tokens = outcome.prompt_tokens;
    res.completion_tokens = outcome.completion_tokens;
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
    let system = resolve_profile_prompt("default-coder");
    let tools = builtin_tool_schemas(manifest.mcp_gateway.enable_image_tool);
    let mut messages = vec![json!({ "role": "user", "content": prompt })];
    let (mut pt, mut ct) = (0, 0);
    let mut step = 0;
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
        out.prompt_tokens = pt;
        out.completion_tokens = ct;
        step += 1;
        if !out.succeeded || out.tool_calls.is_empty() {
            return out;
        }
        if step >= LANE_MAX_STEPS || ctx.cancel.is_cancelled() {
            out.succeeded = false;
            out.cancelled = ctx.cancel.is_cancelled();
            out.last_error = format!("limite de {} passos atingido", LANE_MAX_STEPS);
            return out;
        }
        messages.push(json!({
            "role": "assistant", "content": out.output,
            "tool_calls": out.tool_calls.iter().map(|tc| json!({
                "id": tc.id, "type": "function",
                "function": { "name": tc.name, "arguments": tc.arguments.to_string() }
            })).collect::<Vec<_>>()
        }));
        for tc in &out.tool_calls {
            let tr = dispatch_tool(ctx, manifest, dir, &tc.id, &tc.name, &tc.arguments, &[]).await;
            messages.push(json!({ "role": "tool", "tool_call_id": tc.id, "content": tr.output }));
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
            format!("- {} (role: {})", id, if role.is_empty() { "general".into() } else { role })
        })
        .collect();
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
            system_prompt: &resolve_profile_prompt("swarm-orchestrator"),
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
        title: "Tarefa completa (o orquestrador não devolveu um plano válido)".into(),
        worker: pool[0].clone(),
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
            title: if n == 1 { "Tarefa completa".into() } else { format!("Tarefa completa ({}/{})", i, n) },
            worker: pool[(i - 1) % pool.len()].clone(),
            prompt: goal.to_string(),
            files: vec![],
        })
        .collect()
}

fn parse_subtasks(raw: &str, pool: &[String]) -> Option<Vec<SwarmSubtask>> {
    let v = extract_json(raw, '[', ']')?;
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
            title: item["title"].as_str().unwrap_or("Subtarefa").to_string(),
            // The orchestrator may name a worker outside the pool the user chose.
            worker: item["worker"]
                .as_str()
                .filter(|w| pool.iter().any(|p| p == w))
                .map(str::to_string)
                .unwrap_or_else(|| pool[i % pool.len()].clone()),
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
    let root = PathBuf::from(&run.root);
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
        let result = match &w.branch {
            Some(branch) => merge_branch(&root, &lane, branch, w),
            None => merge_copy(&root, &lane, &w.baseline),
        };
        match result {
            Ok(()) => {
                merged.push(w.task_id.clone());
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
        if notes.is_empty() { String::new() } else { format!(". Pendentes: {}", notes.join("; ")) }
    );
}

fn merge_branch(root: &Path, lane: &Path, branch: &str, w: &SwarmWorkerOutcome) -> Result<(), String> {
    git(lane, &["add", "-A"])?;
    if !git(lane, &["status", "--porcelain"])?.trim().is_empty() {
        let msg = format!("swarm({}): {}", w.task_id, w.title);
        let identity = ["-c", "user.name=Sweat Swarm", "-c", "user.email=swarm@localhost"];
        git(lane, &["commit", "-q", "-m", &msg]).or_else(|_| {
            // Machines without a configured Git identity.
            git(lane, &[&identity[..], &["commit", "-q", "-m", &msg]].concat())
        })?;
    }
    git(root, &["merge", "--no-ff", "--no-edit", branch]).map(|_| ()).map_err(|e| {
        let _ = git(root, &["merge", "--abort"]);
        format!("conflito, branch {} preservada ({})", branch, e.lines().next().unwrap_or(""))
    })
}

fn merge_copy(root: &Path, lane: &Path, baseline: &BTreeMap<String, String>) -> Result<(), String> {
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
    Ok(())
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
}
