mod acp;
mod cli_bridge;
mod cli_detect;
mod commands;
mod config;
mod context;
mod forge;
mod handoff;
mod hooks;
mod image_bridge;
mod mcp_client;
mod memory;
mod permission;
mod pricing;
mod proc;
mod providers;
mod proxy;
mod run_ctx;
mod sandbox;
mod secrets;
mod server;
mod session;
mod snapshot;
mod store;
mod swarm;
mod tools;
mod updater;

use serde_json::json;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use config::{default_starter_manifest, load_manifest, resolve_manifest_path, save_manifest, RouterConfig};
use forge::{export_registry_entry, forge_profile, generate_draft, list_all_profiles, ForgeRequest};
use image_bridge::{generate_image_from_manifest, run_mcp_image_stdio, ImageGenerateRequest};
use providers::probe_router;
use run_ctx::{Approver, RunCtx, RunManager};
use server::{start_http_server, ServerOptions};
use session::{run_session_turn, RunSessionOptions};
use snapshot::{capture_snapshot, rollback_snapshot};
use store::{HarnessStore, InboxDelivery};
use swarm::{run_universal_swarm, save_run};

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct CliFlags {
    json_out: bool,
    yes: bool,
    no_tty: bool,
    manifest: Option<PathBuf>,
    workdir: PathBuf,
    profile: String,
    worker: Option<String>,
    port: u16,
    host: String,
    ui_dir: Option<PathBuf>,
    open_browser: bool,
    restore_workdir: bool,
    merge: bool,
    url: Option<String>,
    api_key_env: Option<String>,
    area: String,
    id: String,
    aspect: String,
    out_path: Option<String>,
    positional: Vec<String>,
}

fn parse_cli(args: &[String]) -> CliFlags {
    let mut flags = CliFlags {
        json_out: false,
        yes: false,
        no_tty: false,
        manifest: None,
        workdir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        profile: "default-coder".into(),
        worker: None,
        port: 3444,
        host: "127.0.0.1".into(),
        ui_dir: None,
        open_browser: false,
        restore_workdir: false,
        merge: false,
        url: None,
        api_key_env: None,
        area: "Backend".into(),
        id: String::new(),
        aspect: "1:1".into(),
        out_path: None,
        positional: Vec::new(),
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => flags.json_out = true,
            "--yes" | "-y" => flags.yes = true,
            "--no-tty" => flags.no_tty = true,
            "--open" => flags.open_browser = true,
            "--restore-workdir" => flags.restore_workdir = true,
            "--merge" => flags.merge = true,
            "--ui-dir" if i + 1 < args.len() => {
                i += 1;
                flags.ui_dir = Some(PathBuf::from(&args[i]));
            }
            "--manifest" if i + 1 < args.len() => {
                i += 1;
                flags.manifest = Some(PathBuf::from(&args[i]));
            }
            "--workdir" if i + 1 < args.len() => {
                i += 1;
                flags.workdir = PathBuf::from(&args[i]);
            }
            "--profile" if i + 1 < args.len() => {
                i += 1;
                flags.profile = args[i].clone();
            }
            "--worker" if i + 1 < args.len() => {
                i += 1;
                flags.worker = Some(args[i].clone());
            }
            "--port" if i + 1 < args.len() => {
                i += 1;
                flags.port = args[i].parse().unwrap_or(3444);
            }
            "--host" if i + 1 < args.len() => {
                i += 1;
                flags.host = args[i].clone();
            }
            "--url" if i + 1 < args.len() => {
                i += 1;
                flags.url = Some(args[i].clone());
            }
            "--api-key-env" if i + 1 < args.len() => {
                i += 1;
                flags.api_key_env = Some(args[i].clone());
            }
            "--area" if i + 1 < args.len() => {
                i += 1;
                flags.area = args[i].clone();
            }
            "--id" if i + 1 < args.len() => {
                i += 1;
                flags.id = args[i].clone();
            }
            "--aspect" if i + 1 < args.len() => {
                i += 1;
                flags.aspect = args[i].clone();
            }
            "--out" if i + 1 < args.len() => {
                i += 1;
                flags.out_path = Some(args[i].clone());
            }
            other => flags.positional.push(other.to_string()),
        }
        i += 1;
    }
    flags
}

