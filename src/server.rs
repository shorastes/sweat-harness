//! Local HTTP server: Studio UI, configuration API, live events and the `/v1` model proxy.

use base64::Engine as _;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, RwLock};
use tokio::task::JoinHandle;

use crate::cli_bridge::{preset, PRESETS};
use crate::cli_detect::{detect_all, known_ids, worker_for};
use crate::config::{
    default_image_workers, edit_manifest, ensure_ollama_router, expand_tilde, global_manifest_path,
    load_manifest, manifest_defines, replace_worker_refs, resolve_manifest_path, scrub_backup,
    HarnessManifest, HookConfig, ImageWorkerConfig, PermissionConfig, RouterConfig, WorkerConfig,
};
use crate::context::{compact_messages, estimate_tokens, DEFAULT_CONTEXT_WINDOW};
use crate::forge::{
    custom_profile_path, delete_profile, export_registry_entry, forge_profile, generate_draft,
    list_all_profiles, registry_items, search_registry, ForgeRequest,
};
use crate::image_bridge::{
    generate_image_from_manifest, mcp_configure, mcp_targets, sniff_image, ImageGenerateRequest,
};
use crate::proc::{atomic_write, std_command, tokio_command};
use crate::providers::{detect_local_llms, execute_chain_with_failover, probe_router, ChainRequest};
use crate::proxy::{handle_anthropic_messages, handle_openai_chat_completions, ProxyResponse};
use crate::run_ctx::{Approver, Decision, RunCtx, RunManager};
use crate::secrets;
use crate::session::{run_session_turn, RunSessionOptions};
use crate::snapshot::{capture_snapshot, capture_workspace_git_diff, rollback_snapshot};
use crate::store::{
    new_id, now_epoch_ms, HarnessEvent, HarnessStore, InboxDelivery, SessionMessage, SessionRecord,
    TelemetryEntry,
};
use crate::swarm::{discard_swarm, list_runs, merge_swarm_with_gate, run_universal_swarm, save_run, SwarmSubtask};
use crate::tools::shell::run_shell_command;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_MAX_STEPS: u64 = 0; // 0 = unlimited (stops naturally or when user hits Stop)
const JSON: &str = "application/json";

#[derive(Clone)]
pub struct ServerState {
    store: HarnessStore,
    manager: RunManager,
    manifest: Arc<RwLock<HarnessManifest>>,
    manifest_path: Arc<RwLock<PathBuf>>,
    /// `--manifest` given at startup: wins over whatever the workspace contains.
    explicit_manifest: Option<PathBuf>,
    workdir: Arc<RwLock<PathBuf>>,
    ui_dir: PathBuf,
    bind_url: String,
    loopback: bool,
    /// Secret the UI must send as `Authorization: Bearer ...`. Without it the local API is open to any page.
    api_token: String,
}

struct Reply {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

type Failure = (u16, String);
type Outcome = Result<Value, Failure>;

fn bad(e: impl ToString) -> Failure {
    (400, e.to_string())
}

impl Reply {
    fn json(status: u16, v: &Value) -> Self {
        Self {
            status,
            content_type: JSON.into(),
            body: v.to_string().into_bytes(),
        }
    }
}

pub struct ServerOptions {
    pub explicit_manifest: Option<PathBuf>,
    pub workdir: PathBuf,
    /// Reopen the last project instead of `workdir` (desktop app).
    pub restore_workdir: bool,
    pub ui_dir: PathBuf,
    pub host: String,
    pub port: u16,
}

pub async fn start_http_server(
    store: HarnessStore,
    manager: RunManager,
    opts: ServerOptions,
) -> Result<(), String> {
    crate::updater::cleanup_old();
    let mut workdir = clean_dir(&opts.workdir);
    if opts.restore_workdir {
        if let Some(last) = load_recents(&store).into_iter().map(PathBuf::from).find(|p| p.is_dir()) {
            workdir = last;
        }
    }
    let manifest_path = resolve_manifest_path(opts.explicit_manifest.as_deref(), &workdir);
    let manifest = load_manifest(&manifest_path)?;

    let addr = format!("{}:{}", opts.host, opts.port);
    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("failed to bind {}: {}", addr, e))?;
    let local = listener.local_addr().map_err(|e| format!("local_addr error: {}", e))?;
    let bind_url = format!("http://{}:{}", opts.host, local.port());

    // Only after the bind: a second instance must not touch the sessions of the first.
    store.recover_interrupted();

    eprintln!("Sweat Harness {} listening on {}", VERSION, bind_url);
    eprintln!("  Workspace UI : {}/", bind_url);
    eprintln!("  OpenAI Proxy : {}/v1/chat/completions", bind_url);
    eprintln!("  Claude Proxy : {}/v1/messages", bind_url);
    eprintln!("  Live SSE     : {}/api/events", bind_url);

    let state = ServerState {
        store,
        manager,
        manifest: Arc::new(RwLock::new(manifest)),
        manifest_path: Arc::new(RwLock::new(manifest_path)),
        explicit_manifest: opts.explicit_manifest,
        workdir: Arc::new(RwLock::new(workdir)),
        ui_dir: opts.ui_dir,
        bind_url,
        loopback: local.ip().is_loopback(),
        api_token: new_id("st") + &new_id("tk"),
    };

    loop {
        // Transient accept errors (aborted handshakes, fd pressure) must not take the app down.
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                eprintln!("accept error: {}", e);
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let st = state.clone();
        tokio::spawn(async move {
            let _ = handle_connection(stream, st).await;
        });
    }
}

// ---- Connection handling ----

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
    remote: Option<std::net::SocketAddr>,
}

async fn read_request(stream: &mut TcpStream, remote: Option<std::net::SocketAddr>) -> Result<Option<Request>, Failure> {
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 16_384];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.map_err(bad)?;
        if n == 0 {
            return Ok(None);
        }
        let from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            break from + pos + 4;
        }
        if buf.len() > 65_536 {
            return Err((431, "headers too large".into()));
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let mut parts = lines.next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    if headers.contains_key("transfer-encoding") {
        return Err((411, "chunked bodies are not supported; send Content-Length".into()));
    }
    let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if length > 16 * 1024 * 1024 {
        return Err((413, "payload too large".into()));
    }
    if headers.get("expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
    }
    while buf.len() < header_end + length {
        let n = stream.read(&mut chunk).await.map_err(bad)?;
        if n == 0 {
            return Err(bad("incomplete request body"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf[header_end..header_end + length].to_vec();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (target, HashMap::new()),
    };
    Ok(Some(Request { method, path: percent_decode(&path), query, headers, body, remote }))
}

fn host_name(authority: &str) -> &str {
    if authority.starts_with('[') {
        return authority.split(']').next().unwrap_or("").trim_start_matches('[');
    }
    authority.split(':').next().unwrap_or("")
}

fn is_loopback_name(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Requests a browser makes on behalf of a local web page always carry an Origin (or Referer).
fn is_browser_request(req: &Request) -> bool {
    req.headers.contains_key("origin") || req.headers.contains_key("referer")
}

fn token_matches(req: &Request, state: &ServerState) -> bool {
    if state.api_token.is_empty() {
        return true;
    }
    let header = req
        .headers
        .get("authorization")
        .map(|v| v.strip_prefix("Bearer ").unwrap_or(v).trim().to_string())
        .or_else(|| req.headers.get("x-sweat-token").cloned())
        .or_else(|| req.query.get("token").cloned())
        .unwrap_or_default();
    header.len() == state.api_token.len()
        && header.bytes().zip(state.api_token.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// The static UI (page, module scripts, styles, icons) is public so the webview can always draw
/// itself: browsers request those without the token, and a 401 on a stylesheet leaves the whole
/// interface unstyled. The document at "/" is a page load the browser marks `Sec-Fetch-Site:
/// none`, which must be served too or the webview shows the 401 body as the app. Nothing behind
/// these paths does any work.
fn is_static_asset_path(path: &str) -> bool {
    if path == "/" {
        return true;
    }
    if path.starts_with("/api/") || path.starts_with("/v1/") {
        return false;
    }
    path.split('/')
        .skip(1)
        .all(|part| !part.is_empty() && part != ".." && !part.contains('\\'))
}

/// curl and scripts on this machine send no Origin and may skip the token. A browser request that
/// carries an Origin or Sec-Fetch-Site value is always checked: the page's own fetches send the
/// token, cross-site ones are refused before this runs.
fn is_authorized(req: &Request, state: &ServerState) -> bool {
    if token_matches(req, state) {
        return true;
    }
    (req.method == "GET" && is_static_asset_path(&req.path))
        || (!is_browser_request(req)
            && !req.headers.contains_key("sec-fetch-site")
            && req.remote.is_none_or(|r| r.ip().is_loopback()))
}

/// True when a browser tells us the request came from another site. Absent header (old browser,
/// curl) is not evidence of anything, so only an explicit cross-site value refuses.
fn is_cross_site_fetch(req: &Request) -> bool {
    req.headers
        .get("sec-fetch-site")
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "cross-site" | "same-site"))
}

/// The API can run commands, so web pages must not reach it: `Origin` blocks cross-site requests
/// and the `Host` check blocks DNS rebinding, where a hostile domain resolves to 127.0.0.1.
fn is_allowed_caller(headers: &HashMap<String, String>, loopback: bool) -> bool {
    let host = headers.get("host").map(String::as_str).unwrap_or("");
    if loopback && !host.is_empty() && !is_loopback_name(host_name(host)) {
        return false;
    }
    match headers.get("origin") {
        None => true,
        Some(o) => {
            let authority = o.split_once("://").map(|(_, a)| a).unwrap_or("");
            !authority.is_empty()
                && (authority.eq_ignore_ascii_case(host) || (loopback && is_loopback_name(host_name(authority))))
        }
    }
}

async fn handle_connection(mut stream: TcpStream, state: ServerState) -> Result<(), String> {
    let fail = |(status, msg): Failure| Reply::json(status, &json!({ "ok": false, "error": msg }));
    let peer = stream.peer_addr().ok();
    let req = match tokio::time::timeout(Duration::from_secs(60), read_request(&mut stream, peer)).await {
        Ok(Ok(Some(r))) => r,
        Ok(Ok(None)) | Err(_) => return Ok(()),
        Ok(Err(e)) => return write_reply(&mut stream, fail(e), None).await,
    };
    if !is_allowed_caller(&req.headers, state.loopback) {
        return write_reply(&mut stream, fail((403, "origem não permitida".into())), None).await;
    }
    let origin = req.headers.get("origin").cloned();
    let origin = origin.as_deref();
    // The token is only handed to the page over loopback; every other request must present it.
    // Note: `GET /api/session?id=...` loads a saved conversation and must fall through to `route()`.
    let wants_auth_token = req.method == "GET"
        && (req.path == "/api/auth/token"
            || (req.path == "/api/session" && !req.query.contains_key("id")));
    if wants_auth_token {
        let remote = req.remote.is_none_or(|r| r.ip().is_loopback());
        let reply = if remote && is_allowed_caller(&req.headers, state.loopback) {
            Reply::json(200, &json!({ "ok": true, "token": state.api_token, "version": VERSION }))
        } else {
            Reply::json(403, &json!({ "ok": false, "error": "a sessão só é entregue a este computador" }))
        };
        return write_reply(&mut stream, reply, origin).await;
    }
    if is_cross_site_fetch(&req) {
        return write_reply(&mut stream, fail((403, "origem não permitida".into())), origin).await;
    }
    if !is_authorized(&req, &state) {
        return write_reply(&mut stream, fail((401, "sessão inválida: abra a interface pelo endereço mostrado pelo Sweat Harness".into())), origin).await;
    }
    if req.method == "OPTIONS" {
        let reply = Reply { status: 204, content_type: JSON.into(), body: vec![] };
        return write_reply(&mut stream, reply, origin).await;
    }
    if req.method == "GET" && req.path == "/api/events" {
        return stream_events(stream, state.store.subscribe(), None, origin).await;
    }
    let body: Value = if req.body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return write_reply(&mut stream, fail(bad(format!("JSON inválido: {}", e))), origin).await,
        }
    };
    if req.method == "POST" && req.path == "/api/run" && body["stream"] == true {
        // Subscribe first, otherwise the earliest events of a fast run would be lost.
        let rx = state.store.subscribe();
        return match start_chat(&state, &body).await {
            Ok(run) => {
                let id = run.run_id.clone();
                stream_events(stream, rx, Some(id), origin).await
            }
            Err(e) => write_reply(&mut stream, fail(e), origin).await,
        };
    }
    let reply = match route(&state, &req, &body).await {
        Ok(r) => r,
        Err(e) => fail(e),
    };
    write_reply(&mut stream, reply, origin).await
}

async fn write_reply(stream: &mut TcpStream, reply: Reply, origin: Option<&str>) -> Result<(), String> {
    let reason = match reply.status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        reply.status,
        reason,
        reply.content_type,
        reply.body.len(),
        cors(origin),
    );
    stream.write_all(head.as_bytes()).await.map_err(|e| e.to_string())?;
    stream.write_all(&reply.body).await.map_err(|e| e.to_string())
}

/// Only reached by origins that already passed [`is_allowed_caller`].
fn cors(origin: Option<&str>) -> String {
    origin
        .map(|o| {
            format!(
                "Access-Control-Allow-Origin: {}\r\nVary: Origin\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization, x-api-key, anthropic-version\r\n",
                o
            )
        })
        .unwrap_or_default()
}

/// Server-sent events: the global feed, or a single run (which ends with `run.completed`).
async fn stream_events(
    mut stream: TcpStream,
    mut rx: broadcast::Receiver<HarnessEvent>,
    run_id: Option<String>,
    origin: Option<&str>,
) -> Result<(), String> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\n{}\r\nevent: connected\ndata: {}\n\n",
        cors(origin),
        json!({ "program": "sweat-harness", "version": VERSION, "run_id": run_id })
    );
    stream.write_all(head.as_bytes()).await.map_err(|e| e.to_string())?;
    let mut probe = [0u8; 64];
    loop {
        tokio::select! {
            res = rx.recv() => {
                let text = match res {
                    Ok(ev) => {
                        if run_id.is_some() && ev.payload["run_id"].as_str() != run_id.as_deref() {
                            continue;
                        }
                        let last = run_id.is_some() && ev.kind == "run.completed";
                        let text = format!("event: {}\ndata: {}\n\n", ev.kind, serde_json::to_string(&ev).unwrap_or_default());
                        if last {
                            return stream.write_all(text.as_bytes()).await.map_err(|e| e.to_string());
                        }
                        text
                    }
                    // The client missed events and must reload its state.
                    Err(broadcast::error::RecvError::Lagged(n)) => format!("event: resync\ndata: {{\"missed\":{}}}\n\n", n),
                    Err(_) => return Ok(()),
                };
                if stream.write_all(text.as_bytes()).await.is_err() {
                    return Ok(());
                }
            }
            // Notices a closed tab right away instead of at the next event.
            n = stream.read(&mut probe) => {
                if matches!(n, Ok(0) | Err(_)) {
                    return Ok(());
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(20)) => {
                if stream.write_all(b": keepalive\n\n").await.is_err() {
                    return Ok(());
                }
            }
        }
    }
}

// ---- Request helpers ----

fn text<'a>(body: &'a Value, key: &str) -> &'a str {
    body[key].as_str().unwrap_or("").trim()
}

fn opt_text(body: &Value, key: &str) -> Option<String> {
    Some(text(body, key)).filter(|s| !s.is_empty()).map(str::to_string)
}

fn required(body: &Value, key: &str) -> Result<String, Failure> {
    opt_text(body, key).ok_or_else(|| bad(format!("campo obrigatório: {}", key)))
}

fn string_list(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default()
}

/// `C:\dir\.` and `\\?\C:\dir` confuse several CLIs, so the workspace path is kept plain.
fn clean_dir(path: &Path) -> PathBuf {
    let full = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = full.to_string_lossy();
    match raw.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        Some(rest) => PathBuf::from(format!(r"\\{}", &rest[4..])),
        None => full,
    }
}

impl ServerState {
    async fn view(&self) -> (HarnessManifest, PathBuf) {
        (self.manifest.read().await.clone(), self.workdir.read().await.clone())
    }

    async fn reload(&self) -> Result<(), Failure> {
        let path = self.manifest_path.read().await.clone();
        let fresh = load_manifest(&path).map_err(bad)?;
        *self.manifest.write().await = fresh;
        self.store.emit("config.changed", None, json!({}));
        Ok(())
    }

    async fn edit<T>(
        &self,
        path: &Path,
        f: impl FnOnce(&mut HarnessManifest, &HarnessManifest) -> Result<T, String>,
    ) -> Result<T, Failure> {
        let (_, out) = edit_manifest(path, f).map_err(bad)?;
        self.reload().await?;
        Ok(out)
    }

    /// File that defines an item. Things inherited from the global manifest are edited there
    /// instead of being shadowed by a copy in the project; new items go to the active manifest.
    async fn owner_of(&self, has: impl Fn(&HarnessManifest) -> bool) -> PathBuf {
        let current = self.manifest_path.read().await.clone();
        let global = global_manifest_path();
        if !manifest_defines(&current, &has) && manifest_defines(&global, &has) {
            global
        } else {
            current
        }
    }

    /// Active manifest plus the global one, without duplicates.
    async fn layers(&self) -> Vec<PathBuf> {
        let mut v = vec![self.manifest_path.read().await.clone(), global_manifest_path()];
        v.dedup();
        v
    }

    fn start(&self, kind: &str, body: &Value, session: Option<String>, prompt: &str) -> Result<RunCtx, Failure> {
        let (run_id, cancel) = self
            .manager
            .start(kind, opt_text(body, "run_id"), session.clone(), prompt)
            .map_err(|e| (409, e))?;
        let mut ctx = RunCtx::detached(&self.store);
        ctx.run_id = run_id;
        ctx.session_id = session;
        ctx.manager = self.manager.clone();
        ctx.cancel = cancel;
        ctx.approver = Approver::Ui;
        ctx.turbo = body["auto_approve"] == true;
        ctx.proxy_url = Some(self.bind_url.clone());
        ctx.emit("run.started", json!({ "kind": kind, "prompt": prompt.chars().take(400).collect::<String>() }));
        Ok(ctx)
    }

    fn scratch(&self) -> Result<PathBuf, Failure> {
        let dir = self.store.root().join("scratch");
        fs::create_dir_all(&dir).map_err(bad)?;
        Ok(dir)
    }
}

