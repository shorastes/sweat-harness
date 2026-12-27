use serde_json::{json, Value};
use std::path::Path;

use crate::config::HarnessManifest;
use crate::context::load_dynamic_context;
use crate::providers::{execute_chain_with_failover, ChainRequest};
use crate::run_ctx::RunCtx;
use crate::store::{new_id, now_epoch_ms, HarnessStore, TelemetryEntry};

pub struct ProxyResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

/// Workers that talk to this very proxy cannot serve it, or the request would loop forever.
fn without_proxy_clients(manifest: &HarnessManifest) -> HarnessManifest {
    let mut m = manifest.clone();
    m.workers.retain(|_, w| !w.use_local_proxy);
    m
}

/// Handles `POST /v1/chat/completions` (OpenAI format) with Hybrid Smart Routing,
/// Dynamic Context Injection, Auto-Failover, and real SSE streaming (`stream: true`).
pub async fn handle_openai_chat_completions(
    store: &HarnessStore,
    manifest: &HarnessManifest,
    workdir: &Path,
    body_json: &Value,
) -> ProxyResponse {
    let stream = body_json
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let requested_model = body_json
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("auto");

    let raw_messages = body_json
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let (system_prompt, user_messages) = split_system_and_messages(&raw_messages);
    let last_prompt = user_messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");

    let injected = load_dynamic_context(manifest, last_prompt, 4);
    let full_system = if injected.system_appendix.is_empty() {
        system_prompt
    } else {
        format!("{}\n{}", system_prompt, injected.system_appendix)
    };

    let explicit_worker = if requested_model != "auto" && manifest.workers.contains_key(requested_model) {
        Some(requested_model)
    } else {
        None
    };

    let outcome = execute_chain_with_failover(
        &RunCtx::detached(store),
        &without_proxy_clients(manifest),
        workdir,
        &ChainRequest {
            system_prompt: &full_system,
            messages: &user_messages,
            tools: &[],
            explicit_worker,
            smart_route: true,
            handoffs: false,
        },
    )
    .await;

    store.record_telemetry(TelemetryEntry {
        id: new_id("tel"),
        ts_ms: now_epoch_ms(),
        session_id: None,
        category: "proxy".into(),
        name: "POST /v1/chat/completions".into(),
        status: if outcome.succeeded { "ok".into() } else { "error".into() },
        elapsed_ms: outcome.attempts.iter().map(|a| a.elapsed_ms).sum(),
        tokens: outcome.prompt_tokens + outcome.completion_tokens,
        detail: format!("{} ({})", outcome.winner_worker, outcome.timeline),
    });

    if !outcome.succeeded {
        let code = if outcome.saw_rate_limit { 429 } else { 502 };
        return ProxyResponse {
            status: code,
            content_type: "application/json",
            body: json!({
                "error": {
                    "message": outcome.last_error,
                    "type": if outcome.saw_rate_limit { "rate_limit_error" } else { "proxy_error" },
                    "sweat_timeline": outcome.timeline
                }
            })
            .to_string(),
        };
    }

    let id = format!("chatcmpl-{}", new_id("px"));
    let created = now_epoch_ms() / 1000;
    let model = if outcome.winner_model.is_empty() {
        requested_model.to_string()
    } else {
        outcome.winner_model.clone()
    };

    if stream {
        let chunk_role = json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{ "index": 0, "delta": { "role": "assistant" }, "finish_reason": Value::Null }]
        });
        let chunk_content = json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{ "index": 0, "delta": { "content": outcome.output }, "finish_reason": Value::Null }]
        });
        let chunk_done = json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": {
                "prompt_tokens": outcome.prompt_tokens,
                "completion_tokens": outcome.completion_tokens,
                "total_tokens": outcome.prompt_tokens + outcome.completion_tokens
            }
        });
        let sse = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            chunk_role, chunk_content, chunk_done
        );
        return ProxyResponse {
            status: 200,
            content_type: "text/event-stream",
            body: sse,
        };
    }

    let resp = json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": outcome.output },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": outcome.prompt_tokens,
            "completion_tokens": outcome.completion_tokens,
            "total_tokens": outcome.prompt_tokens + outcome.completion_tokens
        },
        "sweat": {
            "winner_worker": outcome.winner_worker,
            "timeline": outcome.timeline,
            "injected_skills": injected.selected_skills.len()
        }
    });
    ProxyResponse {
        status: 200,
        content_type: "application/json",
        body: resp.to_string(),
    }
}

