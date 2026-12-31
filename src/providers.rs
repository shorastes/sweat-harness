use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Once;
use std::time::{Duration, Instant};

use crate::cli_bridge::{is_read_only, run_cli_worker};
use crate::config::{resolve_worker_endpoint, HarnessManifest, RouterConfig, WorkerConfig};
use crate::permission::{Effect, Policy};
use crate::run_ctx::{Approver, Decision, RunCtx};
use crate::snapshot::capture_workspace_git_diff;
use crate::store::{
    new_id, now_epoch_ms, HarnessStore, ProbedRouterRecord, TelemetryEntry, WorkerAttempt,
};

/// Longest gap between two chunks of a streamed answer (reasoning models can stay silent a while).
const STREAM_IDLE: Duration = Duration::from_secs(300);
const ANTHROPIC_MAX_TOKENS: u64 = 8192;
/// Conversation text forwarded to a CLI worker, which has no memory of earlier turns.
const CLI_HISTORY_CHARS: usize = 60_000;

static CRYPTO_INIT: Once = Once::new();

pub fn build_http_client() -> Result<Client, String> {
    CRYPTO_INIT.call_once(|| {
        let _ = rustls_rustcrypto::provider().install_default();
    });
    Client::builder()
        .read_timeout(STREAM_IDLE)
        .connect_timeout(Duration::from_secs(12))
        .user_agent(concat!("sweat-harness/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {}", e))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[derive(PartialEq)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkerCallResult {
    pub succeeded: bool,
    pub rate_limited: bool,
    /// Stopped by the user; never retried and never handed to another worker.
    pub cancelled: bool,
    /// The user refused to let this worker run.
    pub denied: bool,
    pub http_status: u16,
    pub exit_code: i32,
    pub output: String,
    pub error_message: String,
    pub tool_calls: Vec<ParsedToolCall>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_saved_usd: f64,
    pub cost_usd: f64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailoverChainOutcome {
    pub succeeded: bool,
    pub cancelled: bool,
    pub denied: bool,
    pub saw_rate_limit: bool,
    pub winner_worker: String,
    pub winner_model: String,
    pub output: String,
    pub tool_calls: Vec<ParsedToolCall>,
    pub attempts: Vec<WorkerAttempt>,
    pub timeline: String,
    pub git_diff: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_saved_usd: f64,
    pub cost_usd: f64,
    pub last_error: String,
}

/// Zero-Cost Smart Probing (Part 2.2):
/// Probes `/v1/models`, `/models`, `/api/v1/models`, and `/api/tags` (Ollama) using GET metadata
/// endpoints so ZERO inference tokens or quota are consumed.
pub async fn probe_router(
    store: &HarnessStore,
    router_id: &str,
    router: &RouterConfig,
) -> ProbedRouterRecord {
    let started = Instant::now();
    let normalized = normalize_base(&router.base_url);
    let base = normalized.as_str();
    let api_key = if router.api_key_env.trim().is_empty() {
        None
    } else {
        crate::secrets::resolve(&router.api_key_env)
    };

    let client = match build_http_client() {
        Ok(c) => c,
        Err(e) => {
            return ProbedRouterRecord {
                router_id: router_id.to_string(),
                base_url: router.base_url.clone(),
                endpoint_used: String::new(),
                provider_format: "error".into(),
                models: router.manual_models.clone(),
                probed_at_ms: now_epoch_ms(),
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some(e),
            };
        }
    };

    // Build candidate metadata endpoints avoiding duplicate `/v1/v1`
    let base_no_v1 = base.strip_suffix("/v1").unwrap_or(base);
    let candidates = [
        (format!("{}/v1/models", base_no_v1), "openai"),
        (format!("{}/models", base), "openai"),
        (format!("{}/api/v1/models", base_no_v1), "openrouter"),
        (format!("{}/api/tags", base_no_v1), "ollama"),
    ];

    let mut last_err = String::new();
    for (url, format_tag) in &candidates {
        let mut req = client.get(url).timeout(Duration::from_secs(6));
        if let Some(ref key) = api_key {
            req = if base.contains("anthropic.com") {
                req.header("x-api-key", key)
                    .header("anthropic-version", "2023-06-01")
            } else {
                req.bearer_auth(key)
            };
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(json_val) = resp.json::<Value>().await {
                    let mut models = extract_model_ids(&json_val);
                    if models.is_empty() && *format_tag != "ollama" {
                        continue;
                    }
                    for m in &router.manual_models {
                        if !models.contains(m) {
                            models.push(m.clone());
                        }
                    }
                    let rec = ProbedRouterRecord {
                        router_id: router_id.to_string(),
                        base_url: router.base_url.clone(),
                        endpoint_used: url.clone(),
                        provider_format: (*format_tag).to_string(),
                        models,
                        probed_at_ms: now_epoch_ms(),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        error: None,
                    };
                    let _ = store.save_probed_router(rec.clone());
                    return rec;
                }
            }
            Ok(resp) => {
                let status = resp.status().as_u16();
                // An auth failure explains more than the 404s of the remaining guesses.
                if !last_err.contains("HTTP 401") && !last_err.contains("HTTP 403") {
                    last_err = format!("{} returned HTTP {}", url, status);
                }
            }
            Err(e) => {
                if last_err.is_empty() {
                    last_err = format!("{} failed: {}", url, e.without_url());
                }
            }
        }
    }

    let rec = ProbedRouterRecord {
        router_id: router_id.to_string(),
        base_url: router.base_url.clone(),
        endpoint_used: String::new(),
        provider_format: if router.manual_models.is_empty() {
            "unreachable".into()
        } else {
            "manual".into()
        },
        models: router.manual_models.clone(),
        probed_at_ms: now_epoch_ms(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        error: Some(if last_err.is_empty() {
            "no metadata endpoint responded".into()
        } else {
            last_err
        }),
    };
    let _ = store.save_probed_router(rec.clone());
    rec
}

fn has_version_segment(base: &str) -> bool {
    base.split('/').skip(3).any(|seg| {
        seg.len() >= 2 && seg.starts_with('v') && seg.as_bytes()[1].is_ascii_digit()
    })
}

/// Accepts whatever people paste as "base URL" (including full endpoint URLs).
pub fn normalize_base(url: &str) -> String {
    let mut b = url.trim().trim_end_matches('/');
    for suffix in ["/chat/completions", "/models", "/messages"] {
        b = b.strip_suffix(suffix).unwrap_or(b).trim_end_matches('/');
    }
    b.to_string()
}

fn chat_url(base: &str) -> String {
    let b = normalize_base(base);
    if has_version_segment(&b) {
        format!("{}/chat/completions", b)
    } else {
        format!("{}/v1/chat/completions", b)
    }
}

pub fn models_url(base: &str) -> String {
    let b = normalize_base(base);
    if has_version_segment(&b) {
        format!("{}/models", b)
    } else {
        format!("{}/v1/models", b)
    }
}

pub fn extract_model_ids(val: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    // OpenAI / OpenRouter: { "data": [{ "id": "..." }] }
    if let Some(arr) = val.get("data").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                ids.push(id.to_string());
            }
        }
    }
    // Ollama: { "models": [{ "name": "..." }] }
    if let Some(arr) = val.get("models").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(name) = item
                .get("name")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
            {
                if !ids.contains(&name.to_string()) {
                    ids.push(name.to_string());
                }
            }
        }
    }
    // Plain JSON array of strings or objects
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(s) = item.as_str() {
                ids.push(s.to_string());
            } else if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                ids.push(id.to_string());
            }
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// Hybrid Smart Routing heuristic (Part 2.5):
/// Mechanical tasks (commit messages, file listing, formatting, simple grep/status) route to local Ollama.
pub fn is_mechanical_task(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    if lower.len() > 420 {
        return false;
    }
    let mechanical_signals = [
        "commit message",
        "mensagem de commit",
        "git status",
        "list files",
        "listar arquivos",
        "format ",
        "formatar ",
        "lint ",
        "sort imports",
        "rename variable",
        "extract string",
        "summarize diff",
    ];
    let complex_signals = [
        "architect",
        "arquitetura",
        "refactor",
        "debug",
        "security",
        "race condition",
        "deadlock",
        "design ",
        "migrate",
    ];
    if complex_signals.iter().any(|s| lower.contains(s)) {
        return false;
    }
    mechanical_signals.iter().any(|s| lower.contains(s))
}