struct Started {
    run_id: String,
    session_id: Option<String>,
    done: JoinHandle<Value>,
}

/// Runs `job` in the background. The run is always closed with `run.completed`, even on a panic.
fn launch(ctx: &RunCtx, kind: &'static str, job: impl Future<Output = Result<Value, String>> + Send + 'static) -> Started {
    let outer = ctx.clone();
    let done = tokio::spawn(async move {
        let mut payload = match tokio::spawn(job).await {
            Ok(Ok(v)) => json!({ "ok": v["exit_code"].as_u64().unwrap_or(0) == 0, "result": v }),
            Ok(Err(e)) => json!({ "ok": false, "error": e }),
            Err(e) => json!({ "ok": false, "error": format!("falha interna: {}", e) }),
        };
        payload["kind"] = json!(kind);
        outer.manager.finish(&outer.run_id);
        outer.emit("run.completed", payload.clone());
        payload
    });
    Started { run_id: ctx.run_id.clone(), session_id: ctx.session_id.clone(), done }
}

async fn respond(body: &Value, run: Started) -> Outcome {
    if body["wait"] == true {
        return run.done.await.map_err(|e| (500, e.to_string()));
    }
    Ok(json!({ "ok": true, "run_id": run.run_id, "session_id": run.session_id }))
}

async fn start_chat(state: &ServerState, body: &Value) -> Result<Started, Failure> {
    let (manifest, workdir) = state.view().await;
    let mut prompt = text(body, "prompt").to_string();
    let mut worker = opt_text(body, "worker");
    let review = body["mode"] == "review";
    let plan_mode = body["mode"] == "plan";
    let images = string_list(&body["images"]);
    if review {
        let diff = capture_workspace_git_diff(&workdir, 120_000);
        if diff.trim().is_empty() {
            return Err(bad("não há alterações no workspace para revisar"));
        }
        worker = worker.or_else(|| manifest.routing.reviewer_worker.clone().filter(|w| !w.is_empty()));
        prompt = format!(
            "Revise o diff abaixo. Aponte bugs, regressões, riscos de segurança e testes ausentes, do mais grave ao menos grave, citando arquivo e linha. Não altere arquivos.{}\n\n```diff\n{}\n```",
            if prompt.is_empty() { String::new() } else { format!("\nFoco pedido: {}", prompt) },
            diff
        );
    }
    if prompt.trim().is_empty() && !images.is_empty() {
        prompt = "Analyze the attached image(s).".into();
    }
    if prompt.trim().is_empty() {
        return Err(bad("o prompt não pode ser vazio"));
    }
    let session = opt_text(body, "session_id").unwrap_or_else(|| new_id("sess"));
    let profile = opt_text(body, "profile").unwrap_or_else(|| "default-coder".into());
    // Persist the session record synchronously BEFORE spawning the background task so
    // immediate GET /api/session & GET /api/sessions calls never race with a 404 or drop it.
    let clean_wd = clean_dir(&workdir);
    if state.store.load_session(&session).is_err() {
        let mut init_rec = new_session(&clean_wd, &prompt.chars().take(64).collect::<String>(), &profile);
        init_rec.id = session.clone();
        init_rec.status = "running".into();
        let _ = state.store.save_session(&init_rec);
    }
    let mut ctx = state.start("chat", body, Some(session.clone()), &prompt)?;
    ctx.read_only = review || plan_mode;
    let opts = RunSessionOptions {
        session_id: Some(session),
        prompt,
        profile,
        worker,
        smart_route: body["smart_route"].as_bool().unwrap_or(true),
        max_steps: body["max_steps"].as_u64().unwrap_or(DEFAULT_MAX_STEPS) as usize,
        delivery: match text(body, "delivery") {
            "steer" => InboxDelivery::Steer,
            _ => InboxDelivery::Input,
        },
        plan_mode,
        images,
    };
    let job = {
        let ctx = ctx.clone();
        async move {
            let res = run_session_turn(&ctx, &manifest, &clean_wd, opts).await?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
    };
    Ok(launch(&ctx, "chat", job))
}

fn new_session(workdir: &Path, title: &str, profile: &str) -> SessionRecord {
    SessionRecord {
        id: new_id("sess"),
        title: title.into(),
        workdir: clean_dir(workdir).to_string_lossy().to_string(),
        profile: profile.into(),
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
        total_cache_read_tokens: 0,
        total_cache_saved_usd: 0.0,
        total_cost_usd: 0.0,
        pinned: false,
    }
}

// ---- Routes ----

async fn route(state: &ServerState, req: &Request, body: &Value) -> Result<Reply, Failure> {
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/chat/completions") | ("POST", "/v1/messages") => {
            let (manifest, workdir) = state.view().await;
            let ProxyResponse { status, content_type, body } = if req.path == "/v1/messages" {
                handle_anthropic_messages(&state.store, &manifest, &workdir, body).await
            } else {
                handle_openai_chat_completions(&state.store, &manifest, &workdir, body).await
            };
            return Ok(Reply { status, content_type: content_type.into(), body: body.into_bytes() });
        }
        ("GET", "/api/image-file") => return image_file(state, req).await,
        ("GET", p) if !p.starts_with("/api/") && !p.starts_with("/v1/") => return serve_static(&state.ui_dir, p),
        _ => {}
    }
    let known = match req.path.as_str() {
        p if p.starts_with("/api/config/") || p.starts_with("/api/secrets") => config_api(state, req, body).await,
        _ => api(state, req, body).await,
    }?;
    known.map(|v| Reply::json(200, &v)).ok_or((404, "not found".into()))
}