fn resolve_ui_dir() -> PathBuf {
    let local = PathBuf::from("ui");
    if local.join("index.html").exists() {
        return local;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join("ui");
            if beside.join("index.html").exists() {
                return beside;
            }
            if let Some(parent) = dir.parent().and_then(|p| p.parent()) {
                let repo_ui = parent.join("ui");
                if repo_ui.join("index.html").exists() {
                    return repo_ui;
                }
            }
        }
    }
    local
}

fn print_help() {
    println!("Sweat Harness v{}", VERSION);
    println!(
        concat!(
            "Standalone Meta-Harness & Universal Agent Orchestrator\n",
            "\"Written in Blood and Sweat\"\n\n",
            "USAGE:\n",
            "  sweat-harness <COMMAND> [OPTIONS]\n\n",
            "COMMANDS:\n",
            "  init                       Create a starter sweat.yaml in the workspace\n",
            "  status                     Show workers, routers, failover chain, swarm & snapshots\n",
            "  detect                     Find the agent CLIs installed on this machine\n",
            "  secrets [list|set|remove|test|lock|unlock|protect|unprotect] [NAME]  Local key vault (secrets are read from stdin)\n",
            "  probe [router_id]          Zero-cost Smart Probing (/v1/models, /api/tags)\n",
            "  run <prompt>               Execute a durable session turn with Auto-Failover & Snapshots\n",
            "  swarm <goal> [--merge]     Run Universal Swarm across isolated git worktrees\n",
            "  forge [goal] [--worker id] Instruction Forge (/harness); --worker writes it with AI\n",
            "  profiles                   List built-in MIT templates & ~/.sweat/profiles/\n",
            "  image <prompt>             Generate image via Multimodal Bridge (sweat-mcp-image)\n",
            "  mcp-image                  Start sweat-mcp-image JSON-RPC 2.0 stdio MCP server\n",
            "  snapshot                   Capture a shadow-git content-addressed workspace snapshot\n",
            "  rollback <tree_id>         Instant rollback to a captured shadow-git snapshot\n",
            "  ui [--port 3444]           Start Sweat Harness Studio UI + Local /v1 Proxy + Live SSE\n",
            "  proxy [--port 3444]        Alias for starting the Local /v1 OpenAI/Anthropic Proxy + UI\n\n",
            "AGENT-FRIENDLY FLAGS:\n",
            "  --json                     Emit machine-readable JSON output\n",
            "  --yes, -y                  Auto-approve ask-gated tools\n",
            "  --no-tty                   Non-interactive execution (implies --yes; `deny` rules still apply)\n",
            "  --manifest <path>          Path to sweat.yaml\n",
            "  --workdir <path>           Workspace directory\n",
            "  --profile <id>             Instruction profile (default: default-coder)\n",
            "  --worker <id>              Override worker from sweat.yaml\n\n",
            "EXIT CODES:\n",
            "  0 = Success | 1 = Configuration/Runtime Error | 2 = Rate Limit / Quota Exhausted"
        )
    );
}