/// Architecture, debugging and other tasks worth the strongest worker.
pub fn is_architecture_task(prompt: &str) -> bool {
    let lower = prompt.to_lowercase();
    [
        "architect", "arquitet", "debug", "depur", "race condition", "deadlock", "root cause",
        "causa raiz", "design ", "projete", "migra", "trade-off", "segurança", "security",
        "por que falha", "why does", "refactor", "refator",
    ]
    .iter()
    .any(|s| lower.contains(s))
}

/// Only meaningful for failed calls: a successful answer may legitimately talk about HTTP 429.
pub fn detects_rate_limit_signal(http_status: u16, text: &str) -> bool {
    matches!(http_status, 429 | 402 | 529) || is_rate_limit_text(text)
}

pub fn is_rate_limit_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let patterns = [
        "rate limit",
        "rate_limit",
        "too many requests",
        "quota exceeded",
        "insufficient_quota",
        "credit balance",
        "payment required",
        "overloaded_error",
        "usage limit",
        "hit your limit",
        "out of credits",
        "resource_exhausted",
    ];
    patterns.iter().any(|p| lower.contains(p))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| matches!(w, "429" | "529"))
}

/// Resolves the ordered worker chain respecting Hybrid Smart Routing and optional override.
pub fn resolve_worker_chain(
    manifest: &HarnessManifest,
    prompt: &str,
    explicit_worker: Option<&str>,
    smart_route: bool,
) -> Vec<String> {
    if let Some(w) = explicit_worker {
        if !w.trim().is_empty() && manifest.workers.contains_key(w) {
            return vec![w.to_string()];
        }
    }
    let usable = |id: &String| manifest.workers.get(id).is_some_and(|w| w.enabled);
    let mut chain: Vec<String> = if manifest.routing.default_chain.is_empty() {
        manifest.workers.keys().filter(|id| usable(id)).cloned().collect()
    } else {
        manifest
            .routing
            .default_chain
            .iter()
            .filter(|id| usable(id))
            .cloned()
            .collect()
    };

    if smart_route && manifest.routing.smart_routing {
        let r = &manifest.routing;
        let chosen = if is_mechanical_task(prompt) {
            r.mechanical_worker.as_ref()
        } else if is_architecture_task(prompt) {
            r.architect_worker.as_ref()
        } else {
            r.code_worker.as_ref()
        };
        if let Some(id) = chosen.filter(|id| usable(id)) {
            chain.retain(|w| w != id);
            chain.insert(0, id.clone());
        }
    }
    chain
}

pub struct ChainRequest<'a> {
    pub system_prompt: &'a str,
    /// OpenAI wire format; converted per provider.
    pub messages: &'a [Value],
    pub tools: &'a [Value],
    pub explicit_worker: Option<&'a str>,
    pub smart_route: bool,
    /// The worker talks to the user and may hand work over to other agents.
    pub handoffs: bool,
}

/// Text appended after a failed attempt so the next worker continues instead of starting over.
fn handoff_note(last_error: &str, partial: &str, diff: &str) -> String {
    let mut note = format!(
        "<system-update kind=\"failover-handoff\">\nA previous worker stopped before finishing ({}). Continue the user's request below without redoing work that is already done.\n",
        last_error.chars().take(400).collect::<String>()
    );
    if !partial.trim().is_empty() {
        note.push_str(&format!("## Partial output\n{}\n", partial.trim()));
    }
    if !diff.trim().is_empty() {
        note.push_str(&format!("## Current workspace diff\n```diff\n{}\n```\n", diff));
    }
    note.push_str("</system-update>");
    note
}

/// Prepends the handoff to the last user message. Sending it as its own message would make it "the
/// prompt" for CLI workers, which would then never see the actual task.
fn attach_handoff(messages: &mut Vec<Value>, note: &str) {
    match messages.iter_mut().rev().find(|m| m["role"] == "user") {
        Some(m) => {
            let original = m["content"].as_str().unwrap_or("").to_string();
            m["content"] = json!(format!("{}\n\n{}", note, original));
        }
        None => messages.push(json!({ "role": "user", "content": note })),
    }
}

