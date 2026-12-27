use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;

use crate::config::{
    expand_tilde, load_manifest, save_manifest, HarnessManifest, RouterConfig, WorkerConfig,
};
use crate::context::{compact_messages, DEFAULT_CONTEXT_WINDOW};
use crate::forge::{export_registry_entry, forge_profile, list_all_profiles, ForgeRequest};
use crate::image_bridge::{generate_image_from_manifest, ImageGenerateRequest};
use crate::providers::probe_router;
use crate::proxy::{handle_anthropic_messages, handle_openai_chat_completions};
use crate::session::{run_session_turn, RunSessionOptions};
use crate::snapshot::{capture_snapshot, capture_workspace_git_diff, rollback_snapshot};
use crate::store::{
    new_id, now_epoch_ms, HarnessStore, InboxDelivery, SessionRecord, TelemetryEntry,
};
use crate::swarm::{run_universal_swarm, SwarmSubtask};
use crate::tools::shell::run_shell_command;

#[derive(Clone)]
pub struct ServerState {
    pub store: HarnessStore,
    pub manifest: Arc<RwLock<HarnessManifest>>,
    pub manifest_path: Arc<RwLock<PathBuf>>,
    pub workdir: Arc<RwLock<PathBuf>>,
    pub ui_dir: PathBuf,
    pub bind_url: String,
}

pub async fn start_http_server(
    store: HarnessStore,
    manifest: HarnessManifest,
    manifest_path: PathBuf,
    workdir: PathBuf,
    ui_dir: PathBuf,
    host: &str,
    port: u16,
) -> Result<(), String> {
    let addr = format!("{}:{}", host, port);
    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("failed to bind {}: {}", addr, e))?;
    let actual = listener
        .local_addr()
        .map_err(|e| format!("local_addr error: {}", e))?;
    let bind_url = format!("http://{}:{}", host, actual.port());

    eprintln!("Sweat Harness Workspace & Proxy listening on {}", bind_url);
    eprintln!("  Workspace UI : {}/", bind_url);
    eprintln!("  OpenAI Proxy : {}/v1/chat/completions", bind_url);
    eprintln!("  Claude Proxy : {}/v1/messages", bind_url);
    eprintln!("  Live SSE     : {}/api/events", bind_url);

    let state = ServerState {
        store,
        manifest: Arc::new(RwLock::new(manifest)),
        manifest_path: Arc::new(RwLock::new(manifest_path)),
        workdir: Arc::new(RwLock::new(workdir)),
        ui_dir,
        bind_url,
    };

    loop {
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|e| format!("accept error: {}", e))?;
        let st = state.clone();
        tokio::spawn(async move {
            let _ = handle_connection(stream, st).await;
        });
    }
}