async fn api(state: &ServerState, req: &Request, body: &Value) -> Result<Option<Value>, Failure> {
    let store = &state.store;
    let q = |k: &str| req.query.get(k).cloned().unwrap_or_default();
    let (manifest, workdir) = state.view().await;
    let out = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/models") => {
            let mut data: Vec<Value> = manifest
                .workers
                .iter()
                .filter(|(_, w)| w.enabled)
                .map(|(id, w)| json!({ "id": id, "object": "model", "owned_by": w.worker_type, "sweat_model": w.model }))
                .collect();
            for rec in store.load_probed_routers().values().filter(|r| manifest.routers.contains_key(&r.router_id)) {
                data.extend(rec.models.iter().map(|m| json!({ "id": m, "object": "model", "owned_by": rec.router_id })));
            }
            json!({ "object": "list", "data": data })
        }
        ("GET", "/api/status") => status(state, &manifest, &workdir).await,

        // ---- Workspace ----
        ("GET", "/api/files") => json!({
            "ok": true, "workdir": workdir.to_string_lossy(), "files": list_workspace_files(&workdir, 2000)
        }),
        ("GET", "/api/file") => {
            let content = read_safe_workspace_file(&workdir, &q("path")).map_err(bad)?;
            json!({ "ok": true, "path": q("path"), "content": content })
        }
        ("GET", "/api/diff") => {
            let git = |args: &[&str]| {
                std_command("git")
                    .current_dir(&workdir)
                    .args(["-c", "core.quotepath=false"])
                    .args(args)
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                    .unwrap_or_default()
            };
            let changed: Vec<Value> = git(&["status", "--short"])
                .lines()
                .filter_map(|l| Some(json!({ "code": l.get(..2)?.trim(), "path": l.get(3..)?.trim() })))
                .collect();
            json!({
                "ok": true, "branch": git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
                "changed": changed, "diff": capture_workspace_git_diff(&workdir, 256 * 1024)
            })
        }
        ("POST", "/api/git/revert-file") => {
            let rel = required(body, "path")?;
            git_revert_single_file(&workdir, &rel).map_err(bad)?
        }
        ("POST", "/api/git/commit") => {
            let message = required(body, "message")?;
            let files = string_list(&body["files"]);
            git_commit_changes(&workdir, &message, &files).map_err(bad)?
        }
        ("GET", "/api/sandbox/status") => {
            let caps = crate::sandbox::detect_sandbox_capabilities();
            json!({
                "ok": true,
                "mode": manifest.permissions.sandbox_mode,
                "capabilities": caps
            })
        }
        ("GET", "/api/mcp/tools") => {
            let srv = q("server");
            let query = q("q");
            let servers: Vec<Value> = crate::mcp_client::active_mcp_servers(&manifest)
                .into_iter()
                .map(|s| json!({
                    "id": s.id,
                    "transport": if s.url.as_deref().is_some_and(|u| !u.trim().is_empty()) { "http" } else { "stdio" },
                    "description": s.description
                }))
                .collect();
            let (tools, warnings) = crate::mcp_client::list_active_mcp_tools(
                &manifest,
                &workdir,
                if srv.is_empty() { None } else { Some(srv.as_str()) },
                if query.is_empty() { None } else { Some(query.as_str()) },
            )
            .await;
            json!({ "ok": true, "servers": servers, "tools": tools, "warnings": warnings })
        }
        ("POST", "/api/hooks/test") => {
            let hook = if let Some(id) = opt_text(body, "id") {
                manifest
                    .hooks
                    .iter()
                    .find(|h| h.id == id)
                    .cloned()
                    .ok_or_else(|| (404, format!("hook '{}' não encontrado", id)))?
            } else {
                HookConfig {
                    id: opt_text(body, "name").unwrap_or_else(|| "test-hook".into()),
                    event: opt_text(body, "event").unwrap_or_else(|| "PostEdit".into()),
                    matcher: opt_text(body, "matcher").unwrap_or_else(|| "*".into()),
                    command: required(body, "command")?,
                    enabled: true,
                    timeout_ms: body["timeout_ms"].as_u64(),
                }
            };
            let cancel = crate::run_ctx::CancelToken::new();
            let exec = crate::hooks::run_single_hook(
                &hook,
                &hook.event,
                "test",
                "",
                &workdir,
                &json!({ "test": true }),
                &cancel,
            )
            .await;
            json!({ "ok": exec.exit_code == Some(0), "execution": exec })
        }
        ("POST", "/api/shell") => {
            let cmd = required(body, "command")?;
            let ctx = state.start("shell", body, None, &cmd)?;
            let env = vec![
                ("SWEAT_PROXY_URL".to_string(), state.bind_url.clone()),
                ("SWEAT_HARNESS_URL".to_string(), state.bind_url.clone()),
            ];
            let res = run_shell_command(store, &cmd, &workdir, Some(600_000), &env, &ctx.cancel).await;
            state.manager.finish(&ctx.run_id);
            let out = res.map_err(bad)?;
            store.record_telemetry(TelemetryEntry {
                id: new_id("tel"),
                ts_ms: now_epoch_ms(),
                session_id: None,
                category: "tool".into(),
                name: "terminal".into(),
                status: if out.exit_code == Some(0) { "ok" } else { "error" }.into(),
                elapsed_ms: out.wall_time_ms,
                tokens: 0,
                detail: cmd,
            });
            json!({ "ok": true, "result": out })
        }
        ("GET", "/api/workdirs") => json!({ "ok": true, "current": workdir.to_string_lossy(), "recent": load_recents(store) }),
        ("GET", "/api/projects") => {
            // Folders the user opened or chatted in, Codex-style: one project per folder.
            let cur = clean_dir(&workdir).to_string_lossy().to_string();
            let sessions = store.list_sessions(500);
            // (chats, last_used_ms); a folder with no chats still appears if it was opened before.
            let mut map: std::collections::BTreeMap<String, (u64, u64)> = std::collections::BTreeMap::new();
            for s in &sessions {
                if !s.workdir.trim().is_empty() {
                    let dir = clean_dir(Path::new(&s.workdir)).to_string_lossy().to_string();
                    let e = map.entry(dir).or_insert((0u64, 0u64));
                    e.0 += 1;
                    e.1 = e.1.max(s.updated_at_ms);
                }
            }
            for d in load_recents(store) {
                map.entry(clean_dir(Path::new(&d)).to_string_lossy().to_string()).or_insert((0u64, 0u64));
            }
            map.entry(cur.clone()).or_insert((0u64, 0u64));
            let mut projects: Vec<Value> = map
                .into_iter()
                .map(|(path, (chats, last_ms))| {
                    let p = PathBuf::from(&path);
                    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.clone());
                    json!({
                        "name": name, "path": path, "chats": chats, "last_used_ms": last_ms,
                        "exists": p.is_dir(), "current": path == cur,
                    })
                })
                .collect();
            projects.sort_by(|a, b| {
                let ac = a["current"] == true;
                let bc = b["current"] == true;
                bc.cmp(&ac)
                    .then(b["last_used_ms"].as_u64().cmp(&a["last_used_ms"].as_u64()))
                    .then(a["path"].as_str().cmp(&b["path"].as_str()))
            });
            json!({ "ok": true, "current": cur, "projects": projects })
        }
        ("POST", "/api/workdir") => {
            let raw = required(body, "path")?;
            let dir = expand_tilde(raw.trim_matches('"'));
            if !dir.is_absolute() || !dir.is_dir() {
                return Err(bad(format!("pasta não encontrada: {}", dir.display())));
            }
            let dir = clean_dir(&dir);
            let path = resolve_manifest_path(state.explicit_manifest.as_deref(), &dir);
            // Loaded before switching, so an invalid sweat.yaml leaves everything as it was.
            let fresh = load_manifest(&path).map_err(bad)?;
            *state.manifest.write().await = fresh;
            *state.manifest_path.write().await = path;
            *state.workdir.write().await = dir.clone();
            save_recent(store, &dir);
            store.emit("workdir.changed", None, json!({ "workdir": dir.to_string_lossy() }));
            json!({ "ok": true, "workdir": dir.to_string_lossy() })
        }
        ("POST", "/api/pick-folder") => json!({ "ok": true, "path": pick_folder(&workdir).await.map_err(bad)? }),

        // ---- Sessions ----
        ("GET", "/api/sessions") => {
            let list: Vec<Value> = store
                .list_sessions(250)
                .iter()
                .map(|s| json!({
                    "id": s.id, "title": s.title, "workdir": s.workdir, "profile": s.profile, "status": s.status,
                    "created_at_ms": s.created_at_ms, "updated_at_ms": s.updated_at_ms, "message_count": s.messages.len(),
                    "tokens": s.total_prompt_tokens + s.total_completion_tokens,
                    "cache_read_tokens": s.total_cache_read_tokens,
                    "cache_saved_usd": s.total_cache_saved_usd,
                    "cost_usd": s.total_cost_usd,
                    "pinned": s.pinned,
                    "needs_attention": matches!(s.status.as_str(), "awaiting_approval" | "budget_paused" | "failed" | "rate_limited")
                }))
                .collect();
            json!({ "ok": true, "sessions": list })
        }
        ("GET", "/api/session") => {
            json!({ "ok": true, "session": store.load_session(&q("id")).map_err(|e| (404, e))? })
        }
        ("POST", "/api/sessions/new") => {
            let title = opt_text(body, "title").unwrap_or_else(|| "Nova conversa".into());
            let profile = opt_text(body, "profile").unwrap_or_else(|| "default-coder".into());
            let rec = new_session(&workdir, &title, &profile);
            store.save_session(&rec).map_err(bad)?;
            json!({ "ok": true, "session": rec })
        }
        ("POST", "/api/sessions/rename" | "/api/sessions/compact" | "/api/sessions/delete" | "/api/sessions/pin") => {
            let id = required(body, "session_id")?;
            // Holding the session's run slot keeps a turn from overwriting this change.
            let (slot, _) = state.manager.start("edit", None, Some(id.clone()), "").map_err(|e| (409, e))?;
            let res = edit_session(store, &req.path, &id, body);
            state.manager.finish(&slot);
            res?
        }
        ("POST", "/api/sessions/rewind") => {
            let id = required(body, "session_id")?;
            let msg_id = required(body, "message_id")?;
            let restore_files = body["restore_files"].as_bool().unwrap_or(true);
            let (slot, _) = state.manager.start("edit", None, Some(id.clone()), "").map_err(|e| (409, e))?;
            let res = rewind_session(store, &workdir, &id, &msg_id, restore_files);
            state.manager.finish(&slot);
            res?
        }
        ("POST", "/api/sessions/fork") => {
            let id = required(body, "session_id")?;
            let msg_id = opt_text(body, "message_id");
            fork_session(store, &id, msg_id.as_deref())?
        }
        ("POST", "/api/attachments/upload") => upload_attachment(store, &workdir, body)?,

        // ---- Runs ----
        ("POST", "/api/run") => respond(body, start_chat(state, body).await?).await?,
        ("POST", "/api/run/cancel") => {
            let found = match (opt_text(body, "run_id"), opt_text(body, "session_id")) {
                (Some(r), _) => state.manager.cancel(&r),
                (None, Some(s)) => state.manager.cancel_session(&s),
                _ => return Err(bad("informe run_id ou session_id")),
            };
            json!({ "ok": found, "cancelled": found })
        }
        ("POST", "/api/run/approve") => {
            let decision = match text(body, "decision") {
                "once" => Decision::AllowOnce,
                "always" => Decision::AllowAlways,
                "deny" => Decision::Deny,
                _ => return Err(bad("decision deve ser once, always ou deny")),
            };
            state
                .manager
                .decide(&required(body, "approval_id")?, decision, opt_text(body, "pattern"))
                .map_err(|e| (409, e))?;
            json!({ "ok": true })
        }
        ("POST", "/api/approval/request") => {
            // Long-poll used by the `sweat-image` MCP server (spawned by CLI agents) so image
            // generation asks the user in the Studio: allow once, always, or deny.
            let action = opt_text(body, "action").unwrap_or_else(|| "generate_image".into());
            let resource = required(body, "resource")?;
            let detail = opt_text(body, "detail").unwrap_or_default();
            let (approval_id, run_id, rx) = state.manager.ask_external(&state.store, &action, &resource, &detail);
            let answer = match tokio::time::timeout(Duration::from_secs(600), rx).await {
                Ok(Ok((decision, pattern))) => (decision, pattern),
                _ => (Decision::Deny, None),
            };
            state.manager.finish(&run_id);
            state.store.emit(
                "run.approval_resolved",
                None,
                json!({
                    "approval_id": approval_id,
                    "decision": match answer.0 {
                        Decision::AllowOnce => "once",
                        Decision::AllowAlways => "always",
                        Decision::Deny => "deny",
                    }
                }),
            );
            let (decision, pattern) = answer;
            if decision == Decision::AllowAlways {
                let pattern = pattern.filter(|p| !p.trim().is_empty()).unwrap_or_else(|| resource.clone());
                state.store.add_approval(&action, &pattern, "allow").map_err(bad)?;
            }
            json!({
                "ok": true,
                "decision": match decision {
                    Decision::AllowOnce => "once",
                    Decision::AllowAlways => "always",
                    Decision::Deny => "deny",
                }
            })
        }
        ("GET", "/api/runs") => json!({ "ok": true, "runs": state.manager.list() }),

        // ---- CLIs & workers ----
        ("GET", "/api/detect-clis") => {
            let found = detect_all().await;
            let missing: Vec<Value> = known_ids()
                .into_iter()
                .filter(|(id, _)| !found.iter().any(|f| f.id == *id))
                .map(|(id, label)| json!({ "id": id, "label": label }))
                .collect();
            let clis: Vec<Value> = found
                .iter()
                .map(|f| {
                    let mut v = serde_json::to_value(f).unwrap_or_default();
                    // Matches by launcher too, so a worker the user renamed still counts as active.
                    let worker = manifest.workers.iter().find(|(id, w)| {
                        worker_for(&f.id).is_some_and(|(wid, _)| wid == **id)
                            || w.preset.as_deref() == Some(&f.id)
                    });
                    v["worker_id"] = json!(worker.map(|(id, _)| id));
                    v["active"] = json!(worker.is_some_and(|(_, w)| w.enabled));
                    v["in_chain"] = json!(worker.is_some_and(|(id, _)| manifest.routing.default_chain.contains(id)));
                    v
                })
                .collect();
            json!({ "ok": true, "clis": clis, "missing": missing })
        }
        ("POST", "/api/detect-clis/activate") => activate_cli(state, &required(body, "id")?).await?,
        ("GET", "/api/presets") => json!({ "ok": true, "presets": PRESETS.iter().map(|p| json!({
            "id": p.id, "label": p.label, "command": p.command, "worker_id": p.worker_id, "role": p.role,
            "context_window": p.context_window, "verified": p.verified, "note": p.note,
            "supports_model": !p.model_args.is_empty(), "supports_provider": !p.provider_args.is_empty(),
            "supports_readonly": !p.readonly_args.is_empty()
        })).collect::<Vec<_>>() }),
        ("POST", "/api/workers/test") => test_worker(state, manifest, body).await?,
        ("POST", "/api/probe") => probe(state, &manifest, body).await?,
        ("GET", "/api/models") => json!({
            "ok": true,
            "routers": store.load_probed_routers(),
            "local": manifest.workers.iter().filter(|(_, w)| w.worker_type == "local").map(|(id, w)| json!({
                "worker": id, "router": w.router, "model": w.model, "enabled": w.enabled
            })).collect::<Vec<_>>(),
        }),
        ("GET", "/api/local-llms") => json!({ "ok": true, "servers": detect_local_llms().await }),
        ("POST", "/api/config/local-worker") => add_local_worker(state, body).await?,
        ("POST", "/api/config/model-worker") => add_model_worker(state, body).await?,
        ("GET", "/api/setup") => json!({ "ok": true, "needs_setup": needs_setup(&manifest) }),

        // ---- Persistent Cross-Session Memory, Custom Slash Commands & Session Export (P3) ----
        ("GET", "/api/memory") => {
            let snap = crate::memory::load_memory_snapshot(&workdir);
            json!({ "ok": true, "memory": snap })
        }
        ("POST", "/api/memory") => {
            let scope = opt_text(body, "scope").unwrap_or_else(|| "project".into());
            let mode = opt_text(body, "mode").unwrap_or_else(|| "replace".into());
            let content = body["content"].as_str().unwrap_or("");
            let (path, bytes) = crate::memory::save_memory_scope(&workdir, &scope, content, &mode).map_err(bad)?;
            json!({
                "ok": true,
                "scope": scope,
                "path": path.to_string_lossy(),
                "bytes": bytes,
                "memory": crate::memory::load_memory_snapshot(&workdir),
            })
        }
        ("GET", "/api/commands") => {
            let commands = crate::commands::list_custom_commands(&workdir);
            json!({ "ok": true, "commands": commands })
        }
        ("POST", "/api/commands") => {
            let scope = opt_text(body, "scope").unwrap_or_else(|| "project".into());
            let name = required(body, "name")?;
            let description = opt_text(body, "description").unwrap_or_default();
            let template = body["body"].as_str().unwrap_or("");
            let cmd = crate::commands::save_custom_command(&workdir, &scope, &name, &description, template).map_err(bad)?;
            json!({ "ok": true, "command": cmd, "commands": crate::commands::list_custom_commands(&workdir) })
        }
        ("DELETE", "/api/commands") => {
            let scope = q("scope");
            let name = q("name");
            if name.trim().is_empty() {
                return Err(bad("parâmetro obrigatório: name"));
            }
            let deleted = crate::commands::delete_custom_command(&workdir, &scope, &name).map_err(bad)?;
            json!({ "ok": true, "deleted": deleted, "commands": crate::commands::list_custom_commands(&workdir) })
        }
        ("GET", "/api/session/export") => {
            let id = q("id");
            if id.trim().is_empty() {
                return Err(bad("parâmetro obrigatório: id"));
            }
            let fmt = q("format").to_ascii_lowercase();
            let sess = store.load_session(&id).map_err(|e| (404, e))?;
            if fmt == "json" {
                let pretty = serde_json::to_string_pretty(&sess).unwrap_or_else(|_| "{}".into());
                json!({
                    "ok": true,
                    "format": "json",
                    "filename": format!("{}.json", sess.id),
                    "content": pretty,
                })
            } else {
                let md = crate::commands::export_session_markdown(&sess);
                json!({
                    "ok": true,
                    "format": "md",
                    "filename": format!("{}.md", sess.id),
                    "content": md,
                })
            }
        }
        ("GET", "/api/update/check") => { let info = crate::updater::check().await; json!({ "ok": true, "update": info }) }
        ("POST", "/api/update/apply") => {
            let info = crate::updater::check().await;
            if !info.error.is_empty() {
                return Err((502, info.error));
            }
            let applied = crate::updater::apply(&info).await.map_err(bad)?;
            state.store.emit("update.applied", None, json!({ "version": applied.version, "mode": applied.mode }));
            json!({
                "ok": true,
                "version": applied.version,
                "mode": applied.mode,
                "restart_required": applied.restart_required,
                "message": applied.message
            })
        }
        ("POST", "/api/setup") => run_setup(state, body).await?,

        // ---- Swarm ----
        ("POST", "/api/swarm") => {
            let goal = required(body, "goal")?;
            let merge = body["merge"] == true;
            let tasks: Option<Vec<SwarmSubtask>> = match body.get("subtasks").filter(|v| !v.is_null()) {
                Some(v) => Some(serde_json::from_value(v.clone()).map_err(bad)?),
                None => None,
            };
            let options: crate::swarm::SwarmOptions = serde_json::from_value(serde_json::json!({
                "workers": string_list(&body["workers"]),
                "count": body["count"].as_u64().map(|n| n as usize),
                "max_parallel": body["max_parallel"].as_u64().map(|n| n as usize),
                "orchestrator": opt_text(body, "orchestrator"),
            }))
            .unwrap_or_default();
            let ctx = state.start("swarm", body, None, &goal)?;
            let run = launch(&ctx, "swarm", {
                let ctx = ctx.clone();
                async move {
                    let res = run_universal_swarm(&ctx, &manifest, &workdir, &goal, tasks, merge, &options).await?;
                    save_run(ctx.store.root(), &res)?;
                    serde_json::to_value(res).map_err(|e| e.to_string())
                }
            });
            respond(body, run).await?
        }
        ("GET", "/api/swarms") => json!({ "ok": true, "swarms": list_runs(store.root(), 30) }),
        ("POST", "/api/swarm/merge" | "/api/swarm/discard") => {
            let id = required(body, "swarm_id")?;
            let mut run = list_runs(store.root(), usize::MAX)
                .into_iter()
                .find(|r| r.swarm_id == id)
                .ok_or((404, "swarm não encontrado".to_string()))?;
            if run.discarded {
                return Err((409, "este swarm já foi descartado".into()));
            }
            let run = tokio::task::spawn_blocking({
                let merge = req.path.ends_with("merge");
                let only = body.get("task_id").and_then(Value::as_str).map(str::to_string);
                let gate = manifest.swarm.merge_gate_command.clone();
                move || {
                    if merge {
                        merge_swarm_with_gate(&mut run, only.as_deref(), gate.as_deref())
                    } else {
                        discard_swarm(&mut run)
                    }
                    run
                }
            })
            .await
            .map_err(bad)?;
            save_run(store.root(), &run).map_err(bad)?;
            json!({ "ok": true, "swarm": run })
        }

        // ---- Instruction Forge ----
        ("GET", "/api/profiles") => json!({ "ok": true, "profiles": list_all_profiles() }),
        ("POST", "/api/forge/generate") => {
            let forge = forge_request(body);
            let mut ctx = state.start("forge", body, None, &forge.goal)?;
            ctx.read_only = true;
            let draft = match state.scratch() {
                Ok(dir) => generate_draft(&ctx, &manifest, &dir, opt_text(body, "worker").as_deref(), &forge).await.map_err(bad),
                Err(e) => Err(e),
            };
            state.manager.finish(&ctx.run_id);
            json!({ "ok": true, "draft": draft? })
        }
        ("POST", "/api/forge") => {
            let forge = forge_request(body);
            if body["overwrite"] != true && custom_profile_path(&forge.id).exists() {
                return Err((409, format!("já existe um perfil '{}'", forge.id)));
            }
            let profile = forge_profile(&forge, opt_text(body, "system_prompt")).map_err(bad)?;
            json!({
                "ok": true, "registry_entry": export_registry_entry(&profile, "shorastes/sweat-registry"), "profile": profile
            })
        }
        ("DELETE", "/api/forge") => {
            delete_profile(&q("id")).map_err(bad)?;
            json!({ "ok": true })
        }
        ("GET", "/api/registry") => {
            let items = registry_items();
            json!({ "ok": true, "total": items.len(), "items": search_registry(&items, &q("q"), &q("kind"), 40) })
        }
        ("GET", "/api/hub") => json!({ "ok": true, "items": hub_items(&manifest) }),
        ("GET", "/api/hub/content") => {
            let kind = q("kind");
            let id = q("id");
            let content = match kind.as_str() {
                "skill" => manifest
                    .skills
                    .iter()
                    .find(|i| i.id == id)
                    .map(crate::context::read_hub_item_markdown)
                    .ok_or_else(|| (404, format!("skill '{}' não encontrada", id)))?,
                "instruction" => manifest
                    .instructions
                    .iter()
                    .find(|i| i.id == id)
                    .map(crate::context::read_hub_item_markdown)
                    .ok_or_else(|| (404, format!("instrução '{}' não encontrada", id)))?,
                "mcp" => {
                    let s = manifest
                        .mcp_servers
                        .iter()
                        .find(|s| s.id == id)
                        .ok_or_else(|| (404, format!("MCP '{}' não encontrado", id)))?;
                    serde_json::to_string_pretty(&json!({
                        "id": s.id,
                        "enabled": s.enabled,
                        "command": s.command,
                        "args": s.args,
                        "url": s.url,
                        "env_keys": s.env.keys().collect::<Vec<_>>(),
                        "targets": s.targets,
                        "description": s.description,
                    }))
                    .unwrap_or_default()
                }
                _ => return Err(bad("kind inválido")),
            };
            json!({ "ok": true, "kind": kind, "id": id, "content": content })
        }
        ("POST", "/api/hub/toggle") => {
            let (kind, id, enabled) = (required(body, "kind")?, required(body, "id")?, body["enabled"] == true);
            let path = state.owner_of(|m| hub_flag(&mut m.clone(), &kind, &id).is_some()).await;
            state
                .edit(&path, |own, _| {
                    *hub_flag(own, &kind, &id).ok_or("item não encontrado")? = enabled;
                    Ok(())
                })
                .await?;
            json!({ "ok": true })
        }
        ("POST", "/api/hub/toggle-all") => {
            let kind = opt_text(body, "kind").unwrap_or_else(|| "skill".into());
            if !matches!(kind.as_str(), "skill" | "instruction" | "mcp" | "all") {
                return Err(bad("kind deve ser skill, instruction, mcp ou all"));
            }
            let enabled = body["enabled"] == true;
            let mut paths = vec![global_manifest_path()];
            let cur_path = state.manifest_path.read().await.clone();
            if cur_path != global_manifest_path() && cur_path.exists() {
                paths.push(cur_path);
            }
            let mut updated = 0usize;
            for path in paths {
                state
                    .edit(&path, |own, _| {
                        if matches!(kind.as_str(), "skill" | "all") {
                            for s in &mut own.skills {
                                if s.enabled != enabled {
                                    s.enabled = enabled;
                                    updated += 1;
                                }
                            }
                        }
                        if matches!(kind.as_str(), "instruction" | "all") {
                            for i in &mut own.instructions {
                                if i.enabled != enabled {
                                    i.enabled = enabled;
                                    updated += 1;
                                }
                            }
                        }
                        if matches!(kind.as_str(), "mcp" | "all") {
                            for m in &mut own.mcp_servers {
                                if m.enabled != enabled {
                                    m.enabled = enabled;
                                    updated += 1;
                                }
                            }
                        }
                        Ok(())
                    })
                    .await?;
            }
            json!({ "ok": true, "kind": kind, "enabled": enabled, "updated": updated })
        }

        // ---- Images ----
        ("GET", "/api/images") => json!({ "ok": true, "images": store.list_images(200) }),
        ("POST", "/api/image") => generate_image(state, &manifest, &workdir, body).await?,
        ("GET", "/api/mcp-image") => json!({ "ok": true, "targets": mcp_targets().map_err(bad)? }),
        ("POST", "/api/mcp-image/install") => {
            let msg = mcp_configure(&required(body, "target")?, body["remove"] != true).await.map_err(bad)?;
            json!({ "ok": true, "message": msg, "targets": mcp_targets().map_err(bad)? })
        }

        // ---- Telemetry, snapshots, approvals ----
        ("GET", "/api/telemetry") => json!({ "ok": true, "telemetry": store.list_telemetry(200) }),
        ("POST", "/api/snapshot") => {
            let info = tokio::task::spawn_blocking(move || capture_snapshot(&workdir)).await.map_err(bad)?.map_err(bad)?;
            json!({ "ok": true, "snapshot": info })
        }
        ("POST", "/api/rollback") => {
            let (tree, paths) = (required(body, "tree_id")?, string_list(&body["paths"]));
            let restored = tokio::task::spawn_blocking(move || rollback_snapshot(&workdir, &tree, &paths))
                .await
                .map_err(bad)?
                .map_err(bad)?;
            json!({ "ok": true, "restored": restored })
        }
        ("GET", "/api/approvals") => json!({ "ok": true, "approvals": store.load_approvals() }),
        ("POST", "/api/approvals") => {
            let effect = opt_text(body, "effect").unwrap_or_else(|| "allow".into());
            if !matches!(effect.as_str(), "allow" | "deny") {
                return Err(bad("effect deve ser allow ou deny"));
            }
            let resource = opt_text(body, "resource").unwrap_or_else(|| "*".into());
            store.add_approval(&required(body, "action")?, &resource, &effect).map_err(bad)?;
            json!({ "ok": true, "approvals": store.load_approvals() })
        }
        ("DELETE", "/api/approvals") => {
            store.remove_approval(&q("action"), &q("resource")).map_err(bad)?;
            json!({ "ok": true, "approvals": store.load_approvals() })
        }
        _ => return Ok(None),
    };
    Ok(Some(out))
}

async fn status(state: &ServerState, manifest: &HarnessManifest, workdir: &Path) -> Value {
    let path = state.manifest_path.read().await.clone();
    let mut m = serde_json::to_value(manifest).unwrap_or_default();
    if let Some(obj) = m.as_object_mut() {
        // Hundreds of hub items and their env values belong to /api/hub, not to a polled endpoint.
        for k in ["skills", "instructions", "mcp_servers"] {
            obj.remove(k);
        }
    }
    let mask_key = |v: &mut Value| {
        if let Some(k) = v["api_key_env"].as_str().filter(|k| secrets::looks_like_raw_key(k)) {
            let masked = secrets::mask(k);
            v["api_key_env"] = json!(masked);
            v["raw_key"] = json!(true);
        }
    };
    for section in ["routers", "workers", "image_workers"] {
        if let Some(items) = m[section].as_object_mut() {
            items.values_mut().filter(|v| v.is_object()).for_each(mask_key);
        }
    }
    let now = now_epoch_ms();
    let day_ms = 86_400_000u64;
    let sessions_all = state.store.list_sessions(500);
    let swarms_all = list_runs(state.store.root(), 100);
    let mut total_usd = 0.0f64;
    let mut today_usd = 0.0f64;
    let mut total_cache_read_tokens = 0u64;
    let mut total_cache_saved_usd = 0.0f64;
    for s in &sessions_all {
        total_usd += s.total_cost_usd;
        total_cache_read_tokens += s.total_cache_read_tokens;
        total_cache_saved_usd += s.total_cache_saved_usd;
        if now.saturating_sub(s.updated_at_ms) < day_ms {
            today_usd += s.total_cost_usd;
        }
    }
    for sw in &swarms_all {
        total_usd += sw.total_cost_usd;
        if sw.created_at_ms > 0 && now.saturating_sub(sw.created_at_ms) < day_ms {
            today_usd += sw.total_cost_usd;
        }
    }
    json!({
        "ok": true,
        "version": VERSION,
        "program": "sweat-harness",
        "bind_url": state.bind_url,
        "project_name": workdir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "workspace".into()),
        "workdir": workdir.to_string_lossy(),
        "manifest_path": path.to_string_lossy(),
        "manifest_scope": if path == global_manifest_path() { "global" } else { "project" },
        "manifest": m,
        "raw_keys": secrets::raw_key_locations(manifest),
        "probed_routers": state.store.load_probed_routers(),
        "hub": {
            "skills": manifest.skills.iter().filter(|s| s.enabled).count(),
            "instructions": manifest.instructions.iter().filter(|s| s.enabled).count(),
            "mcp_servers": manifest.mcp_servers.iter().filter(|s| s.enabled).count()
        },
        "api_spend": {
            "total_usd": total_usd,
            "today_usd": today_usd,
            "cache_read_tokens": total_cache_read_tokens,
            "cache_saved_usd": total_cache_saved_usd,
            "max_session_usd": manifest.routing.max_session_usd
        },
        "runs": state.manager.list(),
        "needs_setup": needs_setup(manifest),
        "vault_path": secrets::vault_path().to_string_lossy(),
        "vault": secrets::state_summary()
    })
}