/// Executes a prompt across the configured worker chain with Auto-Failover & `git diff` Handoff (Part 2.4).
pub async fn execute_chain_with_failover(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    workdir: &Path,
    req: &ChainRequest<'_>,
) -> FailoverChainOutcome {
    let store = &ctx.store;
    let last_user_prompt = req
        .messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");

    let lead = crate::handoff::lead(manifest).filter(|_| req.handoffs);
    let mut chain =
        resolve_worker_chain(manifest, last_user_prompt, req.explicit_worker, req.smart_route && lead.is_none());
    if let Some(lead) = lead.filter(|_| req.explicit_worker.is_none_or(|w| w.trim().is_empty())) {
        chain.retain(|w| w != lead);
        chain.insert(0, lead.to_string());
    }
    let mut out = FailoverChainOutcome {
        succeeded: false,
        cancelled: false,
        denied: false,
        saw_rate_limit: false,
        winner_worker: String::new(),
        winner_model: String::new(),
        output: String::new(),
        tool_calls: Vec::new(),
        attempts: Vec::new(),
        timeline: String::new(),
        git_diff: String::new(),
        prompt_tokens: 0,
        completion_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_saved_usd: 0.0,
        cost_usd: 0.0,
        last_error: String::new(),
    };
    if let Some(w) = req.explicit_worker.filter(|w| !w.trim().is_empty()) {
        match manifest.workers.get(w) {
            None => {
                out.last_error = format!("worker '{}' não existe na configuração", w);
                return out;
            }
            Some(cfg) if !cfg.enabled => {
                out.last_error = format!("worker '{}' está desativado", w);
                return out;
            }
            _ => {}
        }
    }

    let mut partial = String::new();
    for (idx, worker_id) in chain.iter().enumerate() {
        let Some(worker) = manifest.workers.get(worker_id) else {
            continue;
        };
        let mut messages = req.messages.to_vec();
        if idx > 0 {
            if manifest.routing.failover.include_git_diff {
                out.git_diff = capture_workspace_git_diff(workdir, 24_576);
            }
            attach_handoff(
                &mut messages,
                &handoff_note(&out.last_error, &partial, &out.git_diff),
            );
        }

        ctx.attempt_started(worker_id, out.attempts.len() + 1);
        let mut res =
            execute_single_worker(ctx, manifest, worker_id, worker, workdir, req, &messages).await;
        // Retry the same worker only for transient API failures; a CLI may already have changed
        // files, so its failures go straight to the next worker with the diff attached.
        let mut retry = 0;
        while !res.succeeded
            && !worker.is_cli()
            && res.output.is_empty()
            && !res.rate_limited
            && (res.http_status >= 500 || res.http_status == 408 || res.is_transport_error())
            && retry < manifest.routing.failover.max_retries
            && !ctx.cancel.is_cancelled()
        {
            retry += 1;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(700 * u64::from(retry))) => {}
                _ = ctx.cancel.cancelled() => break,
            }
            res = execute_single_worker(ctx, manifest, worker_id, worker, workdir, req, &messages)
                .await;
        }

        let model_label = worker
            .model
            .clone()
            .filter(|m| !m.is_empty())
            .or_else(|| worker.command.clone())
            .unwrap_or_else(|| worker_id.clone());
        let next = chain.get(idx + 1);
        let failover_triggered = !res.succeeded && !res.cancelled && next.is_some();
        out.saw_rate_limit |= res.rate_limited;
        let status_label = if res.succeeded {
            "completed"
        } else if res.cancelled {
            "cancelled"
        } else if res.denied {
            "denied"
        } else if res.rate_limited {
            "limit"
        } else {
            "failed"
        };
        out.attempts.push(WorkerAttempt {
            attempt_index: (out.attempts.len() + 1) as u32,
            worker_id: worker_id.clone(),
            worker_type: worker.worker_type.clone(),
            model: model_label.clone(),
            status: status_label.to_string(),
            http_status: res.http_status,
            exit_code: res.exit_code,
            failover_triggered,
            error_message: res.error_message.clone(),
            partial_output: if res.succeeded {
                String::new()
            } else {
                res.output.clone()
            },
            elapsed_ms: res.elapsed_ms,
            prompt_tokens: res.prompt_tokens,
            completion_tokens: res.completion_tokens,
            cache_read_tokens: res.cache_read_tokens,
            cache_write_tokens: res.cache_write_tokens,
            cost_usd: res.cost_usd,
        });
        out.timeline = format_timeline(&out.attempts);
        out.prompt_tokens += res.prompt_tokens;
        out.completion_tokens += res.completion_tokens;
        out.cache_read_tokens += res.cache_read_tokens;
        out.cache_write_tokens += res.cache_write_tokens;
        out.cache_saved_usd += res.cache_saved_usd;
        out.cost_usd += res.cost_usd;

        if res.succeeded {
            out.succeeded = true;
            out.winner_worker = worker_id.clone();
            out.winner_model = model_label;
            out.output = res.output;
            out.tool_calls = res.tool_calls;
            out.last_error.clear();
            return out;
        }
        out.last_error = res.error_message;
        out.denied = res.denied;
        if res.cancelled || ctx.cancel.is_cancelled() {
            out.cancelled = true;
            out.output = res.output;
            return out;
        }
        if !res.output.trim().is_empty() {
            partial.push_str(&format!("\n[{}]: {}", worker_id, res.output));
        }
        if let Some(next) = next {
            store.record_telemetry(TelemetryEntry {
                id: new_id("tel"),
                ts_ms: now_epoch_ms(),
                session_id: ctx.session_id.clone(),
                category: "failover".into(),
                name: worker_id.clone(),
                status: status_label.into(),
                elapsed_ms: res.elapsed_ms,
                tokens: res.prompt_tokens + res.completion_tokens,
                detail: format!("Handoff to {}: {}", next, out.last_error),
            });
            ctx.failover(worker_id, next, &out.last_error);
        }
    }

    out.output = partial.trim().to_string();
    if out.attempts.is_empty() && out.last_error.is_empty() {
        out.last_error =
            "nenhum worker ativo: ative um CLI ou configure uma API em Configurações".into();
    }
    out
}

pub fn format_timeline(attempts: &[WorkerAttempt]) -> String {
    attempts
        .iter()
        .map(|a| format!("{} [{}]", a.worker_id, a.status))
        .collect::<Vec<_>>()
        .join(" -> ")
}

impl WorkerCallResult {
    fn fail(message: impl Into<String>) -> Self {
        Self {
            exit_code: 1,
            error_message: message.into(),
            ..Default::default()
        }
    }

    fn is_transport_error(&self) -> bool {
        self.http_status == 0 && self.error_message.starts_with("falha de rede")
    }
}