async fn handle_connection(mut stream: TcpStream, state: ServerState) -> Result<(), String> {
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 65_536 {
            write_http(&mut stream, 431, "application/json", b"{\"error\":\"headers too large\"}")
                .await?;
            return Ok(());
        }
    }

    let head_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_target = parts.next().unwrap_or("/").to_string();

    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }

    if content_length > 16 * 1024 * 1024 {
        write_http(&mut stream, 413, "application/json", b"{\"error\":\"payload too large\"}")
            .await?;
        return Ok(());
    }

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_bytes = &buf[header_end..(header_end + content_length).min(buf.len())];

    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (raw_target.clone(), HashMap::new()),
    };

    if method == "OPTIONS" {
        let resp = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization, x-api-key, anthropic-version\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes()).await;
        return Ok(());
    }

    if method == "GET" && path == "/api/events" {
        return handle_sse_stream(stream, state).await;
    }

    let body_json: Value = serde_json::from_slice(body_bytes).unwrap_or_else(|_| json!({}));

    match (method.as_str(), path.as_str()) {
        // ---- Local Model Proxy (/v1) ----
        ("GET", "/v1/models") => {
            let manifest = state.manifest.read().await.clone();
            let probed = state.store.load_probed_routers();
            let mut data = Vec::new();
            for (wid, w) in &manifest.workers {
                data.push(json!({
                    "id": wid,
                    "object": "model",
                    "owned_by": w.worker_type,
                    "sweat_model": w.model
                }));
            }
            for rec in probed.values() {
                for m in &rec.models {
                    data.push(json!({
                        "id": m,
                        "object": "model",
                        "owned_by": rec.router_id
                    }));
                }
            }
            let payload = json!({ "object": "list", "data": data }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("POST", "/v1/chat/completions") => {
            let manifest = state.manifest.read().await.clone();
            let workdir = state.workdir.read().await.clone();
            let px = handle_openai_chat_completions(&state.store, &manifest, &workdir, &body_json).await;
            write_http(&mut stream, px.status, px.content_type, px.body.as_bytes()).await?;
        }
        ("POST", "/v1/messages") => {
            let manifest = state.manifest.read().await.clone();
            let workdir = state.workdir.read().await.clone();
            let px = handle_anthropic_messages(&state.store, &manifest, &workdir, &body_json).await;
            write_http(&mut stream, px.status, px.content_type, px.body.as_bytes()).await?;
        }

        // ---- Sweat Harness Workspace & Status API ----
        ("GET", "/api/status") => {
            let manifest = state.manifest.read().await.clone();
            let manifest_path = state.manifest_path.read().await.clone();
            let workdir = state.workdir.read().await.clone();
            let project_name = workdir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("workspace")
                .to_string();
            let probed = state.store.load_probed_routers();
            let sessions = state.store.list_sessions(50);
            let telemetry = state.store.list_telemetry(40);
            let images = state.store.list_images(20);
            let profiles = list_all_profiles();
            let approvals = state.store.load_approvals();
            let payload = json!({
                "ok": true,
                "version": "0.2.0",
                "program": "sweat-harness",
                "bind_url": state.bind_url,
                "project_name": project_name,
                "workdir": workdir.to_string_lossy(),
                "manifest_path": manifest_path.to_string_lossy(),
                "manifest": manifest,
                "probed_routers": probed,
                "sessions_count": sessions.len(),
                "telemetry_count": telemetry.len(),
                "images_count": images.len(),
                "profiles_count": profiles.len(),
                "approvals": approvals
            })
            .to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }

        // ---- IDE Workspace Endpoints (Files, File Viewer, Git Diff, Integrated Terminal, Switch Workdir) ----
        ("GET", "/api/files") => {
            let workdir = state.workdir.read().await.clone();
            let files = list_workspace_files(&workdir, 400);
            let payload = json!({
                "ok": true,
                "workdir": workdir.to_string_lossy(),
                "files": files
            })
            .to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("GET", "/api/file") => {
            let workdir = state.workdir.read().await.clone();
            let rel = query.get("path").cloned().unwrap_or_default();
            match read_safe_workspace_file(&workdir, &rel) {
                Ok(content) => {
                    let payload = json!({
                        "ok": true,
                        "path": rel,
                        "content": content
                    })
                    .to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("GET", "/api/diff") => {
            let workdir = state.workdir.read().await.clone();
            let diff = capture_workspace_git_diff(&workdir, 65_536);
            let status_raw = Command::new("git")
                .current_dir(&workdir)
                .args(["status", "--short"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default();
            let branch = Command::new("git")
                .current_dir(&workdir)
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            let changed: Vec<Value> = status_raw
                .lines()
                .filter(|l| l.len() >= 3)
                .map(|l| {
                    json!({
                        "code": l[..2].trim(),
                        "path": l[3..].trim()
                    })
                })
                .collect();
            let payload = json!({
                "ok": true,
                "branch": branch,
                "changed": changed,
                "diff": diff
            })
            .to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("POST", "/api/shell") => {
            let workdir = state.workdir.read().await.clone();
            let cmd = body_json["command"].as_str().unwrap_or("").trim().to_string();
            if cmd.is_empty() {
                write_http(&mut stream, 400, "application/json", b"{\"ok\":false,\"error\":\"command required\"}").await?;
                return Ok(());
            }
            let extra_env = vec![
                ("OPENAI_BASE_URL".into(), format!("{}/v1", state.bind_url)),
                ("ANTHROPIC_BASE_URL".into(), state.bind_url.clone()),
            ];
            match run_shell_command(&state.store, &cmd, &workdir, Some(60_000), &extra_env).await {
                Ok(out) => {
                    state.store.record_telemetry(TelemetryEntry {
                        id: new_id("tel"),
                        ts_ms: now_epoch_ms(),
                        session_id: None,
                        category: "tool".into(),
                        name: "terminal".into(),
                        status: if out.exit_code == Some(0) { "ok".into() } else { "error".into() },
                        elapsed_ms: out.wall_time_ms,
                        tokens: 0,
                        detail: cmd,
                    });
                    let payload = json!({ "ok": true, "result": out }).to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("POST", "/api/workdir") => {
            let raw = body_json["path"].as_str().unwrap_or("").trim();
            if raw.is_empty() {
                write_http(&mut stream, 400, "application/json", b"{\"ok\":false,\"error\":\"path required\"}").await?;
                return Ok(());
            }
            let candidate = expand_tilde(raw);
            if !candidate.is_dir() {
                let payload = json!({ "ok": false, "error": format!("directory not found: {}", candidate.display()) }).to_string();
                write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                return Ok(());
            }
            {
                let mut wd = state.workdir.write().await;
                *wd = candidate.clone();
            }
            let local_manifest = candidate.join("sweat.yaml");
            if local_manifest.is_file() {
                if let Ok((fresh, mp)) = load_manifest(Some(&local_manifest)) {
                    *state.manifest.write().await = fresh;
                    *state.manifest_path.write().await = mp;
                }
            }
            let payload = json!({ "ok": true, "workdir": candidate.to_string_lossy() }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }

        // ---- Sessions & Threads ----
        ("GET", "/api/sessions") => {
            let sessions = state.store.list_sessions(80);
            let payload = json!({ "ok": true, "sessions": sessions }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("POST", "/api/sessions/new") => {
            let workdir = state.workdir.read().await.clone();
            let title = body_json["title"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Nova conversa")
                .to_string();
            let profile = body_json["profile"]
                .as_str()
                .unwrap_or("default-coder")
                .to_string();
            let rec = SessionRecord {
                id: new_id("sess"),
                title,
                workdir: workdir.to_string_lossy().to_string(),
                profile,
                status: "idle".into(),
                created_at_ms: now_epoch_ms(),
                updated_at_ms: now_epoch_ms(),
                messages: vec![],
                inbox: vec![],
                attempts: vec![],
                failover_timeline: String::new(),
                snapshots: vec![],
                total_prompt_tokens: 0,
                total_completion_tokens: 0,
            };
            match state.store.save_session(&rec) {
                Ok(_) => {
                    let payload = json!({ "ok": true, "session": rec }).to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("POST", "/api/sessions/delete") => {
            let id = body_json["session_id"].as_str().unwrap_or("");
            match state.store.delete_session(id) {
                Ok(_) => {
                    write_http(&mut stream, 200, "application/json", b"{\"ok\":true}").await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("POST", "/api/sessions/compact") => {
            let id = body_json["session_id"].as_str().unwrap_or("");
            match state.store.load_session(id) {
                Ok(mut sess) => {
                    let before = sess.messages.len();
                    sess.messages = compact_messages(&sess.messages, DEFAULT_CONTEXT_WINDOW / 4);
                    sess.updated_at_ms = now_epoch_ms();
                    let after = sess.messages.len();
                    let _ = state.store.save_session(&sess);
                    let payload = json!({ "ok": true, "before": before, "after": after, "session": sess }).to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 404, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("POST", "/api/run") => {
            let manifest = state.manifest.read().await.clone();
            let workdir = state.workdir.read().await.clone();
            let opts = RunSessionOptions {
                session_id: body_json["session_id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string()),
                prompt: body_json["prompt"].as_str().unwrap_or("").to_string(),
                profile: body_json["profile"]
                    .as_str()
                    .unwrap_or("default-coder")
                    .to_string(),
                worker: body_json["worker"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string()),
                smart_route: body_json["smart_route"].as_bool().unwrap_or(true),
                auto_approve: body_json["auto_approve"].as_bool().unwrap_or(false),
                max_steps: body_json["max_steps"].as_u64().unwrap_or(4) as usize,
                proxy_url: Some(state.bind_url.clone()),
                delivery: match body_json["delivery"].as_str() {
                    Some("steer") => InboxDelivery::Steer,
                    _ => InboxDelivery::Input,
                },
            };
            match run_session_turn(&state.store, &manifest, &workdir, opts).await {
                Ok(res) => {
                    let payload = json!({ "ok": res.exit_code == 0, "result": res }).to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("POST", "/api/probe") => {
            let manifest = state.manifest.read().await.clone();
            let mut results = Vec::new();
            if let Some(url) = body_json["base_url"].as_str().filter(|s| !s.trim().is_empty()) {
                let rid = body_json["router_id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("adhoc-router");
                let rcfg = RouterConfig {
                    base_url: url.to_string(),
                    api_key_env: body_json["api_key_env"].as_str().unwrap_or("").to_string(),
                    auto_discover_models: true,
                    manual_models: vec![],
                };
                results.push(probe_router(&state.store, rid, &rcfg).await);
            } else if let Some(rid) = body_json["router_id"].as_str().filter(|s| !s.trim().is_empty()) {
                if let Some(rcfg) = manifest.routers.get(rid) {
                    results.push(probe_router(&state.store, rid, rcfg).await);
                }
            } else {
                for (rid, rcfg) in &manifest.routers {
                    results.push(probe_router(&state.store, rid, rcfg).await);
                }
            }
            let payload = json!({ "ok": true, "results": results }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("GET", "/api/models") => {
            let probed = state.store.load_probed_routers();
            let payload = json!({ "ok": true, "routers": probed }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("POST", "/api/swarm") => {
            let manifest = state.manifest.read().await.clone();
            let workdir = state.workdir.read().await.clone();
            let goal = body_json["goal"].as_str().unwrap_or("").to_string();
            let auto_merge = body_json["merge"].as_bool().unwrap_or(false);
            let explicit: Option<Vec<SwarmSubtask>> = body_json
                .get("subtasks")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            match run_universal_swarm(
                &state.store,
                &manifest,
                &workdir,
                &goal,
                explicit,
                auto_merge,
                Some(state.bind_url.clone()),
            )
            .await
            {
                Ok(res) => {
                    let payload = json!({ "ok": true, "swarm": res }).to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("GET", "/api/profiles") => {
            let profiles = list_all_profiles();
            let payload = json!({ "ok": true, "profiles": profiles }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("POST", "/api/forge") => {
            let req = ForgeRequest {
                id: body_json["id"].as_str().unwrap_or("").to_string(),
                area: body_json["area"].as_str().unwrap_or("General").to_string(),
                goal: body_json["goal"].as_str().unwrap_or("").to_string(),
                recommended_skills: body_json["recommended_skills"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default(),
                recommended_mcps: body_json["recommended_mcps"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default(),
            };
            let custom_body = body_json["system_prompt"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string());
            match forge_profile(&req, custom_body) {
                Ok(profile) => {
                    let registry_entry = export_registry_entry(&profile, "shorastes/sweat-registry");
                    let payload = json!({
                        "ok": true,
                        "profile": profile,
                        "registry_entry": registry_entry
                    })
                    .to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("GET", "/api/images") => {
            let images = state.store.list_images(50);
            let payload = json!({ "ok": true, "images": images }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("POST", "/api/image") => {
            let manifest = state.manifest.read().await.clone();
            let workdir = state.workdir.read().await.clone();
            let req = ImageGenerateRequest {
                prompt: body_json["prompt"].as_str().unwrap_or("").to_string(),
                aspect_ratio: body_json["aspect_ratio"].as_str().unwrap_or("1:1").to_string(),
                output_path: body_json["output_path"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string()),
                worker: body_json["worker"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string()),
            };
            match generate_image_from_manifest(&state.store, &manifest, &workdir, &req).await {
                Ok(rec) => {
                    let payload = json!({ "ok": true, "image": rec }).to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("GET", "/api/image-file") => {
            let req_path = query.get("path").cloned().unwrap_or_default();
            let candidate = PathBuf::from(&req_path);
            let allowed = state
                .store
                .list_images(200)
                .into_iter()
                .any(|img| img.output_path == req_path);
            if allowed && candidate.exists() {
                if let Ok(bytes) = fs::read(&candidate) {
                    let ct = if req_path.ends_with(".jpg") || req_path.ends_with(".jpeg") {
                        "image/jpeg"
                    } else if req_path.ends_with(".webp") {
                        "image/webp"
                    } else {
                        "image/png"
                    };
                    write_http(&mut stream, 200, ct, &bytes).await?;
                    return Ok(());
                }
            }
            write_http(&mut stream, 404, "application/json", b"{\"error\":\"image not found\"}").await?;
        }
        ("GET", "/api/telemetry") => {
            let items = state.store.list_telemetry(100);
            let payload = json!({ "ok": true, "telemetry": items }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("POST", "/api/snapshot") => {
            let workdir = state.workdir.read().await.clone();
            match capture_snapshot(&workdir) {
                Ok(info) => {
                    let payload = json!({ "ok": true, "snapshot": info }).to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("POST", "/api/rollback") => {
            let workdir = state.workdir.read().await.clone();
            let tree_id = body_json["tree_id"].as_str().unwrap_or("");
            let paths: Vec<String> = body_json["paths"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();
            match rollback_snapshot(&workdir, tree_id, &paths) {
                Ok(restored) => {
                    let payload = json!({ "ok": true, "restored": restored }).to_string();
                    write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("POST", "/api/approvals") => {
            let action = body_json["action"].as_str().unwrap_or("");
            let resource = body_json["resource"].as_str().unwrap_or("*");
            let effect = body_json["effect"].as_str().unwrap_or("allow");
            match state.store.add_approval(action, resource, effect) {
                Ok(_) => {
                    write_http(&mut stream, 200, "application/json", b"{\"ok\":true}").await?;
                }
                Err(e) => {
                    let payload = json!({ "ok": false, "error": e }).to_string();
                    write_http(&mut stream, 400, "application/json", payload.as_bytes()).await?;
                }
            }
        }
        ("POST", "/api/config/router") => {
            let id = body_json["id"].as_str().unwrap_or("").trim().to_string();
            let base_url = body_json["base_url"].as_str().unwrap_or("").trim().to_string();
            if id.is_empty() || base_url.is_empty() {
                write_http(&mut stream, 400, "application/json", b"{\"ok\":false,\"error\":\"id and base_url required\"}").await?;
                return Ok(());
            }
            let rcfg = RouterConfig {
                base_url,
                api_key_env: body_json["api_key_env"].as_str().unwrap_or("").trim().to_string(),
                auto_discover_models: body_json["auto_discover_models"].as_bool().unwrap_or(true),
                manual_models: body_json["manual_models"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default(),
            };
            {
                let mut m = state.manifest.write().await;
                let mp = state.manifest_path.read().await.clone();
                m.routers.insert(id.clone(), rcfg.clone());
                let _ = save_manifest(&m, &mp);
            }
            let probe = probe_router(&state.store, &id, &rcfg).await;
            let payload = json!({ "ok": true, "router_id": id, "probe": probe }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("POST", "/api/config/worker") => {
            let id = body_json["id"].as_str().unwrap_or("").trim().to_string();
            if id.is_empty() {
                write_http(&mut stream, 400, "application/json", b"{\"ok\":false,\"error\":\"worker id required\"}").await?;
                return Ok(());
            }
            let wcfg = WorkerConfig {
                worker_type: body_json["type"].as_str().unwrap_or("api").to_string(),
                router: body_json["router"].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()),
                base_url: body_json["base_url"].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()),
                api_key_env: body_json["api_key_env"].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()),
                model: body_json["model"].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()),
                protocol: body_json["protocol"].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()),
                command: body_json["command"].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()),
                args: body_json["args"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default(),
                role: body_json["role"].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()),
                context_window: body_json["context_window"].as_u64(),
                enabled: body_json["enabled"].as_bool().unwrap_or(true),
            };
            {
                let mut m = state.manifest.write().await;
                let mp = state.manifest_path.read().await.clone();
                m.workers.insert(id.clone(), wcfg);
                if !m.routing.default_chain.contains(&id) {
                    m.routing.default_chain.push(id.clone());
                }
                let _ = save_manifest(&m, &mp);
            }
            let payload = json!({ "ok": true, "worker_id": id }).to_string();
            write_http(&mut stream, 200, "application/json", payload.as_bytes()).await?;
        }
        ("POST", "/api/config/reload") => {
            let mp = state.manifest_path.read().await.clone();
            if let Ok((fresh, _)) = load_manifest(Some(&mp)) {
                *state.manifest.write().await = fresh;
            }
            write_http(&mut stream, 200, "application/json", b"{\"ok\":true}").await?;
        }

        ("GET", p) => {
            serve_static(&mut stream, &state.ui_dir, p).await?;
        }
        _ => {
            write_http(&mut stream, 404, "application/json", b"{\"error\":\"not found\"}").await?;
        }
    }

    Ok(())
}

fn list_workspace_files(root: &Path, limit: usize) -> Vec<Value> {
    let mut out = Vec::new();
    collect_files_rec(root, root, limit, &mut out);
    out
}

fn collect_files_rec(dir: &Path, root: &Path, limit: usize, out: &mut Vec<Value>) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut sorted: Vec<_> = entries.flatten().collect();
    sorted.sort_by_key(|e| (!e.path().is_dir(), e.file_name()));
    for entry in sorted {
        if out.len() >= limit {
            break;
        }
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            ".git" | "target" | "node_modules" | ".sweat-tmp" | ".blood"
        ) {
            continue;
        }
        if let Ok(rel) = p.strip_prefix(root) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let is_dir = p.is_dir();
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push(json!({
                "path": rel_str,
                "name": name,
                "is_dir": is_dir,
                "size": size
            }));
            if is_dir {
                collect_files_rec(&p, root, limit, out);
            }
        }
    }
}

fn read_safe_workspace_file(workdir: &Path, rel: &str) -> Result<String, String> {
    if rel.trim().is_empty() || rel.contains("..") {
        return Err("invalid file path".into());
    }
    let full = workdir.join(rel);
    let meta = fs::metadata(&full).map_err(|e| format!("cannot read {}: {}", rel, e))?;
    if meta.len() > 512 * 1024 {
        return Err("file larger than 512 KiB preview limit".into());
    }
    fs::read_to_string(&full).map_err(|e| format!("read error {}: {}", rel, e))
}

async fn handle_sse_stream(mut stream: TcpStream, state: ServerState) -> Result<(), String> {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nAccess-Control-Allow-Origin: *\r\n\r\n";
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let _ = stream
        .write_all(b"event: connected\ndata: {\"program\":\"sweat-harness\",\"version\":\"0.2.0\"}\n\n")
        .await;

    let mut rx = state.store.subscribe();
    loop {
        tokio::select! {
            res = rx.recv() => {
                match res {
                    Ok(ev) => {
                        let line = format!("event: {}\ndata: {}\n\n", ev.kind, serde_json::to_string(&ev).unwrap_or_default());
                        if stream.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(20)) => {
                if stream.write_all(b": keepalive\n\n").await.is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn serve_static(stream: &mut TcpStream, ui_dir: &Path, path: &str) -> Result<(), String> {
    let rel = if path == "/" || path.is_empty() {
        "index.html"
    } else {
        path.trim_start_matches('/')
    };
    if rel.contains("..") {
        write_http(stream, 403, "text/plain", b"Forbidden").await?;
        return Ok(());
    }
    let full = ui_dir.join(rel);
    if !full.is_file() {
        write_http(stream, 404, "text/plain", b"Not Found").await?;
        return Ok(());
    }
    let bytes = fs::read(&full).map_err(|e| e.to_string())?;
    let ct = match full.extension().and_then(|s| s.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    };
    write_http(stream, 200, ct, &bytes).await
}

async fn write_http(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        reason,
        content_type,
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(body).await.map_err(|e| e.to_string())
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}