#[tokio::main]
async fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.is_empty()
        || matches!(raw_args[0].as_str(), "-h" | "--help" | "help")
    {
        print_help();
        return ExitCode::from(0);
    }
    if matches!(raw_args[0].as_str(), "-V" | "--version") {
        println!("sweat-harness {}", VERSION);
        return ExitCode::from(0);
    }

    let flags = parse_cli(&raw_args);
    let cmd = flags.positional.first().map(|s| s.as_str()).unwrap_or("help");

    let store = match HarnessStore::open_default() {
        Ok(s) => s,
        Err(e) => {
            emit_err(flags.json_out, &e);
            return ExitCode::from(1);
        }
    };

    if cmd == "init" {
        let target = flags
            .manifest
            .clone()
            .unwrap_or_else(|| flags.workdir.join("sweat.yaml"));
        if target.exists() && !flags.yes {
            emit_err(flags.json_out, &format!("{} already exists (use --yes to replace it)", target.display()));
            return ExitCode::from(1);
        }
        let starter = default_starter_manifest();
        return match save_manifest(&starter, &target) {
            Ok(_) => {
                if flags.json_out {
                    println!(
                        "{}",
                        json!({"ok": true, "manifest": target.to_string_lossy()})
                    );
                } else {
                    println!("Initialized Sweat Harness manifest at {}", target.display());
                }
                ExitCode::from(0)
            }
            Err(e) => {
                emit_err(flags.json_out, &e);
                ExitCode::from(1)
            }
        };
    }

    let manager = RunManager::default();
    let ctx = match cli_ctx(&store, &manager, &flags, cmd) {
        Ok(c) => c,
        Err(e) => {
            emit_err(flags.json_out, &e);
            return ExitCode::from(1);
        }
    };
    let manifest_path = resolve_manifest_path(flags.manifest.as_deref(), &flags.workdir);
    if cmd == "mcp-image" {
        // Loads the manifest per call, so a broken file is reported to the agent, not to a dead pipe.
        return match run_mcp_image_stdio(&store, || load_manifest(&manifest_path), &flags.workdir).await {
            Ok(_) => ExitCode::from(0),
            Err(e) => {
                eprintln!("error: {}", e);
                ExitCode::from(1)
            }
        };
    }
    let manifest = match load_manifest(&manifest_path) {
        Ok(m) => m,
        Err(e) => {
            emit_err(flags.json_out, &e);
            return ExitCode::from(1);
        }
    };

    match cmd {
        "status" => {
            let probed = store.load_probed_routers();
            let sessions = store.list_sessions(10);
            if flags.json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "program": "sweat-harness",
                        "version": VERSION,
                        "manifest_path": manifest_path.to_string_lossy(),
                        "workdir": flags.workdir.to_string_lossy(),
                        "routers": manifest.routers.len(),
                        "workers": manifest.workers.len(),
                        "default_chain": manifest.routing.default_chain,
                        "swarm_orchestrator": manifest.swarm.orchestrator,
                        "swarm_isolation": manifest.swarm.isolation,
                        "image_worker_default": manifest.image_workers.default,
                        "probed_routers": probed.len(),
                        "sessions": sessions.len()
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("Sweat Harness v{} — Written in Blood and Sweat", VERSION);
                println!("  Manifest     : {}", manifest_path.display());
                println!("  Workdir      : {}", flags.workdir.display());
                println!("  Routers      : {}", manifest.routers.len());
                println!("  Workers      : {}", manifest.workers.len());
                println!(
                    "  FailoverChain: {}",
                    manifest.routing.default_chain.join(" -> ")
                );
                println!(
                    "  Swarm        : orchestrator={} isolation={}",
                    manifest.swarm.orchestrator, manifest.swarm.isolation
                );
                println!(
                    "  Image Bridge : default={:?} enabled={}",
                    manifest.image_workers.default, manifest.mcp_gateway.enable_image_tool
                );
            }
            ExitCode::from(0)
        }
        "detect" => {
            let found = cli_detect::detect_all().await;
            if flags.json_out {
                println!("{}", serde_json::to_string_pretty(&json!({"ok": true, "clis": found})).unwrap_or_default());
            } else if found.is_empty() {
                println!("No supported agent CLI found.");
            } else {
                for c in &found {
                    println!("  {:10} {:32} {}", c.id, c.version.as_deref().unwrap_or("(version unknown)"), c.path);
                }
            }
            ExitCode::from(0)
        }
        "secrets" => match secrets_command(&flags, &manifest).await {
            Ok(v) => {
                println!("{}", v);
                ExitCode::from(0)
            }
            Err(e) => {
                emit_err(flags.json_out, &e);
                ExitCode::from(1)
            }
        },
        "probe" => {
            let mut results = Vec::new();
            if let Some(ref url) = flags.url {
                let rid = flags
                    .positional
                    .get(1)
                    .map(|s| s.as_str())
                    .unwrap_or("adhoc");
                let rcfg = RouterConfig {
                    base_url: url.clone(),
                    api_key_env: flags.api_key_env.clone().unwrap_or_default(),
                    auto_discover_models: true,
                    ..Default::default()
                };
                results.push(probe_router(&store, rid, &rcfg).await);
            } else if let Some(rid) = flags.positional.get(1) {
                match manifest.routers.get(rid) {
                    Some(rcfg) => results.push(probe_router(&store, rid, rcfg).await),
                    None => {
                        emit_err(flags.json_out, &format!("router '{}' not found", rid));
                        return ExitCode::from(1);
                    }
                }
            } else {
                for (rid, rcfg) in &manifest.routers {
                    results.push(probe_router(&store, rid, rcfg).await);
                }
            }

            if flags.json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"ok": true, "results": results}))
                        .unwrap_or_default()
                );
            } else {
                for r in &results {
                    println!(
                        "[{}] {} -> {} models ({}, {} ms){}",
                        r.router_id,
                        r.base_url,
                        r.models.len(),
                        r.provider_format,
                        r.elapsed_ms,
                        r.error
                            .as_ref()
                            .map(|e| format!(" | note: {}", e))
                            .unwrap_or_default()
                    );
                }
            }
            ExitCode::from(0)
        }
        "run" => {
            let prompt = flags.positional[1..].join(" ");
            if prompt.trim().is_empty() {
                emit_err(flags.json_out, "usage: sweat-harness run <prompt>");
                return ExitCode::from(1);
            }
            let opts = RunSessionOptions {
                session_id: None,
                prompt,
                profile: flags.profile.clone(),
                worker: flags.worker.clone(),
                smart_route: true,
                max_steps: 0, // unlimited until done or Ctrl+C
                delivery: InboxDelivery::Input,
                plan_mode: false,
                images: vec![],
            };
            match run_session_turn(&ctx, &manifest, &flags.workdir, opts).await {
                Ok(res) => {
                    if flags.json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": res.exit_code == 0,
                                "result": res
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!("[session: {} | timeline: {}]", res.session_id, res.failover_timeline);
                        println!("{}", res.output);
                    }
                    ExitCode::from(res.exit_code)
                }
                Err(e) => {
                    emit_err(flags.json_out, &e);
                    ExitCode::from(1)
                }
            }
        }
        "swarm" => {
            let goal = flags.positional[1..].join(" ");
            if goal.trim().is_empty() {
                emit_err(flags.json_out, "usage: sweat-harness swarm <goal> [--merge]");
                return ExitCode::from(1);
            }
            match run_universal_swarm(
                &ctx,
                &manifest,
                &flags.workdir,
                &goal,
                None,
                flags.merge,
                &Default::default(),
            )
            .await
            {
                Ok(res) => {
                    if let Err(e) = save_run(store.root(), &res) {
                        eprintln!("warning: {}", e);
                    }
                    if flags.json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({"ok": res.status == "completed", "swarm": res}))
                                .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "Swarm {} ({}) — {} worker(s) | {}",
                            res.swarm_id,
                            res.status,
                            res.workers.len(),
                            res.merge_summary
                        );
                        for w in &res.workers {
                            println!(
                                "  - [{}] {} ({}) -> {}",
                                w.status, w.task_id, w.isolation_mode, w.failover_timeline
                            );
                        }
                    }
                    let limited = res.workers.iter().any(|w| w.status == "rate_limited");
                    ExitCode::from(match res.status.as_str() {
                        "completed" => 0,
                        _ if limited => 2,
                        _ => 1,
                    })
                }
                Err(e) => {
                    emit_err(flags.json_out, &e);
                    ExitCode::from(1)
                }
            }
        }
        "acp" => {
            match acp::run_acp_stdio(store, manifest, flags.workdir.clone(), flags.yes).await {
                Ok(()) => ExitCode::from(0),
                Err(e) => {
                    emit_err(flags.json_out, &e);
                    ExitCode::from(1)
                }
            }
        }
        "profiles" => {
            let all = list_all_profiles();
            if flags.json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"ok": true, "profiles": all}))
                        .unwrap_or_default()
                );
            } else {
                for p in &all {
                    println!("  {:20} [{}] {} — {}", p.id, p.source, p.area, p.description);
                }
            }
            ExitCode::from(0)
        }
        "forge" => {
            let goal = flags.positional[1..].join(" ");
            let id = if flags.id.is_empty() {
                format!("{}-specialist", flags.area.to_lowercase().replace(' ', "-"))
            } else {
                flags.id.clone()
            };
            let mut req = ForgeRequest {
                id,
                area: flags.area.clone(),
                goal: if goal.is_empty() {
                    format!("Specialized {} engineering instructions", flags.area)
                } else {
                    goal
                },
                recommended_skills: vec![],
                recommended_mcps: vec![],
            };
            let mut body = None;
            if let Some(worker) = flags.worker.as_deref() {
                let mut ctx = ctx.clone();
                ctx.read_only = true;
                let scratch = store.root().join("scratch");
                let _ = std::fs::create_dir_all(&scratch);
                match generate_draft(&ctx, &manifest, &scratch, Some(worker), &req).await {
                    Ok(d) => {
                        req.recommended_skills = d.recommended_skills;
                        req.recommended_mcps = d.recommended_mcps;
                        body = Some(d.system_prompt);
                    }
                    Err(e) => {
                        emit_err(flags.json_out, &e);
                        return ExitCode::from(1);
                    }
                }
            }
            match forge_profile(&req, body) {
                Ok(profile) => {
                    let reg = export_registry_entry(&profile, "shorastes/sweat-registry");
                    if flags.json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "profile": profile,
                                "registry_entry": reg
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "Forged profile '{}' saved to {}",
                            profile.id,
                            profile.file_path.as_deref().unwrap_or("~/.sweat/profiles/")
                        );
                    }
                    ExitCode::from(0)
                }
                Err(e) => {
                    emit_err(flags.json_out, &e);
                    ExitCode::from(1)
                }
            }
        }
        "image" => {
            let prompt = flags.positional[1..].join(" ");
            let mut ctx = match cli_ctx(&store, &manager, &flags, "image") {
                Ok(c) => c,
                Err(e) => {
                    emit_err(flags.json_out, &e);
                    return ExitCode::from(1);
                }
            };
            // The user typed this command: no approval prompt for their own image.
            ctx.user_asked_image = true;
            let req = ImageGenerateRequest {
                prompt,
                aspect_ratio: flags.aspect.clone(),
                output_path: flags.out_path.clone(),
                worker: flags.worker.clone(),
            };
            match generate_image_from_manifest(&ctx, &manifest, &flags.workdir, &req).await {
                Ok(rec) => {
                    if flags.json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({"ok": true, "image": rec}))
                                .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "Generated image ({}/{}) -> {} ({} bytes)",
                            rec.provider, rec.model, rec.output_path, rec.bytes
                        );
                    }
                    ExitCode::from(0)
                }
                Err(e) => {
                    emit_err(flags.json_out, &e);
                    ExitCode::from(1)
                }
            }
        }
        "snapshot" => match capture_snapshot(&flags.workdir) {
            Ok(info) => {
                if flags.json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({"ok": true, "snapshot": info}))
                            .unwrap_or_default()
                    );
                } else {
                    println!("Captured shadow snapshot: {}", info.tree_id);
                }
                ExitCode::from(0)
            }
            Err(e) => {
                emit_err(flags.json_out, &e);
                ExitCode::from(1)
            }
        },
        "rollback" => {
            let tree_id = flags.positional.get(1).map(|s| s.as_str()).unwrap_or("");
            if tree_id.is_empty() {
                emit_err(flags.json_out, "usage: sweat-harness rollback <tree_id>");
                return ExitCode::from(1);
            }
            match rollback_snapshot(&flags.workdir, tree_id, &[]) {
                Ok(files) => {
                    if flags.json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({"ok": true, "restored": files}))
                                .unwrap_or_default()
                        );
                    } else {
                        println!("Rolled back {} file(s) to {}", files.len(), tree_id);
                    }
                    ExitCode::from(0)
                }
                Err(e) => {
                    emit_err(flags.json_out, &e);
                    ExitCode::from(1)
                }
            }
        }
        "ui" | "proxy" | "serve" => {
            let ui_dir = flags.ui_dir.clone().unwrap_or_else(resolve_ui_dir);
            if flags.open_browser {
                let url = format!("http://{}:{}", flags.host, flags.port);
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    open_in_default_browser(&url);
                });
            }
            let server = start_http_server(
                store,
                manager.clone(),
                ServerOptions {
                    explicit_manifest: flags.manifest.clone(),
                    workdir: flags.workdir.clone(),
                    restore_workdir: flags.restore_workdir,
                    ui_dir,
                    host: flags.host.clone(),
                    port: flags.port,
                },
            );
            let result = tokio::select! {
                r = server => r,
                _ = tokio::signal::ctrl_c() => {
                    // Give the bridges time to take down the CLIs they started.
                    if manager.cancel_all() > 0 {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                    Ok(())
                }
            };
            match result
            {
                Ok(_) => ExitCode::from(0),
                Err(e) => {
                    emit_err(flags.json_out, &e);
                    ExitCode::from(1)
                }
            }
        }
        other => {
            emit_err(flags.json_out, &format!("unknown command: {}", other));
            ExitCode::from(1)
        }
    }
}