fn message_text_for_cli(m: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    match &m["content"] {
        Value::String(s) => {
            if !s.trim().is_empty() {
                parts.push(s.clone());
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(t) = item["text"].as_str() {
                    if !t.trim().is_empty() {
                        parts.push(t.to_string());
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(imgs) = m["_sweat_images"].as_array() {
        for img in imgs.iter().filter_map(|v| v.as_str()) {
            parts.push(format!("[Attached image file: {}]", img));
        }
    }
    parts.join("\n")
}

/// Flattens the conversation for a CLI, which starts every run without memory.
fn render_cli_prompt(system_prompt: &str, messages: &[Value]) -> String {
    let last_user = messages.iter().rposition(|m| m["role"] == "user");
    let mut history: Vec<String> = Vec::new();
    let mut used = 0usize;
    let earlier = &messages[..last_user.unwrap_or(0)];
    for m in earlier.iter().rev() {
        let text = message_text_for_cli(m);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let clipped: String = text.chars().take(8_000).collect();
        used += clipped.len();
        if used > CLI_HISTORY_CHARS {
            history.push("[earlier turns omitted]".into());
            break;
        }
        history.push(format!("[{}]\n{}", m["role"].as_str().unwrap_or("user"), clipped));
    }
    history.reverse();
    let mut out = String::new();
    if !system_prompt.trim().is_empty() {
        out.push_str(&format!("<system>\n{}\n</system>\n\n", system_prompt.trim()));
    }
    if !history.is_empty() {
        out.push_str(&format!(
            "<conversation-history>\n{}\n</conversation-history>\n\n",
            history.join("\n\n")
        ));
    }
    if let Some(i) = last_user {
        out.push_str(&message_text_for_cli(&messages[i]));
        for m in &messages[i + 1..] {
            let t = message_text_for_cli(m);
            if !t.trim().is_empty() {
                out.push_str(&format!("\n\n[{}]\n{}", m["role"].as_str().unwrap_or("tool"), t));
            }
        }
        if messages.last().is_some_and(|m| m["role"] == "tool") {
            out.push_str("\n\n[system]\nThe work you handed over is back (see [tool] above). Continue the request from there; do not hand the same task over again unless it failed for a reason you can fix.");
        }
    }
    out
}

async fn execute_single_worker(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    worker_id: &str,
    worker: &WorkerConfig,
    workdir: &Path,
    req: &ChainRequest<'_>,
    messages: &[Value],
) -> WorkerCallResult {
    if worker.is_cli() {
        if let Err(denied) = approve_cli_launch(ctx, manifest, worker_id, worker, workdir).await {
            return *denied;
        }
        let protocol = if req.handoffs { crate::handoff::protocol_with_store(manifest, Some(&ctx.store), worker_id) } else { None };
        let Some(protocol) = protocol else {
            let prompt = render_cli_prompt(req.system_prompt, messages);
            return run_cli_worker(ctx, worker_id, worker, workdir, &prompt).await;
        };
        let system = format!("{}\n\n{}", req.system_prompt, protocol);
        let mut res = run_cli_worker(ctx, worker_id, worker, workdir, &render_cli_prompt(&system, messages)).await;
        if res.succeeded {
            (res.output, res.tool_calls) = crate::handoff::extract(&res.output);
        }
        res
    } else {
        tokio::select! {
            r = execute_api_worker(ctx, manifest, worker_id, worker, req, messages) => r,
            _ = ctx.cancel.cancelled() => WorkerCallResult {
                cancelled: true,
                ..WorkerCallResult::fail("cancelado pelo usuário")
            },
        }
    }
}

/// CLIs run their own tools, out of reach of the harness policy, so in "Ask" mode the launch
/// itself is what needs approval. Without anyone to ask, the CLI's own sandbox is the only gate.
async fn approve_cli_launch(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    worker_id: &str,
    worker: &WorkerConfig,
    workdir: &Path,
) -> Result<(), Box<WorkerCallResult>> {
    let policy = Policy::from_config(&manifest.permissions, &ctx.store.load_approvals());
    let denied = |msg: String| {
        Box::new(WorkerCallResult {
            denied: true,
            ..WorkerCallResult::fail(msg)
        })
    };
    match policy.evaluate("cli_worker", worker_id) {
        Effect::Deny => return Err(denied(format!("a política de permissões bloqueia '{}'", worker_id))),
        Effect::Allow => return Ok(()),
        Effect::Ask => {}
    }
    if ctx.turbo || is_read_only(worker, ctx.read_only) || matches!(ctx.approver, Approver::None) {
        return Ok(());
    }
    let detail = format!(
        "{} vai trabalhar em {} e pode alterar arquivos e executar comandos com as próprias permissões.",
        worker.command.as_deref().unwrap_or(worker_id),
        workdir.display()
    );
    match ctx.ask("cli_worker", worker_id, &detail).await {
        Decision::Deny if ctx.cancel.is_cancelled() => Err(Box::new(WorkerCallResult {
            cancelled: true,
            ..WorkerCallResult::fail("cancelado pelo usuário")
        })),
        Decision::Deny => Err(denied(format!("você negou a execução de '{}'", worker_id))),
        _ => Ok(()),
    }
}

/// Incremental `data:` extractor; events may be split across network chunks.
#[derive(Default)]
struct SseBuffer {
    buf: Vec<u8>,
}

impl SseBuffer {
    fn feed(&mut self, chunk: &[u8]) -> Vec<Value> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            if let Some(data) = line.trim().strip_prefix("data:") {
                if let Ok(v) = serde_json::from_str(data.trim()) {
                    out.push(v);
                }
            }
        }
        out
    }
}

#[derive(Default)]
struct StreamState {
    text: String,
    /// Keyed by the provider's block index: (id, name, raw JSON arguments).
    tools: std::collections::BTreeMap<u64, (String, String, String)>,
    prompt_tokens: u64,
    completion_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    provider_cost_usd: Option<f64>,
    error: Option<String>,
    finished: bool,
}

impl StreamState {
    fn openai(&mut self, v: &Value) -> Option<String> {
        if !v["error"].is_null() {
            self.error = Some(api_error_text(v));
            return None;
        }
        if let Some(n) = v["usage"]["prompt_tokens"].as_u64() {
            self.prompt_tokens = n;
            self.completion_tokens = v["usage"]["completion_tokens"].as_u64().unwrap_or(0);
            if let Some(cached) = v["usage"]["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or_else(|| v["usage"]["cache_read_input_tokens"].as_u64())
            {
                self.cache_read_tokens = cached;
            }
            if let Some(cw) = v["usage"]["cache_creation_input_tokens"].as_u64() {
                self.cache_write_tokens = cw;
            }
        }
        if let Some(c) = v["usage"]["cost"].as_f64().or_else(|| v["usage"]["total_cost"].as_f64()) {
            self.provider_cost_usd = Some(c);
        }
        let choice = &v["choices"][0];
        if choice["finish_reason"].is_string() {
            self.finished = true;
        }
        // Providers that ignore `stream: true` answer with a complete `message`.
        let delta = if choice["delta"].is_object() {
            &choice["delta"]
        } else {
            &choice["message"]
        };
        for (i, tc) in delta["tool_calls"].as_array().into_iter().flatten().enumerate() {
            let idx = tc["index"].as_u64().unwrap_or(i as u64);
            let slot = self.tools.entry(idx).or_default();
            if let Some(id) = tc["id"].as_str().filter(|s| !s.is_empty()) {
                slot.0 = id.into();
            }
            if let Some(name) = tc["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                slot.1 = name.into();
            }
            match &tc["function"]["arguments"] {
                Value::String(s) => slot.2.push_str(s),
                Value::Object(_) => slot.2 = tc["function"]["arguments"].to_string(),
                _ => {}
            }
        }
        delta["content"].as_str().map(str::to_string)
    }

    fn anthropic(&mut self, v: &Value) -> Option<String> {
        let idx = v["index"].as_u64().unwrap_or(0);
        match v["type"].as_str().unwrap_or("") {
            "message_start" => {
                let u = &v["message"]["usage"];
                let raw_in = u["input_tokens"].as_u64().unwrap_or(0);
                let cache_read = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
                let cache_write = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                self.cache_read_tokens = cache_read;
                self.cache_write_tokens = cache_write;
                self.prompt_tokens = raw_in + cache_read + cache_write;
            }
            "content_block_start" if v["content_block"]["type"] == "tool_use" => {
                self.tools.insert(
                    idx,
                    (
                        v["content_block"]["id"].as_str().unwrap_or("").into(),
                        v["content_block"]["name"].as_str().unwrap_or("").into(),
                        String::new(),
                    ),
                );
            }
            "content_block_delta" => {
                if let Some(t) = v["delta"]["text"].as_str() {
                    return Some(t.to_string());
                }
                if let (Some(j), Some(slot)) =
                    (v["delta"]["partial_json"].as_str(), self.tools.get_mut(&idx))
                {
                    slot.2.push_str(j);
                }
            }
            "message_delta" => {
                self.completion_tokens = v["usage"]["output_tokens"].as_u64().unwrap_or(0)
            }
            "message_stop" => self.finished = true,
            "error" => self.error = Some(api_error_text(v)),
            _ => {}
        }
        None
    }

    fn tool_calls(&self) -> Vec<ParsedToolCall> {
        self.tools
            .values()
            .filter(|(_, name, _)| !name.is_empty())
            .map(|(id, name, args)| ParsedToolCall {
                id: if id.is_empty() { new_id("call") } else { id.clone() },
                name: name.clone(),
                arguments: serde_json::from_str(args).unwrap_or_else(|_| json!({})),
            })
            .collect()
    }
}

fn api_error_text(v: &Value) -> String {
    v["error"]["message"]
        .as_str()
        .or_else(|| v["error"].as_str())
        .or_else(|| v["message"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| v.to_string())
        .chars()
        .take(500)
        .collect()
}

/// Strips internal `_sweat_*` metadata fields before sending messages over the OpenAI wire format.
fn strip_internal_wire_fields(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let mut copy = m.clone();
            if let Some(obj) = copy.as_object_mut() {
                obj.remove("_sweat_images");
            }
            copy
        })
        .collect()
}

/// Converts OpenAI-style multimodal content blocks (text + data-URI image_url) into Anthropic blocks.
fn openai_content_to_anthropic_blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) => {
            if s.trim().is_empty() {
                vec![]
            } else {
                vec![json!({ "type": "text", "text": s })]
            }
        }
        Value::Array(arr) => {
            let mut blocks = Vec::new();
            for item in arr {
                match item["type"].as_str().unwrap_or("") {
                    "text" => {
                        if let Some(t) = item["text"].as_str().filter(|t| !t.trim().is_empty()) {
                            blocks.push(json!({ "type": "text", "text": t }));
                        }
                    }
                    "image_url" => {
                        if let Some(url) = item["image_url"]["url"].as_str() {
                            if let Some(rest) = url.strip_prefix("data:") {
                                if let Some((mime_part, b64)) = rest.split_once(";base64,") {
                                    blocks.push(json!({
                                        "type": "image",
                                        "source": {
                                            "type": "base64",
                                            "media_type": mime_part,
                                            "data": b64
                                        }
                                    }));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            blocks
        }
        _ => vec![],
    }
}

/// OpenAI-format transcript -> Anthropic Messages (tool results become user content blocks and
/// consecutive same-role messages are merged, as the API requires alternation).
/// Adds an ephemeral `cache_control` breakpoint on the latest user turn to maximize prompt cache hits.
fn to_anthropic_messages(messages: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in messages {
        let text = m["content"].as_str().unwrap_or("");
        let (role, blocks): (&str, Vec<Value>) = match m["role"].as_str().unwrap_or("user") {
            "assistant" => {
                let mut b = Vec::new();
                if !text.trim().is_empty() {
                    b.push(json!({ "type": "text", "text": text }));
                }
                for tc in m["tool_calls"].as_array().into_iter().flatten() {
                    let args = tc["function"]["arguments"].as_str().unwrap_or("{}");
                    b.push(json!({
                        "type": "tool_use", "id": tc["id"], "name": tc["function"]["name"],
                        "input": serde_json::from_str::<Value>(args).unwrap_or_else(|_| json!({}))
                    }));
                }
                ("assistant", b)
            }
            "tool" => (
                "user",
                vec![json!({ "type": "tool_result", "tool_use_id": m["tool_call_id"], "content": text })],
            ),
            _ => ("user", openai_content_to_anthropic_blocks(&m["content"])),
        };
        if blocks.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last["role"] == role => {
                if let Some(arr) = last["content"].as_array_mut() {
                    arr.extend(blocks);
                }
            }
            _ => out.push(json!({ "role": role, "content": blocks })),
        }
    }
    // Place an ephemeral cache breakpoint on the latest user message's last block (Anthropic caches
    // the entire prefix: tools -> system -> messages up to this breakpoint).
    if let Some(last_user) = out.iter_mut().rev().find(|m| m["role"] == "user") {
        if let Some(last_block) = last_user["content"].as_array_mut().and_then(|a| a.last_mut()) {
            if let Some(obj) = last_block.as_object_mut() {
                obj.insert("cache_control".into(), json!({ "type": "ephemeral" }));
            }
        }
    }
    out
}

fn build_api_body(
    anthropic: bool,
    base_url: &str,
    model: &str,
    req: &ChainRequest<'_>,
    messages: &[Value],
    usage_option: bool,
    cache_key: Option<&str>,
) -> Value {
    if anthropic {
        let mut body = json!({
            "model": model, "max_tokens": ANTHROPIC_MAX_TOKENS, "stream": true,
            "messages": to_anthropic_messages(messages),
        });
        if !req.system_prompt.trim().is_empty() {
            body["system"] = json!([{
                "type": "text",
                "text": req.system_prompt,
                "cache_control": { "type": "ephemeral" }
            }]);
        }
        if !req.tools.is_empty() {
            let mut tools_arr: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t["function"]["name"],
                        "description": t["function"]["description"],
                        "input_schema": t["function"]["parameters"]
                    })
                })
                .collect();
            if let Some(last) = tools_arr.last_mut().and_then(|v| v.as_object_mut()) {
                last.insert("cache_control".into(), json!({ "type": "ephemeral" }));
            }
            body["tools"] = Value::Array(tools_arr);
        }
        return body;
    }
    let mut full = Vec::new();
    if !req.system_prompt.trim().is_empty() {
        // OpenRouter passes Anthropic cache_control through on structured system content blocks for Claude models.
        if base_url.contains("openrouter.ai") && model.to_ascii_lowercase().contains("claude") {
            full.push(json!({
                "role": "system",
                "content": [{
                    "type": "text",
                    "text": req.system_prompt,
                    "cache_control": { "type": "ephemeral" }
                }]
            }));
        } else {
            full.push(json!({ "role": "system", "content": req.system_prompt }));
        }
    }
    full.extend(strip_internal_wire_fields(messages));
    let mut body = json!({ "model": model, "messages": full, "stream": true });
    if usage_option {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if base_url.contains("api.openai.com") {
        if let Some(k) = cache_key.filter(|k| !k.trim().is_empty()) {
            body["prompt_cache_key"] = json!(format!("sweat:{}", k));
        }
    }
    if !req.tools.is_empty() {
        body["tools"] = json!(req.tools);
    }
    body
}

/// Explicit model, else the first one the router is known to serve.
fn pick_model(ctx: &RunCtx, manifest: &HarnessManifest, worker: &WorkerConfig) -> Option<String> {
    if let Some(m) = worker.model.as_ref().filter(|m| !m.trim().is_empty()) {
        return Some(m.clone());
    }
    let rid = worker.router.as_ref()?;
    manifest
        .routers
        .get(rid)
        .and_then(|r| r.manual_models.first().cloned())
        .or_else(|| ctx.store.load_probed_routers().get(rid)?.models.first().cloned())
}

async fn execute_api_worker(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    worker_id: &str,
    worker: &WorkerConfig,
    req: &ChainRequest<'_>,
    messages: &[Value],
) -> WorkerCallResult {
    let started = Instant::now();
    let (base_url, key_name) = resolve_worker_endpoint(manifest, worker);
    let Some(base_url) = base_url.filter(|b| !b.trim().is_empty()) else {
        return WorkerCallResult::fail(format!("worker '{}' sem router nem base_url", worker_id));
    };
    let api_key = match key_name.filter(|k| !k.trim().is_empty()) {
        Some(name) => match crate::secrets::require(&name) {
            Ok(k) => Some(k),
            Err(e) => return WorkerCallResult::fail(e),
        },
        None => None,
    };
    let Some(model) = pick_model(ctx, manifest, worker) else {
        return WorkerCallResult::fail(format!("escolha um modelo para o worker '{}'", worker_id));
    };
    let anthropic = worker
        .protocol
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(|p| p.eq_ignore_ascii_case("anthropic"))
        .unwrap_or_else(|| base_url.contains("anthropic.com"));
    let client = match build_http_client() {
        Ok(c) => c,
        Err(e) => return WorkerCallResult::fail(e),
    };
    let url = if anthropic {
        let b = normalize_base(&base_url);
        if has_version_segment(&b) {
            format!("{}/messages", b)
        } else {
            format!("{}/v1/messages", b)
        }
    } else {
        chat_url(&base_url)
    };

    let mut usage_option = true;
    let mut send_cache_key = true;
    loop {
        let body = build_api_body(
            anthropic,
            &base_url,
            &model,
            req,
            messages,
            usage_option,
            if send_cache_key { ctx.session_id.as_deref() } else { None },
        );
        let mut http = client.post(&url).json(&body);
        if anthropic {
            http = http.header("anthropic-version", "2023-06-01");
            if let Some(k) = &api_key {
                http = http.header("x-api-key", k);
            }
        } else if let Some(k) = &api_key {
            http = http.bearer_auth(k);
        }
        let mut resp = match http.send().await {
            Ok(r) => r,
            Err(e) => {
                return WorkerCallResult {
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    ..WorkerCallResult::fail(format!("falha de rede em {}: {}", url, e.without_url()))
                }
            }
        };
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let raw = resp.text().await.unwrap_or_default();
            // Some OpenAI-compatible servers reject optional stream/cache flags.
            if status == 400 && usage_option && !anthropic && raw.contains("stream_options") {
                usage_option = false;
                continue;
            }
            if status == 400 && send_cache_key && !anthropic && raw.contains("prompt_cache_key") {
                send_cache_key = false;
                continue;
            }
            let detail = serde_json::from_str::<Value>(&raw)
                .map(|v| api_error_text(&v))
                .unwrap_or_else(|_| raw.chars().take(300).collect());
            return WorkerCallResult {
                rate_limited: detects_rate_limit_signal(status, &raw),
                http_status: status,
                elapsed_ms: started.elapsed().as_millis() as u64,
                ..WorkerCallResult::fail(format!("HTTP {}: {}", status, detail))
            };
        }

        let is_sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("event-stream"));
        let mut st = StreamState::default();
        if is_sse {
            let mut sse = SseBuffer::default();
            loop {
                let chunk = match resp.chunk().await {
                    Ok(Some(c)) => c,
                    Ok(None) => break,
                    Err(e) => {
                        if !st.finished {
                            st.error = Some(format!("falha de rede no streaming: {}", e.without_url()));
                        }
                        break;
                    }
                };
                for v in sse.feed(&chunk) {
                    let delta = if anthropic { st.anthropic(&v) } else { st.openai(&v) };
                    if let Some(t) = delta {
                        st.text.push_str(&t);
                        ctx.delta(&t);
                    }
                }
            }
        } else {
            let raw = resp.text().await.unwrap_or_default();
            let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            if anthropic {
                for (i, b) in v["content"].as_array().into_iter().flatten().enumerate() {
                    if let Some(t) = b["text"].as_str() {
                        st.text.push_str(t);
                    } else if b["type"] == "tool_use" {
                        st.tools.insert(
                            i as u64,
                            (
                                b["id"].as_str().unwrap_or("").into(),
                                b["name"].as_str().unwrap_or("").into(),
                                b["input"].to_string(),
                            ),
                        );
                    }
                }
                let raw_in = v["usage"]["input_tokens"].as_u64().unwrap_or(0);
                let cr = v["usage"]["cache_read_input_tokens"].as_u64().unwrap_or(0);
                let cw = v["usage"]["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                st.cache_read_tokens = cr;
                st.cache_write_tokens = cw;
                st.prompt_tokens = raw_in + cr + cw;
                st.completion_tokens = v["usage"]["output_tokens"].as_u64().unwrap_or(0);
            } else if let Some(t) = st.openai(&v) {
                st.text = t;
            }
            ctx.delta(&st.text);
        }

        let mut tool_calls = st.tool_calls();
        // Fallback for local LLMs (Qwen / Hermes / Ollama / LM Studio) that emit
        // `<tool_call>{"name":"read","arguments":{...}}</tool_call>` as plain text instead of OpenAI tool_calls.
        if tool_calls.is_empty() && st.text.contains("<tool_call>") {
            let (cleaned, parsed) = extract_xml_tool_calls(&st.text);
            if !parsed.is_empty() {
                st.text = cleaned;
                tool_calls = parsed;
            }
        }
        let cost = crate::pricing::compute_cost_with_cache(
            &worker.worker_type,
            &model,
            st.prompt_tokens,
            st.cache_read_tokens,
            st.cache_write_tokens,
            st.completion_tokens,
            st.provider_cost_usd,
        );
        let mut res = WorkerCallResult {
            http_status: status,
            prompt_tokens: st.prompt_tokens,
            completion_tokens: st.completion_tokens,
            cache_read_tokens: st.cache_read_tokens,
            cache_write_tokens: st.cache_write_tokens,
            cache_saved_usd: cost.saved_usd,
            cost_usd: cost.usd,
            elapsed_ms: started.elapsed().as_millis() as u64,
            ..Default::default()
        };
        if let Some(e) = st.error {
            res.rate_limited = is_rate_limit_text(&e);
            res.exit_code = 1;
            res.error_message = e;
        } else if st.text.trim().is_empty() && tool_calls.is_empty() {
            res.exit_code = 1;
            res.error_message = format!("{} respondeu sem conteúdo", model);
        } else {
            res.succeeded = true;
            res.tool_calls = tool_calls;
        }
        res.output = st.text;
        return res;
    }
}

/// Well-known local LLM servers, in the order they are probed. A running server is enough:
/// no CLI has to be installed for the app to offer it as a worker.
pub const LOCAL_LLM_SERVERS: &[(&str, &str, &str)] = &[
    ("ollama", "Ollama", "http://127.0.0.1:11434/v1"),
    ("lmstudio", "LM Studio", "http://127.0.0.1:1234/v1"),
    ("llamacpp", "llama.cpp server", "http://127.0.0.1:8080/v1"),
    ("vllm", "vLLM", "http://127.0.0.1:8000/v1"),
    ("textgen", "text-generation-webui", "http://127.0.0.1:5000/v1"),
    ("kobold", "KoboldCpp", "http://127.0.0.1:5001/v1"),
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalLlm {
    pub kind: String,
    pub label: String,
    pub base_url: String,
    pub up: bool,
    pub models: Vec<String>,
    pub error: String,
}

/// Probes the well-known local LLM servers (Ollama, LM Studio, llama.cpp, vLLM…) on the default
/// ports. Nothing is installed: a server that is not listening simply reports `up: false`.
pub async fn detect_local_llms() -> Vec<LocalLlm> {
    let client = match build_http_client() {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let checks = LOCAL_LLM_SERVERS.iter().map(|(kind, label, url)| {
        let client = client.clone();
        let (kind, label, url) = (kind.to_string(), label.to_string(), url.to_string());
        async move { probe_local_llm(&client, &kind, &label, &url).await }
    });
    futures_join_all(checks).await
}

async fn futures_join_all<F: std::future::Future<Output = LocalLlm> + Send + 'static>(
    futures: impl IntoIterator<Item = F>,
) -> Vec<LocalLlm> {
    let mut set = Vec::new();
    for f in futures {
        set.push(tokio::spawn(f));
    }
    let mut out = Vec::new();
    for h in set {
        if let Ok(v) = h.await {
            out.push(v);
        }
    }
    out
}

/// Parses Qwen/Hermes-style `<tool_call>{"name":"...","arguments":{...}}</tool_call>` blocks
/// emitted as plain text by local LLM servers that do not expose native OpenAI tool_calls.
pub fn extract_xml_tool_calls(raw: &str) -> (String, Vec<ParsedToolCall>) {
    const OPEN: &str = "<tool_call>";
    const CLOSE: &str = "</tool_call>";
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find(OPEN) {
        let body = &rest[start + OPEN.len()..];
        let Some(end) = body.find(CLOSE) else { break };
        text.push_str(&rest[..start]);
        let inner = body[..end].trim().trim_start_matches("```json").trim_matches('`').trim();
        if let Ok(v) = serde_json::from_str::<Value>(inner) {
            if let Some(name) = v["name"].as_str().filter(|s| !s.is_empty()) {
                let arguments = if v["arguments"].is_object() {
                    v["arguments"].clone()
                } else if let Some(s) = v["arguments"].as_str() {
                    serde_json::from_str(s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({})
                };
                calls.push(ParsedToolCall {
                    id: new_id("call"),
                    name: name.to_string(),
                    arguments,
                });
            } else {
                text.push_str(&rest[start..start + OPEN.len() + end + CLOSE.len()]);
            }
        } else {
            text.push_str(&rest[start..start + OPEN.len() + end + CLOSE.len()]);
        }
        rest = &body[end + CLOSE.len()..];
    }
    text.push_str(rest);
    (text.trim().to_string(), calls)
}

async fn probe_local_llm(client: &Client, kind: &str, label: &str, base_url: &str) -> LocalLlm {
    let mut result = LocalLlm {
        kind: kind.to_string(),
        label: label.to_string(),
        base_url: base_url.to_string(),
        up: false,
        models: Vec::new(),
        error: String::new(),
    };
    let base_no_v1 = base_url.trim_end_matches("/v1");
    // Ollama's own tag list is the canonical one; other servers speak OpenAI's /v1/models.
    let urls = if kind == "ollama" {
        vec![format!("{}/api/tags", base_no_v1), format!("{}/v1/models", base_no_v1)]
    } else {
        vec![format!("{}/v1/models", base_no_v1)]
    };
    for url in urls {
        match client.get(&url).timeout(Duration::from_millis(900)).send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(v) = resp.json::<Value>().await {
                    let models = extract_model_ids(&v);
                    result.up = true;
                    if !models.is_empty() {
                        result.models = models;
                        result.error.clear();
                        return result;
                    }
                }
            }
            Ok(resp) => {
                if result.error.is_empty() {
                    result.error = format!("HTTP {}", resp.status().as_u16());
                }
            }
            Err(e) => {
                if result.error.is_empty() {
                    result.error = if e.is_connect() { "não está rodando".into() } else { e.to_string() };
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_llm_probe_reads_openai_and_ollama_model_lists() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = if req.contains("/api/tags") {
                    r#"{"models":[{"name":"llama3.2:3b"}]}"#
                } else if req.contains("/v1/models") {
                    r#"{"data":[{"id":"qwen2.5-7b-instruct"}]}"#
                } else {
                    "{}"
                };
                let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let client = build_http_client().unwrap();
        let openai = probe_local_llm(&client, "lmstudio", "LM Studio", &format!("http://{}/v1", addr)).await;
        assert!(openai.up && openai.models == vec!["qwen2.5-7b-instruct".to_string()], "{:?}", openai);
        let ollama = probe_local_llm(&client, "ollama", "Ollama", &format!("http://{}/v1", addr)).await;
        assert!(ollama.up && ollama.models == vec!["llama3.2:3b".to_string()], "{:?}", ollama);
        // A port nobody listens on is simply "down", never an error surfaced to the user.
        let dead = probe_local_llm(&client, "vllm", "vLLM", "http://127.0.0.1:9/v1").await;
        assert!(!dead.up);
        assert_eq!(LOCAL_LLM_SERVERS.len(), 6);
    }

    #[test]
    fn extracts_openai_and_ollama_models() {
        let openai = json!({"data": [{"id": "deepseek/deepseek-chat"}, {"id": "anthropic/claude-sonnet-4"}]});
        assert_eq!(extract_model_ids(&openai).len(), 2);

        let ollama = json!({"models": [{"name": "qwen2.5-coder:14b"}, {"name": "llama3.2:latest"}]});
        let ids = extract_model_ids(&ollama);
        assert!(ids.contains(&"qwen2.5-coder:14b".to_string()));
    }

    #[test]
    fn hybrid_smart_routing_distinguishes_mechanical_vs_architectural() {
        assert!(is_mechanical_task("Write a short commit message for these staged files"));
        assert!(!is_mechanical_task("Design a distributed failover architecture and fix race condition"));
    }

    #[test]
    fn rate_limit_detector_catches_429_402_529_and_cli_messages() {
        assert!(detects_rate_limit_signal(429, ""));
        assert!(detects_rate_limit_signal(402, ""));
        assert!(detects_rate_limit_signal(529, ""));
        assert!(detects_rate_limit_signal(0, "Error: Claude usage limit exceeded"));
        assert!(detects_rate_limit_signal(0, "server said 429."));
        assert!(!detects_rate_limit_signal(500, "request 14290 failed"));
    }

    #[test]
    fn urls_accept_whatever_users_paste() {
        assert_eq!(chat_url("https://openrouter.ai/api/v1"), "https://openrouter.ai/api/v1/chat/completions");
        assert_eq!(chat_url("https://x.ai/api/v1/models"), "https://x.ai/api/v1/chat/completions");
        assert_eq!(chat_url("http://localhost:11434"), "http://localhost:11434/v1/chat/completions");
        assert_eq!(
            chat_url("https://generativelanguage.googleapis.com/v1beta/openai/"),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        assert_eq!(models_url("https://api.deepseek.com"), "https://api.deepseek.com/v1/models");
    }

    #[test]
    fn roles_pick_the_first_worker_and_disabled_ones_are_skipped() {
        let mut m = HarnessManifest::default();
        for id in ["a", "b", "c", "off"] {
            m.workers.insert(id.into(), WorkerConfig { enabled: id != "off", ..Default::default() });
        }
        m.routing.default_chain = ["a", "off", "b", "c"].map(String::from).to_vec();
        m.routing.code_worker = Some("b".into());
        m.routing.architect_worker = Some("c".into());
        m.routing.mechanical_worker = Some("off".into());
        let chain = |p: &str| resolve_worker_chain(&m, p, None, true);
        assert_eq!(chain("adicione um botão"), ["b", "a", "c"]);
        assert_eq!(chain("Debug this deadlock"), ["c", "a", "b"]);
        assert_eq!(chain("git status"), ["a", "b", "c"]);
        assert_eq!(resolve_worker_chain(&m, "x", None, false), ["a", "b", "c"]);
    }

    #[test]
    fn handoff_keeps_the_original_task_for_cli_workers() {
        let mut msgs = vec![
            json!({"role":"user","content":"primeira"}),
            json!({"role":"assistant","content":"feito"}),
            json!({"role":"user","content":"TAREFA"}),
        ];
        attach_handoff(&mut msgs, &handoff_note("quota", "metade", "+linha"));
        let p = render_cli_prompt("SYS", &msgs);
        for part in ["SYS", "primeira", "feito", "metade", "+linha", "TAREFA"] {
            assert!(p.contains(part), "{part}");
        }
        assert!(p.ends_with("TAREFA"));
    }

    #[test]
    fn sse_survives_chunk_boundaries_and_collects_tool_calls() {
        let mut b = SseBuffer::default();
        let mut st = StreamState::default();
        let raw = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"olá\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\"a\\\"}\"}}]}}]}\n\ndata: [DONE]\n\n"
        );
        for chunk in raw.as_bytes().chunks(7) {
            for v in b.feed(chunk) {
                if let Some(t) = st.openai(&v) {
                    st.text.push_str(&t);
                }
            }
        }
        assert_eq!(st.text, "olá");
        assert_eq!(st.tool_calls()[0].arguments["path"], "a");
    }

    #[test]
    fn converts_tool_turns_to_anthropic() {
        let out = to_anthropic_messages(&[
            json!({"role":"user","content":"oi"}),
            json!({"role":"assistant","content":"","tool_calls":[{"id":"c1","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]}),
            json!({"role":"tool","tool_call_id":"c1","content":"x"}),
            json!({"role":"user","content":"continue"}),
        ]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[1]["content"][0]["input"]["path"], "a");
        assert_eq!(out[2]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn extracts_xml_tool_calls_from_local_llm_text() {
        let raw = "Vou verificar o arquivo primeiro.\n<tool_call>\n{\"name\":\"read\",\"arguments\":{\"path\":\"src/main.rs\",\"start_line\":1,\"end_line\":40}}\n</tool_call>\n<tool_call>{\"name\":\"list_dir\",\"arguments\":\"{\\\"depth\\\":2}\"}</tool_call>";
        let (cleaned, calls) = extract_xml_tool_calls(raw);
        assert_eq!(cleaned, "Vou verificar o arquivo primeiro.");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "read");
        assert_eq!(calls[0].arguments["path"], "src/main.rs");
        assert_eq!(calls[1].name, "list_dir");
        assert_eq!(calls[1].arguments["depth"], 2);
    }

    #[test]
    fn prompt_caching_and_multimodal_images_are_wired_for_anthropic_and_openai() {
        let tools = vec![json!({
            "type": "function",
            "function": { "name": "read", "description": "Read a file", "parameters": {"type": "object"} }
        })];
        let msgs = vec![json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "Inspect this screenshot" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
            ],
            "_sweat_images": ["shot.png"]
        })];
        let req = ChainRequest {
            system_prompt: "You are helpful.",
            messages: &msgs,
            tools: &tools,
            explicit_worker: None,
            smart_route: false,
            handoffs: false,
        };

        let anth = build_api_body(true, "https://api.anthropic.com", "claude-sonnet-4-6", &req, &msgs, true, Some("sess_1"));
        assert_eq!(anth["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(anth["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(anth["messages"][0]["content"][1]["type"], "image");
        assert_eq!(anth["messages"][0]["content"][1]["source"]["media_type"], "image/png");
        assert_eq!(anth["messages"][0]["content"][1]["cache_control"]["type"], "ephemeral");

        let oai = build_api_body(false, "https://api.openai.com/v1", "gpt-5", &req, &msgs, true, Some("sess_1"));
        assert_eq!(oai["prompt_cache_key"], "sweat:sess_1");
        assert!(oai["messages"][1].get("_sweat_images").is_none());

        let cli = render_cli_prompt("SYS", &msgs);
        assert!(cli.contains("Inspect this screenshot"));
        assert!(cli.contains("[Attached image file: shot.png]"));

        let mut st = StreamState::default();
        st.openai(&json!({"usage": {"prompt_tokens": 1000, "completion_tokens": 200, "prompt_tokens_details": {"cached_tokens": 800}}, "choices": []}));
        assert_eq!(st.cache_read_tokens, 800);
        let mut st_a = StreamState::default();
        st_a.anthropic(&json!({"type": "message_start", "message": {"usage": {"input_tokens": 100, "cache_read_input_tokens": 900, "cache_creation_input_tokens": 50}}}));
        assert_eq!(st_a.prompt_tokens, 1050);
        assert_eq!(st_a.cache_read_tokens, 900);
        assert_eq!(st_a.cache_write_tokens, 50);
    }
}