fn edit_session(store: &HarnessStore, path: &str, id: &str, body: &Value) -> Outcome {
    if path.ends_with("delete") {
        store.delete_session(id).map_err(bad)?;
        return Ok(json!({ "ok": true }));
    }
    let mut sess = store.load_session(id).map_err(|e| (404, e))?;
    let before = sess.messages.len();
    if path.ends_with("rename") {
        sess.title = required(body, "title")?.chars().take(120).collect();
    } else if path.ends_with("pin") {
        sess.pinned = body["pinned"].as_bool().unwrap_or(!sess.pinned);
    } else {
        sess.messages = compact_messages(&sess.messages, DEFAULT_CONTEXT_WINDOW / 4);
        sess.updated_at_ms = now_epoch_ms();
    }
    store.save_session(&sess).map_err(bad)?;
    Ok(json!({ "ok": true, "before": before, "after": sess.messages.len(), "session": sess }))
}

/// Rewinds a conversation to right before `message_id`, optionally restoring its Shadow-Git
/// workspace snapshot so both chat history and files return to that exact checkpoint.
fn rewind_session(
    store: &HarnessStore,
    workdir: &Path,
    id: &str,
    msg_id: &str,
    restore_files: bool,
) -> Outcome {
    let mut sess = store.load_session(id).map_err(|e| (404, e))?;
    let pos = sess
        .messages
        .iter()
        .position(|m| m.id == msg_id)
        .ok_or_else(|| (404, format!("mensagem '{}' não encontrada", msg_id)))?;
    let target = sess.messages[pos].clone();
    let mut restored_files: Vec<String> = Vec::new();
    if restore_files {
        if let Some(ref tree_id) = target.snapshot {
            let target_dir = if sess.workdir.trim().is_empty() {
                workdir.to_path_buf()
            } else {
                let p = PathBuf::from(&sess.workdir);
                if p.exists() { p } else { workdir.to_path_buf() }
            };
            restored_files = rollback_snapshot(&target_dir, tree_id, &[]).map_err(bad)?;
        }
    }
    sess.messages.truncate(pos);
    sess.status = "idle".into();
    sess.updated_at_ms = now_epoch_ms();
    store.save_session(&sess).map_err(bad)?;
    Ok(json!({
        "ok": true,
        "prompt": if target.role == "user" { target.content } else { String::new() },
        "images": if target.role == "user" { target.images } else { vec![] },
        "restored_files": restored_files,
        "session": sess
    }))
}

/// Forks an existing session (up to `message_id` inclusive, or full session if None) into a fresh
/// independent conversation, leaving the original untouched.
fn fork_session(store: &HarnessStore, id: &str, msg_id: Option<&str>) -> Outcome {
    let orig = store.load_session(id).map_err(|e| (404, e))?;
    let end = match msg_id {
        Some(mid) => {
            let pos = orig
                .messages
                .iter()
                .position(|m| m.id == mid)
                .ok_or_else(|| (404, format!("mensagem '{}' não encontrada", mid)))?;
            pos + 1
        }
        None => orig.messages.len(),
    };
    let mut forked = orig.clone();
    forked.id = new_id("sess");
    forked.title = format!("⑂ {}", orig.title.trim_start_matches("⑂ ")).chars().take(120).collect();
    forked.messages = orig.messages[..end].to_vec();
    forked.inbox.clear();
    forked.status = "idle".into();
    forked.pinned = false;
    let now = now_epoch_ms();
    forked.created_at_ms = now;
    forked.updated_at_ms = now;
    store.save_session(&forked).map_err(bad)?;
    Ok(json!({ "ok": true, "session": forked }))
}

/// Saves a pasted or dropped screenshot/image into `<workdir>/.sweat-attachments/` (or fallback
/// `~/.sweat/harness/attachments/`) so both Vision API workers and CLI workers can inspect it.
fn upload_attachment(store: &HarnessStore, workdir: &Path, body: &Value) -> Outcome {
    let raw_b64 = required(body, "data_base64")?;
    let b64_body = raw_b64
        .split_once(";base64,")
        .map(|(_, data)| data)
        .unwrap_or(&raw_b64)
        .trim();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64_body)
        .map_err(|e| bad(format!("base64 inválido: {}", e)))?;
    if bytes.is_empty() || bytes.len() > 10 * 1024 * 1024 {
        return Err(bad("imagem deve ter entre 1 byte e 10 MB"));
    }
    let (ext, mime) = sniff_image(&bytes)
        .ok_or_else(|| bad("arquivo não é uma imagem PNG, JPEG, WebP ou GIF válida"))?;
    let base_name = opt_text(body, "filename").unwrap_or_else(|| format!("paste.{}", ext));
    let safe_stem: String = Path::new(&base_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(40)
        .collect();
    let safe_stem = if safe_stem.is_empty() { "image".to_string() } else { safe_stem };
    let file_name = format!("{}_{}.{}", new_id("att"), safe_stem, ext);
    let primary_dir = workdir.join(".sweat-attachments");
    let target_dir = if fs::create_dir_all(&primary_dir).is_ok() {
        primary_dir
    } else {
        let fallback = store.root().join("attachments");
        fs::create_dir_all(&fallback).map_err(bad)?;
        fallback
    };
    let dest = target_dir.join(&file_name);
    atomic_write(&dest, &bytes).map_err(bad)?;
    Ok(json!({
        "ok": true,
        "path": dest.to_string_lossy(),
        "name": file_name,
        "bytes": bytes.len(),
        "mime": mime
    }))
}

async fn activate_cli(state: &ServerState, cli_id: &str) -> Outcome {
    let (id, worker) = worker_for(cli_id).ok_or_else(|| bad(format!("CLI '{}' desconhecido", cli_id)))?;
    let path = state.owner_of(|m| m.workers.contains_key(&id)).await;
    let ollama = cli_id == "ollama";
    state
        .edit(&path, |own, merged| {
            if ollama {
                ensure_ollama_router(own);
            }
            own.workers.entry(id.clone()).or_insert(worker).enabled = true;
            append_to_chain(own, merged, &id);
            Ok(())
        })
        .await?;
    if ollama {
        // A local worker is useless without a model, so pick the first one already downloaded.
        let router = state.manifest.read().await.routers.get("ollama-local").cloned().unwrap_or_default();
        let model = probe_router(&state.store, "ollama-local", &router).await.models.into_iter().next();
        state
            .edit(&path, |own, _| {
                if let Some(w) = own.workers.get_mut(&id).filter(|w| w.model.is_none()) {
                    w.model = model;
                }
                Ok(())
            })
            .await?;
    }
    Ok(json!({ "ok": true, "worker_id": id }))
}

/// A project that still inherits the chain gets its own copy, or it would shrink to one worker.
fn append_to_chain(own: &mut HarnessManifest, merged: &HarnessManifest, id: &str) {
    if own.routing.default_chain.is_empty() && !own.routing.configured {
        own.routing.default_chain = merged.routing.default_chain.clone();
    }
    if !own.routing.default_chain.iter().any(|w| w == id) {
        own.routing.default_chain.push(id.to_string());
    }
}

/// One tiny real request in read-only mode, inside an empty folder.
async fn test_worker(state: &ServerState, mut manifest: HarnessManifest, body: &Value) -> Outcome {
    let id = required(body, "id")?;
    let worker = manifest.workers.get_mut(&id).ok_or_else(|| (404, format!("worker '{}' não existe", id)))?;
    worker.enabled = true;
    manifest.routing.failover.max_retries = 0;
    let scratch = state.scratch()?;
    let mut ctx = state.start("test", body, None, &id)?;
    ctx.read_only = true;
    ctx.turbo = false;
    ctx.approver = Approver::None;
    let started = Instant::now();
    let messages = [json!({ "role": "user", "content": opt_text(body, "prompt").unwrap_or_else(|| "Responda apenas com a palavra: OK".into()) })];
    let request = ChainRequest {
        system_prompt: "",
        messages: &messages,
        tools: &[],
        explicit_worker: Some(&id),
        smart_route: false,
        handoffs: false,
    };
    let run = execute_chain_with_failover(&ctx, &manifest, &scratch, &request);
    tokio::pin!(run);
    let out = tokio::select! {
        r = &mut run => r,
        _ = tokio::time::sleep(Duration::from_secs(180)) => {
            // Cancelling (rather than dropping) lets the bridge take down the whole process tree.
            ctx.cancel.cancel();
            let mut r = run.await;
            r.last_error = "sem resposta em 180 s".into();
            r
        }
    };
    state.manager.finish(&ctx.run_id);
    Ok(json!({
        "ok": out.succeeded, "worker_id": id, "output": out.output, "error": out.last_error,
        "rate_limited": out.saw_rate_limit, "elapsed_ms": started.elapsed().as_millis() as u64,
        "prompt_tokens": out.prompt_tokens, "completion_tokens": out.completion_tokens
    }))
}

/// A fresh install has no routing decision yet: that is when the Setup wizard opens.
fn needs_setup(m: &HarnessManifest) -> bool {
    !m.routing.configured
}

/// Adds (or updates) a `local` worker on a router that points at a running local LLM server.
/// The model is required: a local worker without a model cannot answer anything.
async fn add_local_worker(state: &ServerState, body: &Value) -> Outcome {
    let kind = required(body, "kind")?;
    let base_url = required(body, "base_url")?;
    let model = required(body, "model")?;
    let router_id = opt_text(body, "router").unwrap_or_else(|| format!("local-{}", kind));
    let worker_id = opt_text(body, "id").unwrap_or_else(|| format!("local-{}", kind));
    valid_id(&router_id)?;
    valid_id(&worker_id)?;
    clean_url(&base_url)?;
    let router = RouterConfig {
        base_url,
        auto_discover_models: true,
        ..Default::default()
    };
    let worker = WorkerConfig {
        worker_type: "local".into(),
        enabled: true,
        router: Some(router_id.clone()),
        model: Some(model.clone()),
        role: Some("mechanical".into()),
        context_window: Some(32_768),
        ..Default::default()
    };
    let path = state.owner_of(|m| m.workers.contains_key(&worker_id)).await;
    state
        .edit(&path, |own, merged| {
            own.routers.entry(router_id.clone()).or_insert(router);
            own.workers.insert(worker_id.clone(), worker);
            append_to_chain(own, merged, &worker_id);
            Ok(())
        })
        .await?;
    Ok(json!({ "ok": true, "worker_id": worker_id, "router": router_id, "model": model }))
}

/// Adds (or reuses) an `api` worker for one model of a router the user already has. Used by the
/// composer model picker and by the failover editor's "modelo via API key" option.
async fn add_model_worker(state: &ServerState, body: &Value) -> Outcome {
    let router_id = required(body, "router")?;
    let model = required(body, "model")?;
    let manifest = state.manifest.read().await.clone();
    let router = manifest
        .routers
        .get(&router_id)
        .ok_or_else(|| (404, format!("router '{}' não existe", router_id)))?;
    let slug: String = model
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let id = format!("api-{}-{}", router_id, &slug[..slug.len().min(40)]);
    // An existing worker that already targets this exact router+model is reused as is.
    if let Some((wid, _)) = manifest
        .workers
        .iter()
        .find(|(_, w)| w.worker_type == "api" && w.router.as_deref() == Some(router_id.as_str()) && w.model.as_deref() == Some(model.as_str()))
    {
        let path = state.owner_of(|m| m.workers.contains_key(wid)).await;
        let wid = wid.clone();
        state
            .edit(&path, |own, merged| {
                append_to_chain(own, merged, &wid);
                Ok(())
            })
            .await?;
        return Ok(json!({ "ok": true, "worker_id": wid, "router": router_id, "model": model, "created": false }));
    }
    let worker = WorkerConfig {
        worker_type: "api".into(),
        enabled: true,
        router: Some(router_id.clone()),
        model: Some(model.clone()),
        context_window: Some(128_000),
        ..Default::default()
    };
    let _ = router;
    let path = state.owner_of(|m| m.workers.contains_key(&id)).await;
    state
        .edit(&path, |own, merged| {
            own.workers.insert(id.clone(), worker);
            append_to_chain(own, merged, &id);
            Ok(())
        })
        .await?;
    Ok(json!({ "ok": true, "worker_id": id, "router": router_id, "model": model, "created": true }))
}

/// Applies the whole first-run wizard in one manifest edit: which agents to connect, the failover
/// order, the default profile and the Ask/Turbo mode. Keys go through `/api/secrets` beforehand.
/// When `skip: true`, marks `routing.configured = true` without overwriting existing workers/chain.
async fn run_setup(state: &ServerState, body: &Value) -> Outcome {
    let skip = body["skip"].as_bool().unwrap_or(false);
    let chain: Vec<String> = string_list(&body["chain"]);
    let profile = opt_text(body, "profile");
    let mode = opt_text(body, "mode");
    let lead = opt_text(body, "lead_worker");
    let path = state.manifest_path.read().await.clone();
    let final_chain = if skip {
        let mut kept = Vec::new();
        state
            .edit(&path, |own, merged| {
                own.routing.configured = true;
                if let Some(p) = profile.clone() {
                    if own.routing.default_profile.is_none() {
                        own.routing.default_profile = Some(p);
                    }
                }
                if let Some(m) = mode.clone() {
                    if own.routing.default_mode.is_none() {
                        own.routing.default_mode = Some(m);
                    }
                }
                kept = if own.routing.default_chain.is_empty() {
                    merged.routing.default_chain.clone()
                } else {
                    own.routing.default_chain.clone()
                };
                Ok(())
            })
            .await?;
        kept
    } else {
        state
            .edit(&path, |own, merged| {
                // Enable exactly what the wizard picked; a CLI that was detected but not chosen stays off.
                for (id, w) in own.workers.iter_mut() {
                    if w.worker_type == "cli-bridge" {
                        w.enabled = chain.iter().any(|c| c == id);
                    }
                }
                for id in &chain {
                    if let Some(w) = own.workers.get_mut(id) {
                        w.enabled = true;
                    }
                }
                own.routing.default_chain = chain.clone();
                own.routing.configured = true;
                if let Some(p) = profile.clone() {
                    own.routing.default_profile = Some(p);
                }
                if let Some(m) = mode.clone() {
                    own.routing.default_mode = Some(m);
                }
                if let Some(l) = lead.clone() {
                    own.routing.lead_worker = Some(l);
                }
                if own.swarm.orchestrator.is_empty() {
                    own.swarm.orchestrator = chain
                        .iter()
                        .find(|id| merged.workers.get(*id).is_some_and(|w| w.worker_type == "cli-bridge"))
                        .cloned()
                        .or_else(|| chain.first().cloned())
                        .unwrap_or_default();
                }
                if own.swarm.workers.is_empty() {
                    own.swarm.workers = chain.iter().take(3).cloned().collect();
                }
                Ok(())
            })
            .await?;
        chain
    };
    Ok(json!({ "ok": true, "chain": final_chain, "needs_setup": false, "skipped": skip }))
}

async fn probe(state: &ServerState, manifest: &HarnessManifest, body: &Value) -> Outcome {
    let id = opt_text(body, "router_id");
    let targets: BTreeMap<String, RouterConfig> = if let Some(base_url) = opt_text(body, "base_url") {
        let router = RouterConfig {
            base_url,
            api_key_env: text(body, "api_key_env").into(),
            auto_discover_models: true,
            ..Default::default()
        };
        BTreeMap::from([(id.unwrap_or_else(|| "adhoc-router".into()), router)])
    } else if let Some(id) = id {
        let r = manifest.routers.get(&id).ok_or_else(|| (404, format!("router '{}' não existe", id)))?;
        BTreeMap::from([(id, r.clone())])
    } else {
        manifest.routers.clone()
    };
    let jobs: Vec<_> = targets
        .into_iter()
        .map(|(id, r)| {
            let store = state.store.clone();
            tokio::spawn(async move { probe_router(&store, &id, &r).await })
        })
        .collect();
    let mut results = Vec::new();
    for j in jobs {
        results.push(j.await.map_err(bad)?);
    }
    Ok(json!({ "ok": true, "results": results }))
}

fn forge_request(body: &Value) -> ForgeRequest {
    ForgeRequest {
        id: text(body, "id").into(),
        area: opt_text(body, "area").unwrap_or_else(|| "General".into()),
        goal: text(body, "goal").into(),
        recommended_skills: string_list(&body["recommended_skills"]),
        recommended_mcps: string_list(&body["recommended_mcps"]),
    }
}

fn hub_items(m: &HarnessManifest) -> Vec<Value> {
    let refs = |kind: &'static str, list: &[crate::config::HubItemRef]| {
        list.iter()
            .map(|i| {
                let has_content = !crate::context::read_hub_item_markdown(i).trim().is_empty();
                json!({
                    "kind": kind, "id": i.id, "enabled": i.enabled, "description": i.description,
                    "source": i.source, "tags": i.tags, "targets": i.targets,
                    "applies_to_harness": crate::context::targets_harness(&i.targets),
                    "has_content": has_content
                })
            })
            .collect::<Vec<_>>()
    };
    let mut out = refs("skill", &m.skills);
    out.extend(refs("instruction", &m.instructions));
    // Env values may hold tokens; only their names are useful here.
    out.extend(m.mcp_servers.iter().map(|s| json!({
        "kind": "mcp", "id": s.id, "enabled": s.enabled, "command": s.command, "url": s.url,
        "description": s.description, "targets": s.targets,
        "applies_to_harness": crate::context::targets_harness(&s.targets),
        "env": s.env.keys().collect::<Vec<_>>()
    })));
    out
}

fn hub_flag<'a>(m: &'a mut HarnessManifest, kind: &str, id: &str) -> Option<&'a mut bool> {
    match kind {
        "skill" => m.skills.iter_mut().find(|i| i.id == id).map(|i| &mut i.enabled),
        "instruction" => m.instructions.iter_mut().find(|i| i.id == id).map(|i| &mut i.enabled),
        "mcp" => m.mcp_servers.iter_mut().find(|i| i.id == id).map(|i| &mut i.enabled),
        _ => None,
    }
}

