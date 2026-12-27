use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::HarnessManifest;
use crate::forge::resolve_profile_prompt;
use crate::providers::execute_chain_with_failover;
use crate::snapshot::capture_workspace_git_diff;
use crate::store::{new_id, now_epoch_ms, HarnessStore, TelemetryEntry};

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
pub struct SwarmWorkerOutcome {
    pub task_id: String,
    pub title: String,
    pub assigned_worker: String,
    pub winner_worker: String,
    pub isolation_mode: String,
    pub workdir: String,
    pub branch: Option<String>,
    pub status: String, // "completed" | "rate_limited" | "failed"
    pub failover_timeline: String,
    pub output: String,
    pub git_diff: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmRunResult {
    pub swarm_id: String,
    pub goal: String,
    pub orchestrator: String,
    pub isolation: String,
    pub status: String,
    pub merged: bool,
    pub merge_summary: String,
    pub workers: Vec<SwarmWorkerOutcome>,
}

/// Universal Swarm Orchestrator (Part 2.3):
/// 1. Uses the user-selected Orchestrator to decompose `goal` into parallel subtasks (or uses explicit subtasks)
/// 2. Creates strict `git worktree` (or subdir) isolation per worker
/// 3. Runs all workers concurrently via Tokio with per-worker Auto-Failover
/// 4. Collects diffs and optionally merges clean worktree branches back into main workspace
pub async fn run_universal_swarm(
    store: &HarnessStore,
    manifest: &HarnessManifest,
    workdir: &Path,
    goal: &str,
    explicit_tasks: Option<Vec<SwarmSubtask>>,
    auto_merge: bool,
    proxy_url: Option<String>,
) -> Result<SwarmRunResult, String> {
    let swarm_id = new_id("swm");
    let orchestrator = if manifest.swarm.orchestrator.is_empty() {
        manifest
            .routing
            .default_chain
            .first()
            .cloned()
            .unwrap_or_else(|| "claude-sub".into())
    } else {
        manifest.swarm.orchestrator.clone()
    };
    let isolation = if manifest.swarm.isolation.is_empty() {
        "git-worktree".to_string()
    } else {
        manifest.swarm.isolation.clone()
    };

    store.emit(
        "swarm.started",
        None,
        json!({ "swarm_id": swarm_id, "orchestrator": orchestrator, "goal": goal }),
    );

    let subtasks = match explicit_tasks {
        Some(list) if !list.is_empty() => list,
        _ => plan_subtasks_with_orchestrator(store, manifest, workdir, &orchestrator, goal, proxy_url.as_deref()).await,
    };

    let is_git_repo = Command::new("git")
        .current_dir(workdir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    let mut handles = Vec::new();

    for (idx, task) in subtasks.into_iter().enumerate() {
        let store_c = store.clone();
        let manifest_c = manifest.clone();
        let root_workdir = workdir.to_path_buf();
        let swarm_id_c = swarm_id.clone();
        let iso = isolation.clone();
        let px = proxy_url.clone();

        handles.push(tokio::spawn(async move {
            let branch_name = format!("sweat/{}-w{}", swarm_id_c, idx + 1);
            let (lane_dir, used_iso, branch_opt) = if iso == "git-worktree" && is_git_repo {
                match create_git_worktree(&root_workdir, &swarm_id_c, idx + 1, &branch_name) {
                    Ok(dir) => (dir, "git-worktree".to_string(), Some(branch_name.clone())),
                    Err(_) => (root_workdir.clone(), "subdir-fallback".to_string(), None),
                }
            } else {
                (root_workdir.clone(), "subdir".to_string(), None)
            };

            store_c.emit(
                "swarm.worker.started",
                None,
                json!({
                    "swarm_id": swarm_id_c,
                    "task_id": task.id,
                    "worker": task.worker,
                    "isolation": used_iso,
                    "workdir": lane_dir.to_string_lossy()
                }),
            );

            let sys = resolve_profile_prompt("default-coder");
            let msgs = vec![json!({
                "role": "user",
                "content": format!(
                    "Swarm Subtask [{} — {}]\nOwned files: {:?}\n\n{}",
                    task.id, task.title, task.files, task.prompt
                )
            })];

            // Try assigned worker first, falling back through default_chain on rate limit!
            let mut lane_manifest = manifest_c.clone();
            lane_manifest.routing.default_chain.retain(|w| w != &task.worker);
            lane_manifest.routing.default_chain.insert(0, task.worker.clone());

            let outcome = execute_chain_with_failover(
                &store_c,
                &lane_manifest,
                &lane_dir,
                None,
                &sys,
                &msgs,
                &[],
                None,
                false,
                px.as_deref(),
            )
            .await;

            let diff = capture_workspace_git_diff(&lane_dir, 32_768);
            let status = if outcome.succeeded {
                "completed"
            } else if outcome.saw_rate_limit {
                "rate_limited"
            } else {
                "failed"
            };

            let worker_res = SwarmWorkerOutcome {
                task_id: task.id.clone(),
                title: task.title.clone(),
                assigned_worker: task.worker.clone(),
                winner_worker: outcome.winner_worker.clone(),
                isolation_mode: used_iso,
                workdir: lane_dir.to_string_lossy().to_string(),
                branch: branch_opt,
                status: status.to_string(),
                failover_timeline: outcome.timeline,
                output: outcome.output,
                git_diff: diff,
                prompt_tokens: outcome.prompt_tokens,
                completion_tokens: outcome.completion_tokens,
            };

            store_c.record_telemetry(TelemetryEntry {
                id: new_id("tel"),
                ts_ms: now_epoch_ms(),
                session_id: None,
                category: "swarm".into(),
                name: format!("{}:{}", swarm_id_c, task.worker),
                status: status.to_string(),
                elapsed_ms: 0,
                tokens: worker_res.prompt_tokens + worker_res.completion_tokens,
                detail: task.title.clone(),
            });

            store_c.emit(
                "swarm.worker.finished",
                None,
                serde_json::to_value(&worker_res).unwrap_or_default(),
            );
            worker_res
        }));
    }

    let mut worker_outcomes = Vec::new();
    for h in handles {
        if let Ok(res) = h.await {
            worker_outcomes.push(res);
        }
    }

    let mut merged = false;
    let mut merge_summary = "Diffs ready for review (run with --merge to consolidate worktrees)".into();
    if auto_merge && is_git_repo {
        merge_summary = merge_worktree_branches(workdir, &worker_outcomes);
        merged = true;
    }

    let all_ok = worker_outcomes.iter().all(|w| w.status == "completed");
    let result = SwarmRunResult {
        swarm_id: swarm_id.clone(),
        goal: goal.to_string(),
        orchestrator,
        isolation,
        status: if all_ok { "completed".into() } else { "partial".into() },
        merged,
        merge_summary,
        workers: worker_outcomes,
    };

    store.emit(
        "swarm.finished",
        None,
        serde_json::to_value(&result).unwrap_or_default(),
    );

    Ok(result)
}

async fn plan_subtasks_with_orchestrator(
    store: &HarnessStore,
    manifest: &HarnessManifest,
    workdir: &Path,
    orchestrator: &str,
    goal: &str,
    proxy_url: Option<&str>,
) -> Vec<SwarmSubtask> {
    let pool: Vec<String> = if manifest.swarm.workers.is_empty() {
        manifest.workers.keys().take(3).cloned().collect()
    } else {
        manifest.swarm.workers.clone()
    };

    let sys = resolve_profile_prompt("swarm-orchestrator");
    let plan_prompt = format!(
        "Goal: {}\nAvailable workers: {:?}\nReturn ONLY a JSON array of 2-3 non-overlapping subtasks: [{{\"id\":\"t1\",\"title\":\"...\",\"worker\":\"...\",\"files\":[],\"prompt\":\"...\"}}]",
        goal, pool
    );
    let msgs = vec![json!({ "role": "user", "content": plan_prompt })];

    let outcome = execute_chain_with_failover(
        store,
        manifest,
        workdir,
        None,
        &sys,
        &msgs,
        &[],
        Some(orchestrator),
        false,
        proxy_url,
    )
    .await;

    if outcome.succeeded {
        if let Some(parsed) = extract_subtasks_json(&outcome.output, &pool) {
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }

    // Deterministic fallback decomposition so Swarm always produces clean parallel lanes
    let worker_a = pool.first().cloned().unwrap_or_else(|| orchestrator.to_string());
    let worker_b = pool.get(1).cloned().unwrap_or_else(|| worker_a.clone());
    vec![
        SwarmSubtask {
            id: "lane-1".into(),
            title: "Core implementation slice".into(),
            worker: worker_a,
            prompt: format!("Implement the core changes for: {}", goal),
            files: vec!["src/**".into()],
        },
        SwarmSubtask {
            id: "lane-2".into(),
            title: "Verification, tests & documentation slice".into(),
            worker: worker_b,
            prompt: format!("Review edge cases, tests, and docs for: {}", goal),
            files: vec!["docs/**".into(), "tests/**".into()],
        },
    ]
}

fn extract_subtasks_json(raw: &str, pool: &[String]) -> Option<Vec<SwarmSubtask>> {
    let start = raw.find('[')?;
    let end = raw.rfind(']')?;
    if end <= start {
        return None;
    }
    let arr: Vec<Value> = serde_json::from_str(&raw[start..=end]).ok()?;
    let mut out = Vec::new();
    for (i, item) in arr.into_iter().enumerate() {
        let default_w = pool
            .get(i % pool.len().max(1))
            .cloned()
            .unwrap_or_else(|| "local-fast".into());
        out.push(SwarmSubtask {
            id: item["id"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("lane-{}", i + 1)),
            title: item["title"]
                .as_str()
                .unwrap_or("Swarm task")
                .to_string(),
            worker: item["worker"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or(default_w),
            prompt: item["prompt"].as_str().unwrap_or("").to_string(),
            files: item["files"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    Some(out)
}

fn create_git_worktree(
    root: &Path,
    swarm_id: &str,
    index: usize,
    branch: &str,
) -> Result<PathBuf, String> {
    let wt_base = root.join(".sweat-tmp").join("worktrees").join(swarm_id);
    fs::create_dir_all(&wt_base).map_err(|e| e.to_string())?;
    let wt_dir = wt_base.join(format!("w{}", index));
    let out = Command::new("git")
        .current_dir(root)
        .args([
            "worktree",
            "add",
            "-b",
            branch,
            &wt_dir.to_string_lossy(),
            "HEAD",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).to_string());
    }
    Ok(wt_dir)
}

fn merge_worktree_branches(root: &Path, workers: &[SwarmWorkerOutcome]) -> String {
    let mut merged_branches = Vec::new();
    let mut notes = Vec::new();

    for w in workers {
        if let Some(ref br) = w.branch {
            // Commit any staged/unstaged changes inside the worktree before merging
            let wt_path = Path::new(&w.workdir);
            let _ = Command::new("git")
                .current_dir(wt_path)
                .args(["add", "-A"])
                .output();
            let _ = Command::new("git")
                .current_dir(wt_path)
                .args(["commit", "-m", &format!("swarm({}): {}", w.task_id, w.title)])
                .output();

            let merge = Command::new("git")
                .current_dir(root)
                .args(["merge", "--no-ff", "--no-edit", br])
                .output();
            match merge {
                Ok(o) if o.status.success() => merged_branches.push(br.clone()),
                Ok(o) => notes.push(format!(
                    "{}: {}",
                    br,
                    String::from_utf8_lossy(&o.stderr).trim()
                )),
                Err(e) => notes.push(format!("{}: {}", br, e)),
            }

            let _ = Command::new("git")
                .current_dir(root)
                .args(["worktree", "remove", "--force", &w.workdir])
                .output();
        }
    }

    if notes.is_empty() {
        format!("Merged {} branch(es): {}", merged_branches.len(), merged_branches.join(", "))
    } else {
        format!(
            "Merged {} branch(es); conflicts/notes: {}",
            merged_branches.len(),
            notes.join("; ")
        )
    }
}
