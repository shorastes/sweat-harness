use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::sync::Once;
use std::time::{Duration, Instant};
use tokio::process::Command;

use crate::config::{resolve_worker_endpoint, HarnessManifest, RouterConfig, WorkerConfig};
use crate::snapshot::capture_workspace_git_diff;
use crate::store::{
    new_id, now_epoch_ms, HarnessStore, ProbedRouterRecord, TelemetryEntry, WorkerAttempt,
};

static CRYPTO_INIT: Once = Once::new();

pub fn build_http_client() -> Result<Client, String> {
    CRYPTO_INIT.call_once(|| {
        let _ = rustls_rustcrypto::provider().install_default();
    });
    Client::builder()
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(12))
        .user_agent("sweat-harness/0.1.0")
        .build()
        .map_err(|e| format!("failed to build HTTP client: {}", e))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerCallResult {
    pub succeeded: bool,
    pub rate_limited: bool,
    pub http_status: u16,
    pub exit_code: i32,
    pub output: String,
    pub error_message: String,
    pub tool_calls: Vec<ParsedToolCall>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailoverChainOutcome {
    pub succeeded: bool,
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
    let base = router.base_url.trim_end_matches('/');
    let api_key = if router.api_key_env.trim().is_empty() {
        None
    } else {
        std::env::var(&router.api_key_env)
            .ok()
            .filter(|v| !v.trim().is_empty())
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
            req = req.bearer_auth(key);
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(json_val) = resp.json::<Value>().await {
                    let mut models = extract_model_ids(&json_val);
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
                last_err = format!("{} returned HTTP {}", url, resp.status().as_u16());
            }
            Err(e) => {
                last_err = format!("{} failed: {}", url, e);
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

pub fn detects_rate_limit_signal(http_status: u16, exit_code: i32, text: &str) -> bool {
    if matches!(http_status, 429 | 402 | 529) || exit_code == 2 {
        return true;
    }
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
        "429",
        "529",
    ];
    patterns.iter().any(|p| lower.contains(p))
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
    let mut chain: Vec<String> = if manifest.routing.default_chain.is_empty() {
        manifest.workers.keys().cloned().collect()
    } else {
        manifest
            .routing
            .default_chain
            .iter()
            .filter(|id| manifest.workers.contains_key(*id))
            .cloned()
            .collect()
    };

    if smart_route && manifest.routing.smart_routing && is_mechanical_task(prompt) {
        if let Some(ref mech) = manifest.routing.mechanical_worker {
            if manifest.workers.contains_key(mech) {
                chain.retain(|w| w != mech);
                chain.insert(0, mech.clone());
            }
        }
    }
    chain
}

/// Executes a prompt across the configured worker chain with Auto-Failover & `git diff` Handoff (Part 2.4).
pub async fn execute_chain_with_failover(
    store: &HarnessStore,
    manifest: &HarnessManifest,
    workdir: &Path,
    session_id: Option<&str>,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    explicit_worker: Option<&str>,
    smart_route: bool,
    proxy_url: Option<&str>,
) -> FailoverChainOutcome {
    let last_user_prompt = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .and_then(|m| m.get("content").and_then(|c| c.as_str()))
        .unwrap_or("");

    let chain = resolve_worker_chain(manifest, last_user_prompt, explicit_worker, smart_route);
    let mut attempts = Vec::new();
    let mut saw_rate_limit = false;
    let mut accumulated_partial = String::new();
    let mut last_error = String::new();
    let mut handoff_diff = String::new();

    for (idx, worker_id) in chain.iter().enumerate() {
        let Some(worker) = manifest.workers.get(worker_id) else {
            continue;
        };
        if !worker.enabled {
            continue;
        }

        // If failing over from an earlier attempt, build a Handoff packet with partial output + git diff
        let mut effective_messages = messages.to_vec();
        if idx > 0 {
            if manifest.routing.failover.include_git_diff {
                handoff_diff = capture_workspace_git_diff(workdir, 24_576);
            }
            let handoff_note = format!(
                "<system-update kind=\"failover-handoff\">\nPrevious worker failed or hit quota ({}). Continue seamlessly without redoing completed work.\n{}\n{}\n</system-update>",
                last_error,
                if accumulated_partial.is_empty() {
                    String::new()
                } else {
                    format!("## Partial Output Saved\n{}", accumulated_partial)
                },
                if handoff_diff.is_empty() {
                    String::new()
                } else {
                    format!("## Current Workspace Git Diff\n```diff\n{}\n```", handoff_diff)
                }
            );
            effective_messages.push(json!({
                "role": "user",
                "content": handoff_note
            }));
        }

        let res = execute_single_worker(
            manifest,
            worker_id,
            worker,
            workdir,
            system_prompt,
            &effective_messages,
            tools,
            proxy_url,
        )
        .await;

        let model_label = worker
            .model
            .clone()
            .or_else(|| worker.command.clone())
            .unwrap_or_else(|| worker_id.clone());

        let failover_triggered = !res.succeeded && idx + 1 < chain.len();
        if res.rate_limited {
            saw_rate_limit = true;
        }
        if !res.output.trim().is_empty() && !res.succeeded {
            accumulated_partial.push_str(&format!("\n[{}]: {}", worker_id, res.output));
        }

        let status_label = if res.succeeded {
            "completed"
        } else if res.rate_limited {
            "limit"
        } else {
            "failed"
        };

        let attempt = WorkerAttempt {
            attempt_index: (idx + 1) as u32,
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
        };
        attempts.push(attempt.clone());

        if failover_triggered {
            store.record_telemetry(TelemetryEntry {
                id: new_id("tel"),
                ts_ms: now_epoch_ms(),
                session_id: session_id.map(|s| s.to_string()),
                category: "failover".into(),
                name: worker_id.clone(),
                status: status_label.into(),
                elapsed_ms: res.elapsed_ms,
                tokens: res.prompt_tokens + res.completion_tokens,
                detail: format!("Handoff to next worker: {}", res.error_message),
            });
        }

        if res.succeeded {
            let timeline = format_timeline(&attempts);
            return FailoverChainOutcome {
                succeeded: true,
                saw_rate_limit,
                winner_worker: worker_id.clone(),
                winner_model: model_label,
                output: res.output,
                tool_calls: res.tool_calls,
                attempts,
                timeline,
                git_diff: handoff_diff,
                prompt_tokens: res.prompt_tokens,
                completion_tokens: res.completion_tokens,
                last_error: String::new(),
            };
        }

        last_error = res.error_message;
    }

    let timeline = format_timeline(&attempts);
    FailoverChainOutcome {
        succeeded: false,
        saw_rate_limit,
        winner_worker: String::new(),
        winner_model: String::new(),
        output: accumulated_partial,
        tool_calls: Vec::new(),
        attempts,
        timeline,
        git_diff: handoff_diff,
        prompt_tokens: 0,
        completion_tokens: 0,
        last_error: if last_error.is_empty() {
            "no enabled workers configured in sweat.yaml".into()
        } else {
            last_error
        },
    }
}

pub fn format_timeline(attempts: &[WorkerAttempt]) -> String {
    attempts
        .iter()
        .map(|a| format!("{} [{}]", a.worker_id, a.status))
        .collect::<Vec<_>>()
        .join(" -> ")
}

async fn execute_single_worker(
    manifest: &HarnessManifest,
    worker_id: &str,
    worker: &WorkerConfig,
    workdir: &Path,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    proxy_url: Option<&str>,
) -> WorkerCallResult {
    if worker.worker_type.eq_ignore_ascii_case("cli-bridge") {
        execute_cli_bridge_worker(worker_id, worker, workdir, system_prompt, messages, proxy_url)
            .await
    } else {
        execute_api_worker(manifest, worker_id, worker, system_prompt, messages, tools).await
    }
}

async fn execute_cli_bridge_worker(
    worker_id: &str,
    worker: &WorkerConfig,
    workdir: &Path,
    system_prompt: &str,
    messages: &[Value],
    proxy_url: Option<&str>,
) -> WorkerCallResult {
    let started = Instant::now();
    let Some(cmd_bin) = worker.command.as_deref() else {
        return WorkerCallResult {
            succeeded: false,
            rate_limited: false,
            http_status: 0,
            exit_code: 1,
            output: String::new(),
            error_message: format!("cli-bridge worker '{}' missing command", worker_id),
            tool_calls: vec![],
            prompt_tokens: 0,
            completion_tokens: 0,
            elapsed_ms: 0,
        };
    };

    let last_prompt = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .and_then(|m| m.get("content").and_then(|c| c.as_str()))
        .unwrap_or("");
    let combined_prompt = if system_prompt.trim().is_empty() {
        last_prompt.to_string()
    } else {
        format!("<system>\n{}\n</system>\n\n{}", system_prompt, last_prompt)
    };

    let args: Vec<String> = if worker.args.is_empty() {
        vec![combined_prompt.clone()]
    } else {
        worker
            .args
            .iter()
            .map(|a| a.replace("{prompt}", &combined_prompt))
            .collect()
    };

    let mut cmd = Command::new(cmd_bin);
    cmd.args(&args)
        .current_dir(workdir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(px) = proxy_url {
        let base = format!("{}/v1", px.trim_end_matches('/'));
        cmd.env("OPENAI_BASE_URL", &base);
        cmd.env("ANTHROPIC_BASE_URL", px.trim_end_matches('/'));
    }

    match cmd.output().await {
        Ok(out) => {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let stdout_str = String::from_utf8_lossy(&out.stdout).to_string();
            let stderr_str = String::from_utf8_lossy(&out.stderr).to_string();
            let exit_code = out.status.code().unwrap_or(-1);
            let combined_diag = format!("{}\n{}", stdout_str, stderr_str);
            let rate_limited = detects_rate_limit_signal(0, exit_code, &combined_diag);
            let prompt_tokens = ((combined_prompt.len() as u64) + 3) / 4;
            let completion_tokens = ((stdout_str.len() as u64) + 3) / 4;

            if out.status.success() && !rate_limited {
                // If claude --output-format json returned JSON envelope, unwrap `.result` cleanly
                let final_text = serde_json::from_str::<Value>(&stdout_str)
                    .ok()
                    .and_then(|v| v.get("result").and_then(|r| r.as_str()).map(|s| s.to_string()))
                    .unwrap_or(stdout_str);
                WorkerCallResult {
                    succeeded: true,
                    rate_limited: false,
                    http_status: 200,
                    exit_code: 0,
                    output: final_text,
                    error_message: String::new(),
                    tool_calls: vec![],
                    prompt_tokens,
                    completion_tokens,
                    elapsed_ms,
                }
            } else {
                WorkerCallResult {
                    succeeded: false,
                    rate_limited,
                    http_status: if rate_limited { 429 } else { 0 },
                    exit_code,
                    output: stdout_str,
                    error_message: if stderr_str.trim().is_empty() {
                        format!("{} exited with code {}", cmd_bin, exit_code)
                    } else {
                        stderr_str.trim().to_string()
                    },
                    tool_calls: vec![],
                    prompt_tokens,
                    completion_tokens,
                    elapsed_ms,
                }
            }
        }
        Err(e) => WorkerCallResult {
            succeeded: false,
            rate_limited: false,
            http_status: 0,
            exit_code: 127,
            output: String::new(),
            error_message: format!("failed to launch cli-bridge '{}': {}", cmd_bin, e),
            tool_calls: vec![],
            prompt_tokens: 0,
            completion_tokens: 0,
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

async fn execute_api_worker(
    manifest: &HarnessManifest,
    worker_id: &str,
    worker: &WorkerConfig,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
) -> WorkerCallResult {
    let started = Instant::now();
    let (base_url_opt, key_env_opt) = resolve_worker_endpoint(manifest, worker);
    let Some(base_url) = base_url_opt else {
        return WorkerCallResult {
            succeeded: false,
            rate_limited: false,
            http_status: 0,
            exit_code: 1,
            output: String::new(),
            error_message: format!("worker '{}' has no base_url or router configured", worker_id),
            tool_calls: vec![],
            prompt_tokens: 0,
            completion_tokens: 0,
            elapsed_ms: 0,
        };
    };

    let api_key = key_env_opt
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|env_name| std::env::var(env_name).ok())
        .filter(|v| !v.trim().is_empty());

    let model = worker
        .model
        .clone()
        .unwrap_or_else(|| "gpt-4o-mini".to_string());
    let is_anthropic = worker
        .protocol
        .as_deref()
        .map(|p| p.eq_ignore_ascii_case("anthropic"))
        .unwrap_or_else(|| base_url.contains("anthropic.com"));

    let client = match build_http_client() {
        Ok(c) => c,
        Err(e) => {
            return WorkerCallResult {
                succeeded: false,
                rate_limited: false,
                http_status: 0,
                exit_code: 1,
                output: String::new(),
                error_message: e,
                tool_calls: vec![],
                prompt_tokens: 0,
                completion_tokens: 0,
                elapsed_ms: 0,
            };
        }
    };

    if is_anthropic {
        let url = format!("{}/v1/messages", base_url.trim_end_matches('/').trim_end_matches("/v1"));
        let mut body = json!({
            "model": model,
            "max_tokens": 4096,
            "messages": messages,
        });
        if !system_prompt.trim().is_empty() {
            body["system"] = json!(system_prompt);
        }
        let mut req = client
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        if let Some(ref key) = api_key {
            req = req.header("x-api-key", key);
        }
        return finish_anthropic_call(req, started).await;
    }

    // OpenAI-compatible / Ollama / OpenRouter
    let base_trimmed = base_url.trim_end_matches('/');
    let url = if base_trimmed.ends_with("/chat/completions") {
        base_trimmed.to_string()
    } else if base_trimmed.ends_with("/v1") {
        format!("{}/chat/completions", base_trimmed)
    } else {
        format!("{}/v1/chat/completions", base_trimmed)
    };

    let mut full_messages = Vec::new();
    if !system_prompt.trim().is_empty() {
        full_messages.push(json!({ "role": "system", "content": system_prompt }));
    }
    full_messages.extend_from_slice(messages);

    let mut body = json!({
        "model": model,
        "messages": full_messages,
        "stream": false
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
    }

    let mut req = client.post(&url).json(&body);
    if let Some(ref key) = api_key {
        req = req.bearer_auth(key);
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let raw = resp.text().await.unwrap_or_default();
            let elapsed_ms = started.elapsed().as_millis() as u64;
            if status >= 200 && status < 300 {
                let val: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
                let msg = &val["choices"][0]["message"];
                let output = msg["content"].as_str().unwrap_or("").to_string();
                let mut tool_calls = Vec::new();
                if let Some(arr) = msg["tool_calls"].as_array() {
                    for tc in arr {
                        let id = tc["id"].as_str().unwrap_or("call_1").to_string();
                        let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
                        let args_raw = tc["function"]["arguments"].as_str().unwrap_or("{}");
                        let arguments: Value =
                            serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}));
                        if !name.is_empty() {
                            tool_calls.push(ParsedToolCall {
                                id,
                                name,
                                arguments,
                            });
                        }
                    }
                }
                let prompt_tokens = val["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
                let completion_tokens = val["usage"]["completion_tokens"].as_u64().unwrap_or(0);
                WorkerCallResult {
                    succeeded: true,
                    rate_limited: false,
                    http_status: status,
                    exit_code: 0,
                    output,
                    error_message: String::new(),
                    tool_calls,
                    prompt_tokens,
                    completion_tokens,
                    elapsed_ms,
                }
            } else {
                let rate_limited = detects_rate_limit_signal(status, 0, &raw);
                WorkerCallResult {
                    succeeded: false,
                    rate_limited,
                    http_status: status,
                    exit_code: if rate_limited { 2 } else { 1 },
                    output: String::new(),
                    error_message: format!("HTTP {}: {}", status, raw.chars().take(300).collect::<String>()),
                    tool_calls: vec![],
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    elapsed_ms,
                }
            }
        }
        Err(e) => WorkerCallResult {
            succeeded: false,
            rate_limited: false,
            http_status: 0,
            exit_code: 1,
            output: String::new(),
            error_message: format!("HTTP transport error ({}): {}", url, e),
            tool_calls: vec![],
            prompt_tokens: 0,
            completion_tokens: 0,
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

async fn finish_anthropic_call(
    req: reqwest::RequestBuilder,
    started: Instant,
) -> WorkerCallResult {
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let raw = resp.text().await.unwrap_or_default();
            let elapsed_ms = started.elapsed().as_millis() as u64;
            if status >= 200 && status < 300 {
                let val: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
                let mut text_parts = Vec::new();
                let mut tool_calls = Vec::new();
                if let Some(arr) = val["content"].as_array() {
                    for block in arr {
                        match block["type"].as_str() {
                            Some("text") => {
                                if let Some(t) = block["text"].as_str() {
                                    text_parts.push(t.to_string());
                                }
                            }
                            Some("tool_use") => {
                                tool_calls.push(ParsedToolCall {
                                    id: block["id"].as_str().unwrap_or("call_1").to_string(),
                                    name: block["name"].as_str().unwrap_or("").to_string(),
                                    arguments: block["input"].clone(),
                                });
                            }
                            _ => {}
                        }
                    }
                }
                WorkerCallResult {
                    succeeded: true,
                    rate_limited: false,
                    http_status: status,
                    exit_code: 0,
                    output: text_parts.join("\n"),
                    error_message: String::new(),
                    tool_calls,
                    prompt_tokens: val["usage"]["input_tokens"].as_u64().unwrap_or(0),
                    completion_tokens: val["usage"]["output_tokens"].as_u64().unwrap_or(0),
                    elapsed_ms,
                }
            } else {
                let rate_limited = detects_rate_limit_signal(status, 0, &raw);
                WorkerCallResult {
                    succeeded: false,
                    rate_limited,
                    http_status: status,
                    exit_code: if rate_limited { 2 } else { 1 },
                    output: String::new(),
                    error_message: format!("Anthropic HTTP {}: {}", status, raw.chars().take(300).collect::<String>()),
                    tool_calls: vec![],
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    elapsed_ms,
                }
            }
        }
        Err(e) => WorkerCallResult {
            succeeded: false,
            rate_limited: false,
            http_status: 0,
            exit_code: 1,
            output: String::new(),
            error_message: format!("Anthropic transport error: {}", e),
            tool_calls: vec![],
            prompt_tokens: 0,
            completion_tokens: 0,
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(detects_rate_limit_signal(429, 0, ""));
        assert!(detects_rate_limit_signal(402, 0, ""));
        assert!(detects_rate_limit_signal(529, 0, ""));
        assert!(detects_rate_limit_signal(0, 1, "Error: Claude usage limit exceeded"));
        assert!(!detects_rate_limit_signal(200, 0, "all good"));
    }
}