async fn generate_image(state: &ServerState, manifest: &HarnessManifest, workdir: &Path, body: &Value) -> Outcome {
    let image_req = ImageGenerateRequest {
        prompt: required(body, "prompt")?,
        aspect_ratio: opt_text(body, "aspect_ratio").unwrap_or_else(|| "1:1".into()),
        output_path: opt_text(body, "output_path"),
        worker: opt_text(body, "worker"),
    };
    // `/image` in the chat is part of the conversation; the gallery form is not.
    let session = match (opt_text(body, "session_id"), body["chat"] == true) {
        (Some(id), _) => Some(state.store.load_session(&id).map_err(|e| (404, e))?),
        (None, true) => Some(new_session(workdir, &image_req.prompt.chars().take(64).collect::<String>(), "default-coder")),
        _ => None,
    };
    let mut ctx = state.start("image", body, session.as_ref().map(|s| s.id.clone()), &image_req.prompt)?;
    // The user asked for this image directly (gallery or `/image` in chat): no approval card.
    ctx.user_asked_image = true;
    let result = generate_image_from_manifest(&ctx, manifest, workdir, &image_req).await;
    let mut saved = Ok(());
    let session_id = session.as_ref().map(|s| s.id.clone());
    if let Some(mut s) = session {
        let (content, images) = match &result {
            Ok(rec) => (format!("Imagem gerada com {}.", if rec.model.is_empty() { &rec.provider } else { &rec.model }), vec![rec.output_path.clone()]),
            Err(e) => (format!("**Falha ao gerar a imagem:** {}", e), vec![]),
        };
        for (role, content, images) in [("user", format!("/image {}", image_req.prompt), vec![]), ("assistant", content, images)] {
            s.messages.push(SessionMessage {
                id: new_id("msg"),
                role: role.into(),
                tokens_est: estimate_tokens(&content),
                content,
                images,
                created_at_ms: now_epoch_ms(),
                ..Default::default()
            });
        }
        s.updated_at_ms = now_epoch_ms();
        saved = state.store.save_session(&s);
    }
    state.manager.finish(&ctx.run_id);
    ctx.emit("run.completed", json!({ "kind": "image", "ok": result.is_ok() }));
    saved.map_err(bad)?;
    match result {
        Ok(rec) => Ok(json!({ "ok": true, "image": rec, "session_id": session_id })),
        Err(e) => Ok(json!({ "ok": false, "error": e, "session_id": session_id })),
    }
}

// ---- Configuration API ----

fn valid_id(id: &str) -> Result<(), Failure> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(bad("identificador inválido: use letras, números, ponto, hífen ou _"))
    }
}

/// Applies the fields present in `patch` over the current value; null or "" clears a field.
/// Everything the form does not know about survives.
fn overlay<T: Serialize + DeserializeOwned>(base: &T, patch: &Value, control: &[&str]) -> Result<T, Failure> {
    let mut v = serde_json::to_value(base).map_err(bad)?;
    let (Some(obj), Some(fields)) = (v.as_object_mut(), patch.as_object()) else {
        return Err(bad("corpo inválido"));
    };
    for (k, val) in fields.iter().filter(|(k, _)| !control.contains(&k.as_str())) {
        if val.is_null() || val.as_str().is_some_and(|s| s.trim().is_empty()) {
            obj.remove(k);
        } else {
            obj.insert(k.clone(), val.as_str().map(|s| json!(s.trim())).unwrap_or_else(|| val.clone()));
        }
    }
    serde_json::from_value(v).map_err(|e| bad(format!("configuração inválida: {}", e)))
}

/// `sweat.yaml` must never hold a key: one pasted in the name field goes straight to the vault.
fn vault_raw_key(field: &str, owner: &str) -> Result<String, Failure> {
    if !secrets::looks_like_raw_key(field) {
        return Ok(field.trim().to_string());
    }
    if field.contains("...") || field.contains('•') {
        return Err(bad("isto é uma chave mascarada; escolha o nome de uma chave do Cofre"));
    }
    let slug: String = owner
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
        .take(48)
        .collect();
    let base = format!("{}{}_API_KEY", if slug.starts_with(|c: char| c.is_ascii_digit()) { "K_" } else { "" }, slug);
    let mut name = base.clone();
    let mut n = 2;
    while secrets::resolve(&name).is_some_and(|v| v != field.trim()) {
        name = format!("{}_{}", base, n);
        n += 1;
    }
    secrets::set(&name, field).map_err(bad)?;
    Ok(name)
}

fn clean_url(url: &str) -> Result<(), Failure> {
    match reqwest::Url::parse(url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host_str().is_some() => Ok(()),
        _ => Err(bad(format!("URL inválida: {}", url))),
    }
}

async fn config_api(state: &ServerState, req: &Request, body: &Value) -> Result<Option<Value>, Failure> {
    let q = |k: &str| req.query.get(k).cloned().unwrap_or_default();
    let manifest = state.manifest.read().await.clone();
    let active = state.manifest_path.read().await.clone();
    let out = match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/config/local-worker") => return Ok(Some(add_local_worker(state, body).await?)),
        ("POST", "/api/config/model-worker") => return Ok(Some(add_model_worker(state, body).await?)),
        // ---- Vault ----
        ("GET", "/api/secrets") => json!({
            "ok": true, "secrets": secrets::list(&manifest).map_err(bad)?,
            "raw_keys": secrets::raw_key_locations(&manifest), "path": secrets::vault_path().to_string_lossy(),
            "vault": secrets::state_summary()
        }),
        ("POST", "/api/secrets") => {
            secrets::set(&required(body, "name")?, text(body, "value")).map_err(bad)?;
            state.store.emit("config.changed", None, json!({}));
            json!({ "ok": true, "secrets": secrets::list(&manifest).map_err(bad)?, "vault": secrets::state_summary() })
        }
        ("DELETE", "/api/secrets") => {
            let removed = secrets::remove(&q("name")).map_err(bad)?;
            json!({ "ok": true, "removed": removed, "secrets": secrets::list(&manifest).map_err(bad)?, "vault": secrets::state_summary() })
        }
        ("POST", "/api/secrets/unlock") => {
            secrets::unlock(text(body, "password")).map_err(bad)?;
            state.store.emit("config.changed", None, json!({}));
            json!({ "ok": true, "secrets": secrets::list(&manifest).map_err(bad)?, "vault": secrets::state_summary() })
        }
        ("POST", "/api/secrets/lock") => {
            secrets::lock();
            json!({ "ok": true, "secrets": secrets::list(&manifest).map_err(bad)?, "vault": secrets::state_summary() })
        }
        ("POST", "/api/secrets/protect") => {
            let current = body["current"].as_str().filter(|s| !s.is_empty());
            secrets::protect(current, text(body, "password")).map_err(bad)?;
            json!({ "ok": true, "secrets": secrets::list(&manifest).map_err(bad)?, "vault": secrets::state_summary() })
        }
        ("POST", "/api/secrets/unprotect") => {
            secrets::unprotect(text(body, "password")).map_err(bad)?;
            json!({ "ok": true, "secrets": secrets::list(&manifest).map_err(bad)?, "vault": secrets::state_summary() })
        }
        ("POST", "/api/secrets/test") => {
            let name = required(body, "name")?;
            json!({ "ok": true, "result": secrets::test(&name, &manifest).await })
        }
        ("POST", "/api/secrets/migrate") => {
            let mut moved = Vec::new();
            for path in state.layers().await {
                if !manifest_defines(&path, |m| !secrets::raw_key_locations(m).is_empty()) {
                    continue;
                }
                let names = state
                    .edit(&path, |own, _| {
                        let mut names = Vec::new();
                        let mut fix = |field: &mut String, owner: &str| -> Result<(), String> {
                            if secrets::looks_like_raw_key(field) {
                                *field = vault_raw_key(field, owner).map_err(|e| e.1)?;
                                names.push(field.clone());
                            }
                            Ok(())
                        };
                        for (id, r) in &mut own.routers {
                            fix(&mut r.api_key_env, id)?;
                        }
                        for (id, w) in &mut own.workers {
                            if let Some(k) = &mut w.api_key_env {
                                fix(k, id)?;
                            }
                        }
                        for (id, w) in &mut own.image_workers.workers {
                            fix(&mut w.api_key_env, id)?;
                        }
                        Ok(names)
                    })
                    .await?;
                scrub_backup(&path);
                moved.extend(names);
            }
            json!({ "ok": true, "moved": moved })
        }

        // ---- Routers ----
        ("POST", "/api/config/router") => {
            let id = required(body, "id")?;
            valid_id(&id)?;
            let old = opt_text(body, "original_id").unwrap_or_else(|| id.clone());
            if old != id && manifest.routers.contains_key(&id) {
                return Err((409, format!("já existe um router '{}'", id)));
            }
            let base = manifest.routers.get(&old).cloned().unwrap_or(RouterConfig {
                auto_discover_models: true,
                ..Default::default()
            });
            let mut patch = body.clone();
            if let Some(m) = body.get("manual_models") {
                patch["manual_models"] = json!(string_list(m));
            }
            let mut router = overlay(&base, &patch, &["id", "original_id"]).map_err(|_| bad("informe a URL base do router"))?;
            clean_url(&router.base_url)?;
            router.api_key_env = vault_raw_key(&router.api_key_env, &id)?;
            let path = state.owner_of(|m| m.routers.contains_key(&old)).await;
            state
                .edit(&path, |own, _| {
                    own.routers.remove(&old);
                    own.routers.insert(id.clone(), router.clone());
                    Ok(())
                })
                .await?;
            scrub_backup_if_key_moved(&path, &base.api_key_env);
            if old != id {
                rename_router_refs(state, &old, &id).await?;
            }
            let probe = probe_router(&state.store, &id, &router).await;
            json!({ "ok": true, "router_id": id, "probe": probe })
        }
        ("DELETE", "/api/config/router") => {
            let id = q("id");
            let users: Vec<&String> = manifest
                .workers
                .iter()
                .filter(|(_, w)| w.router.as_deref() == Some(&id))
                .map(|(k, _)| k)
                .collect();
            if !users.is_empty() {
                return Err((409, format!("o router é usado por: {}", users.into_iter().cloned().collect::<Vec<_>>().join(", "))));
            }
            let path = state.owner_of(|m| m.routers.contains_key(&id)).await;
            state.edit(&path, |own, _| own.routers.remove(&id).map(|_| ()).ok_or("router não encontrado".into())).await?;
            json!({ "ok": true })
        }

        // ---- Workers ----
        ("POST", "/api/config/worker") => {
            let id = required(body, "id")?;
            valid_id(&id)?;
            let old = opt_text(body, "original_id").unwrap_or_else(|| id.clone());
            let existing = manifest.workers.get(&old);
            if (old != id || body["create"] == true) && manifest.workers.contains_key(&id) {
                return Err((409, format!("já existe um worker '{}'", id)));
            }
            let is_new = existing.is_none();
            let control = ["id", "original_id", "create", "add_to_chain"];
            let mut worker = overlay(&existing.cloned().unwrap_or_default(), body, &control)?;
            validate_worker(&mut worker, &manifest)?;
            if let Some(k) = worker.api_key_env.take() {
                worker.api_key_env = Some(vault_raw_key(&k, &id)?);
            }
            let path = state.owner_of(|m| m.workers.contains_key(&old)).await;
            let add = is_new && body["add_to_chain"] != false;
            state
                .edit(&path, |own, merged| {
                    own.workers.remove(&old);
                    own.workers.insert(id.clone(), worker);
                    if add {
                        append_to_chain(own, merged, &id);
                    }
                    Ok(())
                })
                .await?;
            if old != id {
                update_worker_refs(state, &old, Some(&id)).await?;
            }
            json!({ "ok": true, "worker_id": id })
        }
        ("DELETE", "/api/config/worker") => {
            let id = q("id");
            let path = state.owner_of(|m| m.workers.contains_key(&id)).await;
            state
                .edit(&path, |own, _| own.workers.remove(&id).map(|_| ()).ok_or("worker não encontrado".into()))
                .await?;
            update_worker_refs(state, &id, None).await?;
            json!({ "ok": true })
        }

        // ---- Routing & Swarm ----
        ("POST", "/api/config/routing") => {
            let worker_ref = |v: &Value| known_worker(&manifest, v);
            let chain = match body.get("default_chain") {
                Some(v) => {
                    let mut list = string_list(v);
                    let mut seen = std::collections::HashSet::new();
                    list.retain(|w| seen.insert(w.clone()));
                    for w in &list {
                        worker_ref(&json!(w))?;
                    }
                    Some(list)
                }
                None => None,
            };
            let role = |k: &str| body.get(k).map(worker_ref).transpose();
            let (code, architect, mechanical, reviewer) =
                (role("code_worker")?, role("architect_worker")?, role("mechanical_worker")?, role("reviewer_worker")?);
            let lead = role("lead_worker")?;
            let global = active == global_manifest_path();
            state
                .edit(&active, |own, _| {
                    let r = &mut own.routing;
                    if let Some(c) = chain {
                        r.default_chain = c;
                        r.configured = true;
                    }
                    for (slot, new) in [
                        (&mut r.lead_worker, lead),
                        (&mut r.code_worker, code),
                        (&mut r.architect_worker, architect),
                        (&mut r.mechanical_worker, mechanical),
                        (&mut r.reviewer_worker, reviewer),
                    ] {
                        if let Some(n) = new {
                            // In a project, "" means "no worker"; absent would inherit the global role.
                            *slot = Some(n).filter(|n| !global || !n.is_empty());
                        }
                    }
                    if let Some(b) = body["smart_routing"].as_bool() {
                        r.smart_routing = b;
                    }
                    if let Some(b) = body["include_git_diff"].as_bool() {
                        r.failover.include_git_diff = b;
                    }
                    if let Some(n) = body["max_retries"].as_u64() {
                        r.failover.max_retries = n.min(10) as u32;
                    }
                    if let Some(v) = body.get("max_session_usd") {
                        r.max_session_usd = v.as_f64().filter(|x| x.is_finite() && *x > 0.0);
                    }
                    Ok(())
                })
                .await?;
            json!({ "ok": true })
        }
        ("POST", "/api/config/swarm") => {
            let orchestrator = body.get("orchestrator").map(|v| known_worker(&manifest, v)).transpose()?;
            let pool = body.get("workers").map(string_list);
            for w in pool.iter().flatten() {
                known_worker(&manifest, &json!(w))?;
            }
            let isolation = opt_text(body, "isolation");
            if isolation.as_deref().is_some_and(|i| !matches!(i, "git-worktree" | "subdir")) {
                return Err(bad("isolation deve ser git-worktree ou subdir"));
            }
            state
                .edit(&active, |own, _| {
                    let s = &mut own.swarm;
                    s.orchestrator = orchestrator.unwrap_or(std::mem::take(&mut s.orchestrator));
                    s.workers = pool.unwrap_or(std::mem::take(&mut s.workers));
                    s.isolation = isolation.unwrap_or(std::mem::take(&mut s.isolation));
                    if let Some(n) = body["max_parallel"].as_u64() {
                        s.max_parallel = n.clamp(1, crate::swarm::SWARM_MAX_LANES as u64) as usize;
                    }
                    if let Some(b) = body["review_diffs"].as_bool() {
                        s.review_diffs = b;
                    }
                    if let Some(v) = body.get("merge_gate_command") {
                        s.merge_gate_command = v.as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string);
                    }
                    if let Some(v) = body.get("lane_base_port") {
                        s.lane_base_port = v.as_u64().filter(|&p| (1024..=60000).contains(&p)).map(|p| p as u16);
                    }
                    Ok(())
                })
                .await?;
            json!({ "ok": true })
        }

        // ---- Lifecycle Hooks ----
        ("GET", "/api/config/hooks") => json!({
            "ok": true,
            "hooks": manifest.hooks,
            "presets": crate::hooks::hook_presets()
        }),
        ("POST", "/api/config/hook") => {
            let id = required(body, "id")?;
            valid_id(&id)?;
            let event = required(body, "event")?;
            if !matches!(event.as_str(), "PreToolUse" | "PostToolUse" | "PostEdit" | "Stop") {
                return Err(bad("event deve ser PreToolUse, PostToolUse, PostEdit ou Stop"));
            }
            let command = required(body, "command")?;
            let matcher = opt_text(body, "matcher").unwrap_or_else(|| "*".into());
            let enabled = body["enabled"].as_bool().unwrap_or(true);
            let timeout_ms = body["timeout_ms"].as_u64().filter(|&n| n >= 1_000);
            let hook = HookConfig { id: id.clone(), event, matcher, command, enabled, timeout_ms };
            let path = state.owner_of(|m| m.hooks.iter().any(|h| h.id == id)).await;
            state
                .edit(&path, |own, _| {
                    if let Some(slot) = own.hooks.iter_mut().find(|h| h.id == id) {
                        *slot = hook;
                    } else {
                        own.hooks.push(hook);
                    }
                    Ok(())
                })
                .await?;
            json!({ "ok": true, "id": id })
        }
        ("DELETE", "/api/config/hook") => {
            let id = q("id");
            let path = state.owner_of(|m| m.hooks.iter().any(|h| h.id == id)).await;
            state
                .edit(&path, |own, _| {
                    let before = own.hooks.len();
                    own.hooks.retain(|h| h.id != id);
                    if own.hooks.len() == before {
                        Err("hook não encontrado".into())
                    } else {
                        Ok(())
                    }
                })
                .await?;
            json!({ "ok": true })
        }

        // ---- Image providers ----
        ("POST", "/api/config/image-worker") => {
            let id = required(body, "id")?;
            valid_id(&id)?;
            if id == "default" {
                return Err(bad("'default' é um nome reservado"));
            }
            let old = opt_text(body, "original_id").unwrap_or_else(|| id.clone());
            let section = &manifest.image_workers;
            if (old != id || body["create"] == true) && section.workers.contains_key(&id) {
                return Err((409, format!("já existe um provedor '{}'", id)));
            }
            let base = section.workers.get(&old).cloned().unwrap_or_default();
            let mut worker: ImageWorkerConfig = overlay(&base, body, &["id", "original_id", "create", "make_default", "api_key_value"])?;
            let cli = worker.provider == "cli-bridge" || worker.worker_type == "cli-bridge";
            worker.worker_type = if cli { "cli-bridge" } else { "api" }.into();
            if cli && worker.command.is_none() {
                return Err(bad("informe o comando do gerador local"));
            }
            if worker.provider == "agent" {
                let agent = worker.agent.as_deref().unwrap_or("");
                if !manifest.workers.get(agent).is_some_and(|w| w.is_cli()) {
                    return Err(bad("escolha qual app instalado vai gerar as imagens"));
                }
            }
            if worker.provider.is_empty() {
                return Err(bad("escolha o provedor"));
            }
            if let Some(u) = &worker.base_url {
                clean_url(u)?;
            }
            // If the user typed/pasted an API key directly in the Images form, store it safely
            // in the local Key Vault under the chosen key name (never plaintext in YAML).
            if let Some(raw_secret) = opt_text(body, "api_key_value") {
                let default_key = match worker.provider.to_ascii_lowercase().as_str() {
                    "gemini" | "google" => "GEMINI_API_KEY".to_string(),
                    "openai" | "dall-e" => "OPENAI_API_KEY".to_string(),
                    "fal-ai" | "fal" => "FAL_KEY".to_string(),
                    "xai" | "grok" => "XAI_API_KEY".to_string(),
                    "openrouter" => "OPENROUTER_API_KEY".to_string(),
                    "stability" | "stability-ai" => "STABILITY_API_KEY".to_string(),
                    _ => format!(
                        "SWEAT_IMG_{}_KEY",
                        id.chars()
                            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
                            .collect::<String>()
                    ),
                };
                let key_name = if worker.api_key_env.trim().is_empty() || secrets::looks_like_raw_key(&worker.api_key_env) {
                    default_key
                } else {
                    worker.api_key_env.trim().to_string()
                };
                secrets::set(&key_name, &raw_secret).map_err(bad)?;
                worker.api_key_env = key_name;
            } else {
                worker.api_key_env = vault_raw_key(&worker.api_key_env, &id)?;
            }
            let path = state.owner_of(|m| m.image_workers.workers.contains_key(&old)).await;
            let make_default = body["make_default"] == true;
            state
                .edit(&path, |own, _| {
                    let s = &mut own.image_workers;
                    s.workers.remove(&old);
                    s.workers.insert(id.clone(), worker);
                    if make_default || s.default.as_ref() == Some(&old) {
                        s.default = Some(id.clone());
                    }
                    Ok(())
                })
                .await?;
            json!({ "ok": true, "id": id })
        }
        ("DELETE", "/api/config/image-worker") => {
            let id = q("id");
            let path = state.owner_of(|m| m.image_workers.workers.contains_key(&id)).await;
            state
                .edit(&path, |own, _| {
                    let s = &mut own.image_workers;
                    s.workers.remove(&id).ok_or("provedor não encontrado")?;
                    if s.default.as_ref() == Some(&id) {
                        s.default = s.workers.keys().next().cloned();
                    }
                    Ok(())
                })
                .await?;
            json!({ "ok": true })
        }
        ("POST", "/api/config/image-default") => {
            let id = required(body, "id")?;
            if !manifest.image_workers.workers.contains_key(&id) {
                return Err((404, format!("provedor '{}' não existe", id)));
            }
            state
                .edit(&active, |own, _| {
                    own.image_workers.default = Some(id);
                    Ok(())
                })
                .await?;
            json!({ "ok": true })
        }
        ("POST", "/api/config/image-presets") => {
            state
                .edit(&active, |own, merged| {
                    let defaults = default_image_workers();
                    for (id, w) in defaults.workers {
                        if !merged.image_workers.workers.contains_key(&id) {
                            own.image_workers.workers.insert(id, w);
                        }
                    }
                    if merged.image_workers.default.is_none() {
                        own.image_workers.default = defaults.default;
                    }
                    Ok(())
                })
                .await?;
            json!({ "ok": true })
        }

        // ---- Permissions & files ----
        ("POST", "/api/config/permissions") => {
            let perms: PermissionConfig = overlay(&manifest.permissions, body, &[])?;
            if !matches!(perms.sandbox_mode.as_str(), "off" | "workspace" | "strict") {
                return Err(bad("sandbox_mode deve ser off, workspace ou strict"));
            }
            let effects = perms.rules.iter().map(|r| r.effect.as_str()).chain([perms.default.as_str()]);
            if effects.into_iter().any(|e| !matches!(e, "allow" | "ask" | "deny")) {
                return Err(bad("efeito deve ser allow, ask ou deny"));
            }
            if perms.rules.iter().any(|r| r.action.trim().is_empty() || r.resource.trim().is_empty()) {
                return Err(bad("toda regra precisa de ação e recurso"));
            }
            state
                .edit(&active, |own, _| {
                    own.permissions = perms;
                    Ok(())
                })
                .await?;
            json!({ "ok": true })
        }
        ("POST", "/api/config/init-project") => {
            let dir = state.workdir.read().await.clone();
            let path = dir.join("sweat.yaml");
            if path.exists() {
                return Err((409, "este projeto já tem um sweat.yaml".into()));
            }
            let own = HarnessManifest {
                project: dir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
                version: "0.1".into(),
                permissions: manifest.permissions.clone(),
                ..Default::default()
            };
            crate::config::save_manifest(&own, &path).map_err(bad)?;
            if state.explicit_manifest.is_none() {
                *state.manifest_path.write().await = path.clone();
            }
            state.reload().await?;
            json!({ "ok": true, "manifest_path": path.to_string_lossy() })
        }
        ("POST", "/api/config/reload") => {
            state.reload().await?;
            json!({ "ok": true })
        }
        _ => return Ok(None),
    };
    Ok(Some(out))
}