/// Context of a one-off command: Ctrl+C cancels it, and approvals are asked on the terminal.
fn cli_ctx(store: &HarnessStore, manager: &RunManager, flags: &CliFlags, cmd: &str) -> Result<RunCtx, String> {
    let mut ctx = RunCtx::detached(store);
    ctx.turbo = flags.yes || flags.no_tty;
    if !ctx.turbo && !flags.json_out && std::io::stdin().is_terminal() {
        ctx.approver = Approver::Tty;
    }
    if matches!(cmd, "run" | "swarm" | "forge" | "image") {
        let (id, cancel) = manager.start(cmd, None, None, "")?;
        ctx.run_id = id;
        ctx.cancel = cancel.clone();
        ctx.manager = manager.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.cancel();
            }
        });
    }
    Ok(ctx)
}

async fn secrets_command(flags: &CliFlags, manifest: &config::HarnessManifest) -> Result<String, String> {
    let action = flags.positional.get(1).map(String::as_str).unwrap_or("list");
    let name = || flags.positional.get(2).map(String::as_str).ok_or("usage: sweat-harness secrets <set|remove|test> <NAME>");
    let render = |v: serde_json::Value| serde_json::to_string_pretty(&v).unwrap_or_default();
    match action {
        "list" => {
            let all = secrets::list(manifest)?;
            if flags.json_out {
                return Ok(render(json!({ "ok": true, "secrets": all, "vault": secrets::state_summary() })));
            }
            let state = secrets::state_summary();
            let header = if state["protected"] == true {
                if state["locked"] == true {
                    "Vault: encrypted (locked — run `sweat-harness secrets unlock`)"
                } else {
                    "Vault: encrypted (unlocked for this process)"
                }
            } else {
                "Vault: not encrypted (run `sweat-harness secrets protect`)"
            };
            if all.is_empty() {
                return Ok(format!("{}\nThe vault is empty.", header));
            }
            let mut out = String::from(header);
            out.push('\n');
            for s in &all {
                let masked = if s.masked.is_empty() { "(locked)" } else { s.masked.as_str() };
                out.push_str(&format!("  {:28} {:8} {:16} {}\n", s.name, s.source, masked, s.used_by.join(", ")));
            }
            Ok(out.trim_end().to_string())
        }
        "lock" => {
            secrets::lock();
            Ok(if flags.json_out { render(json!({ "ok": true, "vault": secrets::state_summary() })) } else { "Vault locked.".into() })
        }
        "unlock" | "protect" | "unprotect" => {
            // Passwords are read from stdin, never from the argument list or the shell history.
            let mut password = String::new();
            if std::io::stdin().is_terminal() {
                eprintln!("Password: ");
            }
            std::io::stdin().read_line(&mut password).map_err(|e| e.to_string())?;
            let password = password.trim_end_matches(['\r', '\n']);
            match action {
                "unlock" => secrets::unlock(password)?,
                "protect" => {
                    let current = if secrets::is_protected() {
                        let mut current = String::new();
                        if std::io::stdin().is_terminal() {
                            eprintln!("Current password: ");
                        }
                        std::io::stdin().read_line(&mut current).map_err(|e| e.to_string())?;
                        Some(current.trim_end_matches(['\r', '\n']).to_string())
                    } else {
                        None
                    };
                    secrets::protect(current.as_deref(), password)?
                }
                _ => secrets::unprotect(password)?,
            }
            Ok(if flags.json_out { render(json!({ "ok": true, "vault": secrets::state_summary() })) } else { format!("Vault: {}", action) })
        }
        "set" => {
            let name = name()?;
            // Never as an argument: it would end up in the shell history and the process list.
            if std::io::stdin().is_terminal() {
                eprintln!("Paste the value of {} and press Enter:", name);
            }
            let mut value = String::new();
            if std::io::stdin().is_terminal() {
                std::io::stdin().read_line(&mut value).map_err(|e| e.to_string())?;
            } else {
                std::io::stdin().read_to_string(&mut value).map_err(|e| e.to_string())?;
            }
            secrets::set(name, &value)?;
            Ok(if flags.json_out { render(json!({ "ok": true, "name": name })) } else { format!("Saved {}", name) })
        }
        "remove" => {
            let removed = secrets::remove(name()?)?;
            Ok(render(json!({ "ok": removed })))
        }
        "test" => Ok(render(json!({ "ok": true, "result": secrets::test(name()?, manifest).await }))),
        other => Err(format!("unknown secrets action: {}", other)),
    }
}

fn open_in_default_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn emit_err(as_json: bool, msg: &str) {
    if as_json {
        println!("{}", json!({ "ok": false, "error": msg }));
    } else {
        eprintln!("error: {}", msg);
    }
}