/// Handles `POST /v1/messages` (Anthropic Messages API format) with bidirectional
/// OpenAI <-> Anthropic translation and real Anthropic SSE streaming (`stream: true`).
pub async fn handle_anthropic_messages(
    store: &HarnessStore,
    manifest: &HarnessManifest,
    workdir: &Path,
    body_json: &Value,
) -> ProxyResponse {
    let stream = body_json
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let requested_model = body_json
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("auto");

    let base_sys = body_json
        .get("system")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Translate Anthropic content blocks -> normalized messages
    let raw_msgs = body_json
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let translated: Vec<Value> = raw_msgs
        .into_iter()
        .map(|m| {
            let role = m["role"].as_str().unwrap_or("user");
            let text = if let Some(s) = m["content"].as_str() {
                s.to_string()
            } else if let Some(arr) = m["content"].as_array() {
                arr.iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                String::new()
            };
            json!({ "role": role, "content": text })
        })
        .collect();

    let last_prompt = translated
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");
    let injected = load_dynamic_context(manifest, last_prompt, 4);
    let full_system = if injected.system_appendix.is_empty() {
        base_sys
    } else {
        format!("{}\n{}", base_sys, injected.system_appendix)
    };

    let outcome = execute_chain_with_failover(
        &RunCtx::detached(store),
        &without_proxy_clients(manifest),
        workdir,
        &ChainRequest {
            system_prompt: &full_system,
            messages: &translated,
            tools: &[],
            explicit_worker: manifest
                .workers
                .contains_key(requested_model)
                .then_some(requested_model),
            smart_route: true,
            handoffs: false,
        },
    )
    .await;

    store.record_telemetry(TelemetryEntry {
        id: new_id("tel"),
        ts_ms: now_epoch_ms(),
        session_id: None,
        category: "proxy".into(),
        name: "POST /v1/messages".into(),
        status: if outcome.succeeded { "ok".into() } else { "error".into() },
        elapsed_ms: outcome.attempts.iter().map(|a| a.elapsed_ms).sum(),
        tokens: outcome.prompt_tokens + outcome.completion_tokens,
        detail: format!("{} ({})", outcome.winner_worker, outcome.timeline),
    });

    if !outcome.succeeded {
        let code = if outcome.saw_rate_limit { 429 } else { 502 };
        return ProxyResponse {
            status: code,
            content_type: "application/json",
            body: json!({
                "type": "error",
                "error": {
                    "type": if outcome.saw_rate_limit { "rate_limit_error" } else { "api_error" },
                    "message": outcome.last_error
                }
            })
            .to_string(),
        };
    }

    let msg_id = format!("msg_{}", new_id("ant"));
    let model = if outcome.winner_model.is_empty() {
        requested_model.to_string()
    } else {
        outcome.winner_model.clone()
    };

    if stream {
        let e1 = json!({
            "type": "message_start",
            "message": {
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "usage": { "input_tokens": outcome.prompt_tokens, "output_tokens": 0 }
            }
        });
        let e2 = json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" }
        });
        let e3 = json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": outcome.output }
        });
        let e4 = json!({ "type": "content_block_stop", "index": 0 });
        let e5 = json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn", "stop_sequence": Value::Null },
            "usage": { "output_tokens": outcome.completion_tokens }
        });
        let e6 = json!({ "type": "message_stop" });
        let sse = format!(
            "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
            e1, e2, e3, e4, e5, e6
        );
        return ProxyResponse {
            status: 200,
            content_type: "text/event-stream",
            body: sse,
        };
    }

    let resp = json!({
        "id": msg_id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{ "type": "text", "text": outcome.output }],
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": outcome.prompt_tokens,
            "output_tokens": outcome.completion_tokens
        }
    });
    ProxyResponse {
        status: 200,
        content_type: "application/json",
        body: resp.to_string(),
    }
}

fn split_system_and_messages(raw: &[Value]) -> (String, Vec<Value>) {
    let mut sys = Vec::new();
    let mut rest = Vec::new();
    for m in raw {
        if m["role"].as_str() == Some("system") {
            if let Some(c) = m["content"].as_str() {
                sys.push(c.to_string());
            }
        } else {
            // OpenAI clients may send content as an array of parts.
            let mut m = m.clone();
            if let Some(parts) = m["content"].as_array() {
                let text: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
                m["content"] = json!(text.join("\n"));
            }
            rest.push(m);
        }
    }
    (sys.join("\n\n"), rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_system_messages_cleanly() {
        let msgs = vec![
            json!({"role": "system", "content": "rule 1"}),
            json!({"role": "user", "content": "hello"}),
        ];
        let (sys, rest) = split_system_and_messages(&msgs);
        assert_eq!(sys, "rule 1");
        assert_eq!(rest.len(), 1);
    }
}