/// Accepts a known worker id, or null/"" for "none".
fn known_worker(manifest: &HarnessManifest, v: &Value) -> Result<String, Failure> {
    let id = v.as_str().unwrap_or("").trim();
    if id.is_empty() || manifest.workers.contains_key(id) {
        Ok(id.to_string())
    } else {
        Err(bad(format!("worker '{}' não existe", id)))
    }
}

/// Replacing a raw key must not leave a copy of it in the `.bak` file.
fn scrub_backup_if_key_moved(path: &Path, previous: &str) {
    if secrets::looks_like_raw_key(previous) {
        scrub_backup(path);
    }
}

fn validate_worker(w: &mut WorkerConfig, manifest: &HarnessManifest) -> Result<(), Failure> {
    match w.worker_type.as_str() {
        "cli-bridge" => {
            if w.command.is_none() {
                w.command = w.preset.as_deref().and_then(preset).map(|p| p.command.to_string());
            }
            if w.command.is_none() {
                return Err(bad("informe o comando do CLI"));
            }
        }
        "api" | "local" => {
            if let Some(r) = &w.router {
                if !manifest.routers.contains_key(r) {
                    return Err(bad(format!("router '{}' não existe", r)));
                }
            } else if w.base_url.is_none() {
                return Err(bad("escolha um router ou informe a URL base"));
            }
            if let Some(u) = &w.base_url {
                clean_url(u)?;
            }
            if w.model.is_none() {
                return Err(bad("escolha o modelo"));
            }
        }
        other => return Err(bad(format!("tipo de worker '{}' desconhecido", other))),
    }
    if let Some(s) = w.sandbox.as_deref() {
        if !matches!(s, "auto" | "read-only" | "workspace-write" | "danger-full-access") {
            return Err(bad("sandbox inválido"));
        }
    }
    Ok(())
}

async fn update_worker_refs(state: &ServerState, old: &str, new: Option<&str>) -> Result<(), Failure> {
    for path in state.layers().await {
        let mentions = manifest_defines(&path, |m| {
            let mut changed = m.clone();
            replace_worker_refs(&mut changed, old, new);
            serde_json::to_value(&changed.routing).ok() != serde_json::to_value(&m.routing).ok()
                || serde_json::to_value(&changed.swarm).ok() != serde_json::to_value(&m.swarm).ok()
        });
        if mentions {
            state
                .edit(&path, |own, _| {
                    replace_worker_refs(own, old, new);
                    Ok(())
                })
                .await?;
        }
    }
    Ok(())
}

async fn rename_router_refs(state: &ServerState, old: &str, new: &str) -> Result<(), Failure> {
    let uses = |w: &WorkerConfig| w.router.as_deref() == Some(old);
    for path in state.layers().await {
        if manifest_defines(&path, |m| m.workers.values().any(uses)) {
            state
                .edit(&path, |own, _| {
                    for w in own.workers.values_mut().filter(|w| uses(w)) {
                        w.router = Some(new.to_string());
                    }
                    Ok(())
                })
                .await?;
        }
    }
    Ok(())
}

// ---- Workspace helpers ----

fn recents_path(store: &HarnessStore) -> PathBuf {
    store.root().join("recent_workdirs.json")
}

fn load_recents(store: &HarnessStore) -> Vec<String> {
    fs::read(recents_path(store))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_recent(store: &HarnessStore, dir: &Path) {
    let dir = dir.to_string_lossy().to_string();
    let mut list = load_recents(store);
    list.retain(|d| *d != dir);
    list.insert(0, dir);
    list.truncate(12);
    if let Ok(body) = serde_json::to_vec(&list) {
        let _ = atomic_write(&recents_path(store), &body);
    }
}

/// Native folder dialog. `None` means the user closed it without choosing.
async fn pick_folder(start: &Path) -> Result<Option<String>, String> {
    let mut candidates = Vec::new();
    if cfg!(windows) {
        let script = r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
$owner = New-Object System.Windows.Forms.Form -Property @{TopMost=$true;ShowInTaskbar=$false;Opacity=0;StartPosition='CenterScreen'}
$owner.Show(); $owner.Activate()
$d = New-Object System.Windows.Forms.FolderBrowserDialog
$d.Description = 'Escolha a pasta do projeto'
$d.SelectedPath = $env:SWEAT_PICK_START
if ($d.ShowDialog($owner) -eq 'OK') { [Console]::Out.Write($d.SelectedPath) }
$owner.Dispose()"#;
        let mut c = tokio_command("powershell");
        c.args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-Command", script]);
        candidates.push(c);
    } else if cfg!(target_os = "macos") {
        let mut c = tokio_command("osascript");
        c.args(["-e", "POSIX path of (choose folder with prompt \"Escolha a pasta do projeto\")"]);
        candidates.push(c);
    } else {
        let mut z = tokio_command("zenity");
        z.args(["--file-selection", "--directory", "--title=Escolha a pasta do projeto"]);
        let mut k = tokio_command("kdialog");
        k.arg("--getexistingdirectory").arg(start);
        candidates.extend([z, k]);
    }
    for mut cmd in candidates {
        cmd.env("SWEAT_PICK_START", start).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        let Ok(out) = tokio::time::timeout(Duration::from_secs(600), cmd.output())
            .await
            .map_err(|_| "o seletor de pastas expirou".to_string())?
        else {
            continue;
        };
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Ok(Some(path).filter(|p| !p.is_empty()));
    }
    Err("nenhum seletor de pastas disponível; digite o caminho".into())
}

fn list_workspace_files(root: &Path, limit: usize) -> Vec<Value> {
    let mut out = Vec::new();
    collect_files_rec(root, root, limit, &mut out);
    out
}

fn collect_files_rec(dir: &Path, root: &Path, limit: usize, out: &mut Vec<Value>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    // `file_type` does not follow links, so a junction pointing upwards cannot loop.
    let mut sorted: Vec<_> = entries
        .flatten()
        .filter_map(|e| Some((!e.file_type().ok()?.is_dir(), e.file_name(), e)))
        .collect();
    sorted.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    for (is_file, name, entry) in sorted {
        if out.len() >= limit {
            return;
        }
        let name = name.to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            ".git" | "target" | "node_modules" | ".sweat-tmp" | ".blood" | ".venv" | "__pycache__"
        ) {
            continue;
        }
        let path = entry.path();
        if let Ok(rel) = path.strip_prefix(root) {
            out.push(json!({
                "path": rel.to_string_lossy().replace('\\', "/"),
                "name": name,
                "is_dir": !is_file,
                "size": entry.metadata().map(|m| m.len()).unwrap_or(0)
            }));
            if !is_file {
                collect_files_rec(&path, root, limit, out);
            }
        }
    }
}

fn git_revert_single_file(workdir: &Path, rel: &str) -> Result<Value, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed.contains("..") || Path::new(trimmed).is_absolute() {
        return Err("caminho inválido para reversão".into());
    }
    let full = workdir.join(trimmed);
    let root = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    if let Ok(canon) = fs::canonicalize(&full) {
        if !canon.starts_with(&root) {
            return Err("recusado: caminho fora do projeto".into());
        }
    }
    // Check if the file is tracked in git; if untracked (`??`), remove it cleanly.
    let tracked = std_command("git")
        .current_dir(workdir)
        .args(["ls-files", "--error-unmatch", "--", trimmed])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if tracked {
        let out = std_command("git")
            .current_dir(workdir)
            .args(["checkout", "HEAD", "--", trimmed])
            .output()
            .map_err(|e| format!("git checkout falhou: {}", e))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() { "git checkout falhou".into() } else { err });
        }
        Ok(json!({ "ok": true, "path": trimmed, "action": "reverted" }))
    } else if full.is_file() {
        fs::remove_file(&full).map_err(|e| format!("falha ao remover arquivo não rastreado: {}", e))?;
        Ok(json!({ "ok": true, "path": trimmed, "action": "deleted_untracked" }))
    } else {
        Err(format!("arquivo '{}' não encontrado no git nem no disco", trimmed))
    }
}

fn git_commit_changes(workdir: &Path, message: &str, files: &[String]) -> Result<Value, String> {
    let msg = message.trim();
    if msg.is_empty() {
        return Err("informe uma mensagem de commit".into());
    }
    if files.is_empty() {
        let add = std_command("git")
            .current_dir(workdir)
            .args(["add", "-A"])
            .output()
            .map_err(|e| format!("git add falhou: {}", e))?;
        if !add.status.success() {
            return Err(String::from_utf8_lossy(&add.stderr).trim().to_string());
        }
    } else {
        let mut cmd = std_command("git");
        cmd.current_dir(workdir).args(["add", "--"]);
        for f in files {
            if f.contains("..") || Path::new(f).is_absolute() {
                return Err(format!("caminho inválido: {}", f));
            }
            cmd.arg(f);
        }
        let add = cmd.output().map_err(|e| format!("git add falhou: {}", e))?;
        if !add.status.success() {
            return Err(String::from_utf8_lossy(&add.stderr).trim().to_string());
        }
    }
    let commit = std_command("git")
        .current_dir(workdir)
        .args(["commit", "-m", msg])
        .output()
        .map_err(|e| format!("git commit falhou: {}", e))?;
    if !commit.status.success() {
        let err = format!(
            "{} {}",
            String::from_utf8_lossy(&commit.stdout).trim(),
            String::from_utf8_lossy(&commit.stderr).trim()
        )
        .trim()
        .to_string();
        return Err(if err.is_empty() { "nada para commitar".into() } else { err });
    }
    let sha = std_command("git")
        .current_dir(workdir)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    Ok(json!({
        "ok": true,
        "commit": sha,
        "summary": String::from_utf8_lossy(&commit.stdout).trim()
    }))
}

fn read_safe_workspace_file(workdir: &Path, rel: &str) -> Result<String, String> {
    let full = fs::canonicalize(workdir.join(rel)).map_err(|e| format!("não foi possível abrir {}: {}", rel, e))?;
    let root = fs::canonicalize(workdir).map_err(|e| e.to_string())?;
    if !full.starts_with(&root) || !full.is_file() {
        return Err("arquivo fora do workspace".into());
    }
    let size = fs::metadata(&full).map_err(|e| e.to_string())?.len();
    if size > 1024 * 1024 {
        return Err("arquivo maior que 1 MB".into());
    }
    let bytes = fs::read(&full).map_err(|e| e.to_string())?;
    if bytes.iter().take(8000).any(|b| *b == 0) {
        return Err("arquivo binário".into());
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

async fn image_file(state: &ServerState, req: &Request) -> Result<Reply, Failure> {
    let path = req.query.get("path").cloned().unwrap_or_default();
    // Only files generated by the harness OR uploaded into known attachment folders can be read.
    let known_generated = state.store.list_images(usize::MAX).iter().any(|i| i.output_path == path);
    let known_attachment = if known_generated || path.trim().is_empty() {
        false
    } else if let Ok(canon) = fs::canonicalize(&path) {
        let store_att = fs::canonicalize(state.store.root().join("attachments")).ok();
        let wd_att = {
            let wd = state.workdir.read().await;
            fs::canonicalize(wd.join(".sweat-attachments")).ok()
        };
        store_att.as_ref().is_some_and(|dir| canon.starts_with(dir))
            || wd_att.as_ref().is_some_and(|dir| canon.starts_with(dir))
    } else {
        false
    };
    let bytes = if known_generated || known_attachment { fs::read(&path).ok() } else { None };
    bytes
        .and_then(|b| sniff_image(&b).map(|(_, mime)| Reply { status: 200, content_type: mime.into(), body: b }))
        .ok_or((404, "imagem não encontrada".into()))
}

fn serve_static(ui_dir: &Path, path: &str) -> Result<Reply, Failure> {
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    let safe = Path::new(rel)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !safe {
        return Err((403, "forbidden".into()));
    }
    let full = ui_dir.join(rel);
    let body = fs::read(&full).map_err(|_| (404, "not found".to_string()))?;
    let content_type = match full.extension().and_then(|s| s.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("json") => JSON,
        _ => "application/octet-stream",
    };
    Ok(Reply { status: 200, content_type: content_type.into(), body })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_home;

    fn headers(list: &[(&str, &str)]) -> HashMap<String, String> {
        list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn web_pages_cannot_reach_the_api() {
        let ok = |h: &[(&str, &str)]| is_allowed_caller(&headers(h), true);
        assert!(ok(&[("host", "127.0.0.1:3444")]));
        assert!(ok(&[("host", "127.0.0.1:3444"), ("origin", "http://127.0.0.1:3444")]));
        assert!(ok(&[("host", "[::1]:3444"), ("origin", "http://localhost:3444")]));
        assert!(!ok(&[("host", "127.0.0.1:3444"), ("origin", "https://evil.com")]));
        assert!(!ok(&[("host", "127.0.0.1:3444"), ("origin", "null")]));
        assert!(!ok(&[("host", "127.0.0.1:3444"), ("origin", "http://127.0.0.1.evil.com")]));
        assert!(!ok(&[("host", "rebind.evil.com:3444")]));
        // Exposed on the network on purpose: the page must come from the same address.
        assert!(is_allowed_caller(&headers(&[("host", "pc:1"), ("origin", "http://pc:1")]), false));
        assert!(!is_allowed_caller(&headers(&[("host", "pc:1"), ("origin", "http://localhost")]), false));
    }

    fn state(dir: &Path) -> ServerState {
        let path = resolve_manifest_path(None, dir);
        ServerState {
            store: HarnessStore::open(dir.join("store")).unwrap(),
            manager: RunManager::default(),
            manifest: Arc::new(RwLock::new(load_manifest(&path).unwrap())),
            manifest_path: Arc::new(RwLock::new(path)),
            explicit_manifest: None,
            workdir: Arc::new(RwLock::new(dir.to_path_buf())),
            ui_dir: dir.to_path_buf(),
            bind_url: "http://127.0.0.1:1".into(),
            loopback: true,
            api_token: String::new(),
        }
    }

    async fn call(st: &ServerState, method: &str, target: &str, body: Value) -> (u16, Value) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let req = Request {
            method: method.into(),
            path: path.into(),
            query: parse_query(query),
            headers: HashMap::new(),
            body: vec![],
            remote: None,
        };
        match route(st, &req, &body).await {
            Ok(r) => (r.status, serde_json::from_slice(&r.body).unwrap_or_default()),
            Err((s, m)) => (s, json!({ "error": m })),
        }
    }

    #[test]
    fn vault_password_routes_and_token_gate() {
        let _home = test_home();
        secrets::lock();
        let _ = fs::remove_file(secrets::vault_path());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_srv_vault"));
            fs::create_dir_all(&dir).unwrap();
            let st = state(&dir);
            let (s, v) = call(&st, "POST", "/api/secrets", json!({ "name": "OPENAI_API_KEY", "value": "sk-route-1234567890" })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["vault"]["protected"], false);

            // No password yet: short passwords are refused and nothing changes.
            let (s, v) = call(&st, "POST", "/api/secrets/protect", json!({ "password": "abc" })).await;
            assert_eq!(s, 400, "{}", v);
            assert!(!secrets::is_protected());

            let (s, v) = call(&st, "POST", "/api/secrets/protect", json!({ "password": "vault password" })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["vault"]["protected"], true);
            assert_eq!(v["vault"]["locked"], false);
            assert!(!fs::read_to_string(secrets::vault_path()).unwrap().contains("sk-route-1234567890"));

            // Locking hides the values; unlocking with the wrong password is refused.
            let (s, v) = call(&st, "POST", "/api/secrets/lock", json!({})).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["vault"]["locked"], true);
            let (s, v) = call(&st, "POST", "/api/secrets/unlock", json!({ "password": "wrong" })).await;
            assert_eq!(s, 400, "{}", v);
            let (s, v) = call(&st, "POST", "/api/secrets/unlock", json!({ "password": "vault password" })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["vault"]["locked"], false);
            assert_eq!(secrets::resolve("OPENAI_API_KEY").as_deref(), Some("sk-route-1234567890"));

            let (s, v) = call(&st, "POST", "/api/secrets/unprotect", json!({ "password": "vault password" })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["vault"]["protected"], false);
        });
    }

    #[test]
    fn api_token_is_required_for_browser_and_remote_callers() {
        let with = |headers: &[(&str, &str)], query: &[(&str, &str)], remote: Option<&str>| {
            let req = Request {
                method: "GET".into(),
                path: "/api/status".into(),
                query: query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                body: vec![],
                remote: remote.and_then(|r| r.parse().ok()),
            };
            let st = ServerState {
                store: HarnessStore::open(std::env::temp_dir().join("sweat_token_probe")).unwrap(),
                manager: RunManager::default(),
                manifest: Arc::new(RwLock::new(HarnessManifest::default())),
                manifest_path: Arc::new(RwLock::new(PathBuf::from("sweat.yaml"))),
                explicit_manifest: None,
                workdir: Arc::new(RwLock::new(std::env::temp_dir())),
                ui_dir: std::env::temp_dir(),
                bind_url: "http://127.0.0.1:1".into(),
                loopback: true,
                api_token: "secret-token".into(),
            };
            is_authorized(&req, &st)
        };
        // curl / scripts on this machine: no Origin, loopback peer, no token needed.
        assert!(with(&[], &[], Some("127.0.0.1:5555")));
        assert!(with(&[("host", "127.0.0.1:3444")], &[], Some("127.0.0.1:5555")));
        // The browser's own page load (GET, no Origin, no token) may fetch the UI files and nothing else.
        assert!(with(&[("host", "127.0.0.1:3444")], &[], Some("127.0.0.1:5555")));
        // A browser on this machine must present the token the page received from /api/session.
        assert!(!with(&[("origin", "http://127.0.0.1:3444"), ("host", "127.0.0.1:3444")], &[], Some("127.0.0.1:5555")));
        assert!(with(&[("origin", "http://127.0.0.1:3444"), ("authorization", "Bearer secret-token")], &[], Some("127.0.0.1:5555")));
        assert!(!with(&[("origin", "http://127.0.0.1:3444"), ("authorization", "Bearer nope")], &[], Some("127.0.0.1:5555")));
        // EventSource cannot set headers, so the query token is accepted for it.
        assert!(with(&[("origin", "http://127.0.0.1:3444")], &[("token", "secret-token")], Some("127.0.0.1:5555")));
        // Another device on the LAN always needs the token, even for a GET without Origin.
        assert!(!with(&[("host", "pc:3444")], &[], Some("192.168.0.9:5555")));
        assert!(with(&[("host", "pc:3444"), ("authorization", "Bearer secret-token")], &[], Some("192.168.0.9:5555")));
        // A cross-site browser request is refused even though it carries no Origin-triggering auth header.
        let cross = Request {
            method: "GET".into(),
            path: "/api/status".into(),
            query: HashMap::new(),
            headers: [("sec-fetch-site", "cross-site")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: vec![],
            remote: Some("127.0.0.1:5555".parse().unwrap()),
        };
        assert!(is_cross_site_fetch(&cross));
        let same = Request { headers: [("sec-fetch-site", "same-origin")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), ..cross };
        assert!(!is_cross_site_fetch(&same));
    }

    #[test]
    fn page_load_without_origin_is_allowed_but_api_without_token_is_not() {
        let req = |method: &str, path: &str, headers: &[(&str, &str)]| {
            let st = state(&std::env::temp_dir().join(new_id("sweat_tok_page")));
            let mut st = st;
            st.api_token = "secret-token".into();
            let r = Request {
                method: method.into(),
                path: path.into(),
                query: HashMap::new(),
                headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                body: vec![],
                remote: Some("127.0.0.1:5555".parse().unwrap()),
            };
            is_authorized(&r, &st)
        };
        let host = [("host", "127.0.0.1:3444")];
        // What the browser sends when loading the app: GET, no Origin.
        assert!(req("GET", "/", &host));
        assert!(req("GET", "/ui/core.js", &host));
        assert!(req("GET", "/ui/styles.css", &host));
        // What WebView2 actually sends when navigating to the app: Sec-Fetch-Site: none and
        // Sec-Fetch-Mode: navigate. A 401 here is remembered as the document (v0.6.1 bug).
        let nav = [
            ("host", "127.0.0.1:3444"),
            ("sec-fetch-site", "none"),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
        ];
        assert!(req("GET", "/", &nav));
        // The webview requests the page's assets without a token and without an Origin header: they
        // must always be served, or the UI renders unstyled (no CSS). This was the v0.6.0 bug.
        assert!(req("GET", "/styles.css", &host));
        assert!(req("GET", "/app.js", &host));
        assert!(req("GET", "/core.js", &host));
        assert!(req("GET", "/settings.js", &host));
        assert!(req("GET", "/setup.js", &host));
        assert!(req("GET", "/assets/logo.svg", &host));
        assert!(req("GET", "/styles.css", &[("host", "127.0.0.1:3444"), ("sec-fetch-site", "same-origin"), ("sec-fetch-dest", "style")]));
        assert!(req("GET", "/app.js", &[("host", "127.0.0.1:3444"), ("sec-fetch-site", "same-origin"), ("sec-fetch-dest", "script")]));
        // ... but nothing behind /api or /v1 is public to a browser request.
        let api = [("host", "127.0.0.1:3444"), ("sec-fetch-site", "same-origin"), ("sec-fetch-mode", "cors")];
        assert!(!req("GET", "/api/status", &api));
        assert!(!req("GET", "/api/secrets", &api));
        assert!(!req("GET", "/api/../api/status", &api));
        // The page's own API calls carry Origin and must send the token from /api/session.
        assert!(!req("GET", "/api/status", &[("host", "127.0.0.1:3444"), ("origin", "http://127.0.0.1:3444")]));
        assert!(!req("GET", "/api/events", &[("host", "127.0.0.1:3444"), ("origin", "http://127.0.0.1:3444")]));
        assert!(!req("POST", "/api/secrets", &[("host", "127.0.0.1:3444"), ("origin", "http://127.0.0.1:3444")]));
        // A hostile page on another origin is already rejected by the Origin check before this.
        assert!(!req("GET", "/api/status", &[("host", "127.0.0.1:3444"), ("origin", "http://evil.example")]));
    }

    #[test]
    fn setup_model_worker_and_local_worker_work() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_srv_setup"));
            fs::create_dir_all(&dir).unwrap();
            let global = global_manifest_path();
            fs::create_dir_all(global.parent().unwrap()).unwrap();
            fs::write(
                &global,
                "workers:\n  a: {type: cli-bridge, command: hermes}\n  b: {type: cli-bridge, command: codex}\nrouting:\n  default_chain: [a, b]\n",
            )
            .unwrap();
            let st = state(&dir);
            let (s, v) = call(&st, "GET", "/api/setup", json!({})).await;
            assert_eq!(s, 200);
            assert_eq!(v["needs_setup"], true);

            // Wizard: connect only "b", choose order [b, a], set profile/mode.
            let (s, v) = call(&st, "POST", "/api/setup", json!({ "chain": ["b"], "profile": "blood-rust", "mode": "turbo" })).await;
            assert_eq!(s, 200, "{}", v);
            let m = st.manifest.read().await.clone();
            assert!(m.workers["b"].enabled && !m.workers["a"].enabled);
            assert_eq!(m.routing.default_chain, ["b"]);
            assert!(m.routing.configured);
            assert_eq!(m.routing.default_profile.as_deref(), Some("blood-rust"));
            assert_eq!(m.routing.default_mode.as_deref(), Some("turbo"));
            let (_, v) = call(&st, "GET", "/api/setup", json!({})).await;
            assert_eq!(v["needs_setup"], false);

            // A model via API key becomes an api worker on that router and joins the chain.
            assert_eq!(call(&st, "POST", "/api/config/router", json!({ "id": "r1", "base_url": "http://127.0.0.1:9/v1" })).await.0, 200);
            let (s, v) = call(&st, "POST", "/api/config/model-worker", json!({ "router": "r1", "model": "gpt-x" })).await;
            assert_eq!(s, 200, "{}", v);
            let wid = v["worker_id"].as_str().unwrap().to_string();
            assert!(wid.starts_with("api-r1-"));
            let m = st.manifest.read().await.clone();
            assert_eq!(m.workers[&wid].worker_type, "api");
            assert_eq!(m.workers[&wid].model.as_deref(), Some("gpt-x"));
            assert!(m.routing.default_chain.contains(&wid));
            // Asking again reuses the same worker instead of duplicating it.
            let (_, v2) = call(&st, "POST", "/api/config/model-worker", json!({ "router": "r1", "model": "gpt-x" })).await;
            assert_eq!(v2["worker_id"], wid);
            assert_eq!(v2["created"], false);

            // A local LLM worker is created with the router it points at.
            let (s, v) = call(&st, "POST", "/api/config/local-worker", json!({ "kind": "lmstudio", "base_url": "http://127.0.0.1:1234/v1", "model": "llama-3" })).await;
            assert_eq!(s, 200, "{}", v);
            let m = st.manifest.read().await.clone();
            assert_eq!(m.workers["local-lmstudio"].worker_type, "local");
            assert_eq!(m.workers["local-lmstudio"].router.as_deref(), Some("local-lmstudio"));
            assert!(m.routers.contains_key("local-lmstudio"));
            assert!(m.routing.default_chain.contains(&"local-lmstudio".to_string()));
        });
    }

    #[test]
    fn crud_is_persisted_in_the_file_that_owns_each_item() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_srv"));
            fs::create_dir_all(&dir).unwrap();
            let global = global_manifest_path();
            fs::create_dir_all(global.parent().unwrap()).unwrap();
            fs::write(
                &global,
                "workers:\n  g1: {type: cli-bridge, command: hermes}\nrouting:\n  configured: true\n  default_chain: [g1]\n",
            )
            .unwrap();
            fs::write(dir.join("sweat.yaml"), "project: p\nmy_tool: {keep: 1}\n").unwrap();
            let st = state(&dir);
            let project = || fs::read_to_string(dir.join("sweat.yaml")).unwrap();
            let read_global = || fs::read_to_string(&global).unwrap();

            // A pasted key goes to the vault and never reaches the YAML.
            let router = json!({ "id": "r1", "base_url": "http://127.0.0.1:9/v1", "api_key_env": "sk-secret-value-123456" });
            let (s, v) = call(&st, "POST", "/api/config/router", router).await;
            assert_eq!(s, 200, "{}", v);
            assert!(project().contains("R1_API_KEY") && !project().contains("sk-secret"));
            assert_eq!(secrets::resolve("R1_API_KEY").as_deref(), Some("sk-secret-value-123456"));

            // New worker: the inherited chain is kept.
            let worker = json!({ "id": "w1", "type": "api", "router": "r1", "model": "m", "context_window": 1000 });
            assert_eq!(call(&st, "POST", "/api/config/worker", worker).await.0, 200);
            assert_eq!(st.manifest.read().await.routing.default_chain, ["g1", "w1"]);
            assert!(!project().contains("hermes") && project().contains("keep: 1"));

            // Partial update keeps the other fields.
            call(&st, "POST", "/api/config/worker", json!({ "id": "w1", "enabled": false })).await;
            let w = st.manifest.read().await.workers["w1"].clone();
            assert!(!w.enabled && w.model.as_deref() == Some("m") && w.context_window == Some(1000));

            // Editing an inherited worker edits the global file.
            call(&st, "POST", "/api/config/worker", json!({ "id": "g1", "model": "novo" })).await;
            assert!(read_global().contains("novo") && !project().contains("novo"));

            // Rename follows every reference, in both files.
            let (s, _) = call(&st, "POST", "/api/config/worker", json!({ "id": "g2", "original_id": "g1" })).await;
            assert_eq!(s, 200);
            assert_eq!(st.manifest.read().await.routing.default_chain, ["g2", "w1"]);
            assert!(!read_global().contains("g1"));

            // A role cleared in the project does not spring back from the global file.
            call(&st, "POST", "/api/config/routing", json!({ "code_worker": "w1", "default_chain": ["w1", "g2"], "max_retries": 3 })).await;
            call(&st, "POST", "/api/config/routing", json!({ "code_worker": null })).await;
            let r = st.manifest.read().await.routing.clone();
            assert_eq!((r.code_worker.as_deref(), r.failover.max_retries), (Some(""), 3));
            assert_eq!(r.default_chain, ["w1", "g2"]);
            assert_eq!(call(&st, "POST", "/api/config/routing", json!({ "default_chain": ["nope"] })).await.0, 400);

            assert_eq!(call(&st, "DELETE", "/api/config/router?id=r1", json!({})).await.0, 409);
            assert_eq!(call(&st, "DELETE", "/api/config/worker?id=w1", json!({})).await.0, 200);
            assert_eq!(st.manifest.read().await.routing.default_chain, ["g2"]);
            assert_eq!(call(&st, "DELETE", "/api/config/router?id=r1", json!({})).await.0, 200);

            let img = json!({ "id": "sd", "provider": "automatic1111", "base_url": "http://127.0.0.1:7860", "make_default": true });
            assert_eq!(call(&st, "POST", "/api/config/image-worker", img).await.0, 200);
            assert_eq!(load_manifest(&dir.join("sweat.yaml")).unwrap().image_workers.default.as_deref(), Some("sd"));
            assert_eq!(call(&st, "DELETE", "/api/config/image-worker?id=sd", json!({})).await.0, 200);

            let (_, status) = call(&st, "GET", "/api/status", json!({})).await;
            assert_eq!(status["manifest_scope"], "project");
            assert!(status["manifest"]["skills"].is_null());
            let _ = fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn raw_keys_are_migrated_and_scrubbed_from_the_backup() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_mig"));
            fs::create_dir_all(&dir).unwrap();
            let global = global_manifest_path();
            fs::create_dir_all(global.parent().unwrap()).unwrap();
            fs::write(&global, "routers:\n  my-r: {base_url: 'http://x/v1', api_key_env: sk-raw-key-abcdef-999}\n").unwrap();
            let st = state(&dir);
            let (_, status) = call(&st, "GET", "/api/status", json!({})).await;
            assert!(!status.to_string().contains("sk-raw-key-abcdef-999"));
            assert_eq!(status["raw_keys"], json!(["router:my-r"]));
            let (_, v) = call(&st, "POST", "/api/secrets/migrate", json!({})).await;
            assert_eq!(v["moved"], json!(["MY_R_API_KEY"]));
            for f in fs::read_dir(global.parent().unwrap()).unwrap().flatten().filter(|f| f.path().is_file()) {
                assert!(!fs::read_to_string(f.path()).unwrap().contains("sk-raw-key"), "{:?}", f.path());
            }
            assert_eq!(secrets::resolve("MY_R_API_KEY").as_deref(), Some("sk-raw-key-abcdef-999"));
            let _ = fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn approval_request_long_poll_is_answered_by_run_approve() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_srv_apr"));
            fs::create_dir_all(&dir).unwrap();
            let st = Arc::new(state(&dir));
            // 1. An out-of-process caller (sweat-image MCP) asks for image permission.
            let asker = {
                let st = st.clone();
                tokio::spawn(async move {
                    call(&st, "POST", "/api/approval/request", json!({ "action": "generate_image", "resource": "gemini", "detail": "um gato" })).await
                })
            };
            // 2. The request shows up as a pending approval for the UI card.
            let mut approval_id = String::new();
            for _ in 0..400 {
                if let Some(a) = st.manager.list().first().and_then(|r| r["approvals"][0].as_object().cloned()) {
                    approval_id = a["approval_id"].as_str().unwrap().to_string();
                    assert_eq!(a["action"], "generate_image");
                    assert_eq!(a["resource"], "gemini");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(!approval_id.is_empty(), "approval was never announced");
            // 3. The user picks "always" in the Studio; the rule is saved and the caller gets the decision.
            let (status, _) = call(&st, "POST", "/api/run/approve", json!({ "approval_id": approval_id, "decision": "always", "pattern": "gemini" })).await;
            assert_eq!(status, 200);
            let (status, body) = asker.await.unwrap();
            assert_eq!(status, 200);
            assert_eq!(body["decision"], "always");
            let saved = st.store.load_approvals();
            assert_eq!((saved[0].action.as_str(), saved[0].resource.as_str(), saved[0].effect.as_str()), ("generate_image", "gemini", "allow"));
            // The placeholder run is gone once answered.
            assert!(st.manager.list().is_empty());
            // 4. Deny is passed back as deny.
            let asker = {
                let st = st.clone();
                tokio::spawn(async move {
                    call(&st, "POST", "/api/approval/request", json!({ "action": "generate_image", "resource": "openai" })).await
                })
            };
            let mut id2 = String::new();
            for _ in 0..400 {
                if let Some(a) = st.manager.list().first().and_then(|r| r["approvals"][0]["approval_id"].as_str()) {
                    id2 = a.to_string();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(call(&st, "POST", "/api/run/approve", json!({ "approval_id": id2, "decision": "deny" })).await.0, 200);
            let (status, body) = asker.await.unwrap();
            assert_eq!(status, 200);
            assert_eq!(body["decision"], "deny");
            let _ = fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn projects_list_folders_from_sessions_and_recents_with_chat_counts() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let root = std::env::temp_dir().join(new_id("sweat_projects"));
            let proj_a = root.join("alpha");
            let proj_b = root.join("beta");
            fs::create_dir_all(&proj_a).unwrap();
            fs::create_dir_all(&proj_b).unwrap();
            let st = state(&proj_a);
            for (dir, title) in [(&proj_a, "a1"), (&proj_a, "a2"), (&proj_b, "b1")] {
                let mut s = new_session(dir, title, "default-coder");
                s.updated_at_ms = now_epoch_ms();
                st.store.save_session(&s).unwrap();
            }
            save_recent(&st.store, &proj_b);
            let (status, v) = call(&st, "GET", "/api/projects", json!({})).await;
            assert_eq!(status, 200, "{}", v);
            let projects = v["projects"].as_array().unwrap();
            // The open folder comes first, then the most recently used.
            let cur = clean_dir(&proj_a).to_string_lossy().to_string();
            assert_eq!(projects[0]["path"], cur.as_str());
            assert_eq!(projects[0]["current"], true);
            assert_eq!(projects[0]["chats"], 2);
            let other = projects.iter().find(|p| p["name"] == "beta").unwrap();
            assert_eq!(other["chats"], 1);
            assert_eq!(other["current"], false);
            assert_eq!(other["exists"], true);
            // Opening the other project makes it current in the list.
            assert_eq!(call(&st, "POST", "/api/workdir", json!({ "path": proj_b.to_string_lossy() })).await.0, 200);
            let (_, v2) = call(&st, "GET", "/api/projects", json!({})).await;
            assert_eq!(v2["projects"][0]["name"], "beta");
            assert_eq!(v2["projects"][0]["current"], true);
            let _ = fs::remove_dir_all(root);
        });
    }

    #[test]
    fn swarm_accepts_a_single_worker_and_a_fixed_process_count() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let root = std::env::temp_dir().join(new_id("sweat_swarm_opts"));
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("a.txt"), "a\n").unwrap();
            let st = state(&root);
            let script = "echo SWARM_LANE_OK";
            let (cmd, args): (&str, Vec<&str>) = if cfg!(windows) {
                ("powershell", vec!["-NoProfile", "-Command", script])
            } else {
                ("sh", vec!["-c", script])
            };
            let (ws, wv) = call(&st, "POST", "/api/config/worker", json!({
                "id": "same", "type": "cli-bridge", "preset": "custom", "command": cmd, "args": args, "create": true
            })).await;
            assert_eq!(ws, 200, "{}", wv);
            let (status, v) = call(&st, "POST", "/api/swarm", json!({
                "goal": "fazer algo", "workers": ["same"], "count": 3, "merge": false, "wait": true, "auto_approve": true
            })).await;
            assert_eq!(status, 200, "{}", v);
            let res = &v["result"];
            let lanes = res["workers"].as_array().unwrap();
            assert_eq!(lanes.len(), 3, "{}", v);
            assert!(lanes.iter().all(|w| w["assigned_worker"] == "same"), "{}", v);
            assert!(lanes.iter().all(|w| w["title"].as_str().unwrap().contains("Lane ")), "{}", v);
            // Every lane ran on the chosen worker (the same model), not the manifest pool.
            assert!(lanes.iter().all(|w| w["winner_worker"] == "same"), "{}", v);
            let _ = fs::remove_dir_all(root);
        });
    }

    #[test]
    fn hub_toggle_all_enables_and_disables_all_skills_at_once() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let root = std::env::temp_dir().join(new_id("sweat_hub_bulk"));
            fs::create_dir_all(&root).unwrap();
            let global = crate::config::global_manifest_path();
            fs::create_dir_all(global.parent().unwrap()).unwrap();
            fs::write(
                &global,
                "version: \"0.1\"\nskills:\n  - id: alpha\n    enabled: false\n  - id: beta\n    enabled: false\ninstructions:\n  - id: rules\n    enabled: false\n",
            )
            .unwrap();
            let st = state(&root);
            let (s1, v1) = call(&st, "POST", "/api/hub/toggle-all", json!({ "kind": "skill", "enabled": true })).await;
            assert_eq!(s1, 200, "{}", v1);
            assert_eq!(v1["updated"], 2);
            let (_, hub) = call(&st, "GET", "/api/hub", json!({})).await;
            let items = hub["items"].as_array().unwrap();
            assert!(items.iter().filter(|i| i["kind"] == "skill").all(|i| i["enabled"] == true));
            assert!(items.iter().filter(|i| i["kind"] == "instruction").all(|i| i["enabled"] == false));

            let (s2, v2) = call(&st, "POST", "/api/hub/toggle-all", json!({ "kind": "all", "enabled": false })).await;
            assert_eq!(s2, 200, "{}", v2);
            let (_, hub2) = call(&st, "GET", "/api/hub", json!({})).await;
            assert!(hub2["items"].as_array().unwrap().iter().all(|i| i["enabled"] == false));
            let _ = fs::remove_dir_all(root);
        });
    }

    #[test]
    fn files_outside_the_workspace_are_not_readable() {
        let dir = std::env::temp_dir().join(new_id("sweat_ws"));
        fs::create_dir_all(dir.join("in")).unwrap();
        fs::write(dir.join("secret.txt"), "x").unwrap();
        fs::write(dir.join("in/a.txt"), "ok").unwrap();
        let ws = dir.join("in");
        assert_eq!(read_safe_workspace_file(&ws, "a.txt").unwrap(), "ok");
        assert!(read_safe_workspace_file(&ws, "../secret.txt").is_err());
        assert!(read_safe_workspace_file(&ws, &dir.join("secret.txt").to_string_lossy()).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn http_get_session_with_id_returns_saved_messages_not_auth_token() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_http_sess"));
            fs::create_dir_all(&dir).unwrap();
            let mut st = state(&dir);
            st.api_token = "tok_test_123456".into();
            let sid = "sess_1a2bb3f9083_7310353376f7bbc1";
            let mut rec = new_session(&dir, "Conversa salva", "default-coder");
            rec.id = sid.into();
            rec.messages.push(crate::store::SessionMessage {
                id: "m1".into(),
                role: "user".into(),
                content: "Olá, tudo bem?".into(),
                created_at_ms: now_epoch_ms(),
                ..Default::default()
            });
            rec.messages.push(crate::store::SessionMessage {
                id: "m2".into(),
                role: "assistant".into(),
                content: "Tudo ótimo! Como posso ajudar?".into(),
                created_at_ms: now_epoch_ms(),
                worker: Some("codex-sub".into()),
                ..Default::default()
            });
            st.store.save_session(&rec).unwrap();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let roundtrip = |raw_req: String| {
                let st = st.clone();
                async move {
                    let srv = tokio::spawn(async move {
                        let (stream, _) = listener.accept().await.unwrap();
                        let _ = handle_connection(stream, st).await;
                        listener
                    });
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client.write_all(raw_req.as_bytes()).await.unwrap();
                    let mut buf = Vec::new();
                    client.read_to_end(&mut buf).await.unwrap();
                    let listener = srv.await.unwrap();
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
                    let status: u16 = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                    (listener, status, json)
                }
            };

            // 1. Token endpoint returns the per-launch token.
            let (listener, status, body) = roundtrip(format!(
                "GET /api/auth/token HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: http://127.0.0.1:{}\r\n\r\n",
                addr.port(),
                addr.port()
            ))
            .await;
            assert_eq!(status, 200);
            assert_eq!(body["token"], "tok_test_123456");

            // 2. GET /api/session?id=... with Bearer token returns the actual session + messages!
            let srv = tokio::spawn({
                let st = st.clone();
                async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    let _ = handle_connection(stream, st).await;
                }
            });
            let mut client = TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET /api/session?id={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: http://127.0.0.1:{}\r\nAuthorization: Bearer tok_test_123456\r\n\r\n",
                sid,
                addr.port(),
                addr.port()
            );
            client.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            client.read_to_end(&mut buf).await.unwrap();
            srv.await.unwrap();
            let text = String::from_utf8_lossy(&buf);
            let (head, raw_body) = text.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 200 OK"), "{}", head);
            let parsed: Value = serde_json::from_str(raw_body).unwrap();
            assert_eq!(parsed["ok"], true);
            assert_eq!(parsed["session"]["id"], sid);
            assert_eq!(parsed["session"]["messages"].as_array().unwrap().len(), 2);
            assert_eq!(parsed["session"]["messages"][0]["content"], "Olá, tudo bem?");
            assert_eq!(parsed["session"]["messages"][1]["content"], "Tudo ótimo! Como posso ajudar?");
            let _ = fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn setup_skip_marks_configured_without_disabling_existing_workers() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_srv_skip"));
            fs::create_dir_all(&dir).unwrap();
            let global = global_manifest_path();
            fs::create_dir_all(global.parent().unwrap()).unwrap();
            fs::write(
                &global,
                "workers:\n  codex-sub: {type: cli-bridge, command: codex}\nrouting:\n  default_chain: [codex-sub]\n",
            )
            .unwrap();
            let st = state(&dir);
            let (s, v) = call(&st, "POST", "/api/setup", json!({ "skip": true })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["needs_setup"], false);
            assert_eq!(v["skipped"], true);
            let m = st.manifest.read().await.clone();
            assert!(m.routing.configured);
            assert!(m.workers["codex-sub"].enabled);
            assert_eq!(m.routing.default_chain, ["codex-sub"]);
            let _ = fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn session_pin_fork_rewind_budget_and_image_attachment_apis_work() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_srv_p0"));
            fs::create_dir_all(&dir).unwrap();
            let st = state(&dir);

            // 1. Seed a 4-message session
            let mut sess = new_session(&dir, "Refactor auth", "default-coder");
            sess.messages = vec![
                SessionMessage { id: "m1".into(), role: "user".into(), content: "Step 1".into(), created_at_ms: 1, ..Default::default() },
                SessionMessage { id: "m2".into(), role: "assistant".into(), content: "Done 1".into(), created_at_ms: 2, ..Default::default() },
                SessionMessage { id: "m3".into(), role: "user".into(), content: "Step 2".into(), created_at_ms: 3, ..Default::default() },
                SessionMessage { id: "m4".into(), role: "assistant".into(), content: "Done 2".into(), created_at_ms: 4, ..Default::default() },
            ];
            st.store.save_session(&sess).unwrap();

            // 2. Pin session
            let (s, v) = call(&st, "POST", "/api/sessions/pin", json!({ "session_id": sess.id, "pinned": true })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["session"]["pinned"], true);

            // 3. Fork at m2
            let (s, v) = call(&st, "POST", "/api/sessions/fork", json!({ "session_id": sess.id, "message_id": "m2" })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["session"]["messages"].as_array().unwrap().len(), 2);
            assert!(v["session"]["title"].as_str().unwrap().contains("Refactor auth"));
            assert_ne!(v["session"]["id"], sess.id);

            // 4. Rewind original to m3 (removes m3 & m4, returns Step 2 prompt)
            let (s, v) = call(&st, "POST", "/api/sessions/rewind", json!({ "session_id": sess.id, "message_id": "m3", "restore_files": false })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["prompt"], "Step 2");
            assert_eq!(v["session"]["messages"].as_array().unwrap().len(), 2);

            // 5. Budget guardrail config (`max_session_usd`)
            let (s, v) = call(&st, "POST", "/api/config/routing", json!({ "max_session_usd": 3.5 })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(st.manifest.read().await.routing.max_session_usd, Some(3.5));

            // 6. Multimodal image upload (valid minimal 1x1 PNG) + safe image serving
            let tiny_png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
            let (s, v) = call(&st, "POST", "/api/attachments/upload", json!({ "filename": "screen.png", "data_base64": tiny_png_b64 })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["mime"], "image/png");
            let att_path = v["path"].as_str().unwrap();
            assert!(Path::new(att_path).exists());

            let _ = fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn hooks_crud_test_and_git_revert_commit_apis_work() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_srv_p1"));
            fs::create_dir_all(&dir).unwrap();
            // Initialize a mini git repo for revert/commit verification
            let git_ok = |args: &[&str]| {
                std_command("git").current_dir(&dir).args(args).output().unwrap().status.success()
            };
            assert!(git_ok(&["init"]));
            assert!(git_ok(&["config", "user.email", "test@sweat.dev"]));
            assert!(git_ok(&["config", "user.name", "Sweat Test"]));
            fs::write(dir.join("hello.txt"), "v1\n").unwrap();
            assert!(git_ok(&["add", "-A"]));
            assert!(git_ok(&["commit", "-m", "init"]));

            let st = state(&dir);

            // 1. Save, list, test, and delete a lifecycle hook
            let hook_cmd = if cfg!(windows) { "Write-Output 'hook-ok'" } else { "echo hook-ok" };
            let (s, v) = call(&st, "POST", "/api/config/hook", json!({
                "id": "demo-check",
                "event": "PostEdit",
                "matcher": "*.txt",
                "command": hook_cmd,
                "enabled": true
            })).await;
            assert_eq!(s, 200, "{}", v);

            let (s, v) = call(&st, "GET", "/api/config/hooks", Value::Null).await;
            assert_eq!(s, 200);
            assert_eq!(v["hooks"].as_array().unwrap().len(), 1);
            assert!(!v["presets"].as_array().unwrap().is_empty());

            let (s, v) = call(&st, "POST", "/api/hooks/test", json!({ "id": "demo-check" })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["ok"], true);
            assert!(v["execution"]["output"].as_str().unwrap().contains("hook-ok"));

            let (s, v) = call(&st, "DELETE", "/api/config/hook?id=demo-check", Value::Null).await;
            assert_eq!(s, 200, "{}", v);

            // 2. Revert single modified file
            fs::write(dir.join("hello.txt"), "dirty\n").unwrap();
            let (s, v) = call(&st, "POST", "/api/git/revert-file", json!({ "path": "hello.txt" })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(fs::read_to_string(dir.join("hello.txt")).unwrap().trim(), "v1");

            // 3. Commit new change
            fs::write(dir.join("hello.txt"), "v2\n").unwrap();
            let (s, v) = call(&st, "POST", "/api/git/commit", json!({ "message": "update hello" })).await;
            assert_eq!(s, 200, "{}", v);
            assert!(!v["commit"].as_str().unwrap().is_empty());

            let _ = fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn p3_memory_custom_commands_and_session_export_apis_work() {
        let _home = test_home();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(new_id("sweat_srv_p3"));
            fs::create_dir_all(&dir).unwrap();
            let st = state(&dir);

            // 1. Save & read persistent project memory
            let (s, v) = call(&st, "POST", "/api/memory", json!({
                "scope": "project",
                "mode": "replace",
                "content": "- Use cargo test --quiet before commits"
            })).await;
            assert_eq!(s, 200, "{}", v);
            assert!(v["memory"]["project_content"].as_str().unwrap().contains("cargo test --quiet"));

            let (s, v) = call(&st, "GET", "/api/memory", Value::Null).await;
            assert_eq!(s, 200, "{}", v);
            assert!(v["memory"]["project_content"].as_str().unwrap().contains("cargo test --quiet"));

            // 2. Save, list, and delete custom slash commands
            let (s, v) = call(&st, "POST", "/api/commands", json!({
                "scope": "project",
                "name": "sec-audit",
                "description": "Audit security",
                "body": "Audit $ARGUMENTS for OWASP vulnerabilities."
            })).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["command"]["command"], "/sec-audit");

            let (s, v) = call(&st, "GET", "/api/commands", Value::Null).await;
            assert_eq!(s, 200, "{}", v);
            assert!(v["commands"].as_array().unwrap().iter().any(|c| c["name"] == "sec-audit"));

            let (s, v) = call(&st, "DELETE", "/api/commands?scope=project&name=sec-audit", Value::Null).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["deleted"], true);

            // 3. Export a session as Markdown and JSON
            let mut sess = new_session(&dir, "Export Demo", "default-coder");
            sess.messages.push(SessionMessage {
                id: "m1".into(),
                role: "user".into(),
                content: "Explain the architecture".into(),
                ..Default::default()
            });
            st.store.save_session(&sess).unwrap();

            let (s, v) = call(&st, "GET", &format!("/api/session/export?id={}&format=md", sess.id), Value::Null).await;
            assert_eq!(s, 200, "{}", v);
            assert!(v["content"].as_str().unwrap().contains("# Export Demo"));
            assert!(v["content"].as_str().unwrap().contains("Explain the architecture"));

            let (s, v) = call(&st, "GET", &format!("/api/session/export?id={}&format=json", sess.id), Value::Null).await;
            assert_eq!(s, 200, "{}", v);
            assert_eq!(v["format"], "json");

            let _ = fs::remove_dir_all(dir);
        });
    }
}
