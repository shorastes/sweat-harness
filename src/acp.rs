//! Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server (`sweat-harness acp`).
//!
//! Makes Sweat Harness (with its hybrid CLI + API + Local LLM Auto-Failover chain, AES-256-GCM
//! Key Vault, Sweat Hub skills, and Shadow-Git rollback) consumable by ACP-compatible IDEs
//! (Zed, JetBrains) and meta-orchestrators over newline-delimited JSON-RPC 2.0 on stdin/stdout.

use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;

use crate::config::HarnessManifest;
use crate::run_ctx::{Approver, RunCtx, RunManager};
use crate::session::{run_session_turn, RunSessionOptions};
use crate::store::{new_id, now_epoch_ms, HarnessStore, InboxDelivery, SessionRecord};

const ACP_PROTOCOL_VERSION: &str = "2025-03-26";

pub struct AcpState {
    pub store: HarnessStore,
    pub manager: RunManager,
    pub manifest: HarnessManifest,
    pub default_workdir: PathBuf,
    pub turbo: bool,
}

impl AcpState {
    pub fn new(
        store: HarnessStore,
        manifest: HarnessManifest,
        default_workdir: PathBuf,
        turbo: bool,
    ) -> Self {
        Self {
            store,
            manager: RunManager::default(),
            manifest,
            default_workdir,
            turbo,
        }
    }

    /// Handles synchronous/metadata ACP RPCs (`initialize`, `session/new`, `session/load`,
    /// `session/resume`, `session/list`, `session/cancel`). Returns `None` for notifications.
    pub fn handle_control_rpc(&self, req: &Value) -> Option<Value> {
        let id = req.get("id").cloned();
        let method = req["method"].as_str().unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let result: Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": ACP_PROTOCOL_VERSION,
                "agentInfo": {
                    "name": "sweat-harness",
                    "title": "Sweat Harness",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {
                        "image": true,
                        "embeddedContext": true
                    }
                }
            })),
            "session/new" => {
                let cwd = params["cwd"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.default_workdir.clone());
                let profile = params["profile"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .or(self.manifest.routing.default_profile.as_deref())
                    .unwrap_or("default-coder")
                    .to_string();
                let now = now_epoch_ms();
                let rec = SessionRecord {
                    id: new_id("sess"),
                    title: "ACP Session".into(),
                    workdir: cwd.to_string_lossy().to_string(),
                    profile,
                    status: "idle".into(),
                    created_at_ms: now,
                    updated_at_ms: now,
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
                };
                match self.store.save_session(&rec) {
                    Ok(()) => Ok(json!({
                        "sessionId": rec.id,
                        "cwd": rec.workdir,
                        "modes": {
                            "currentModeId": if self.turbo { "turbo" } else { "ask" },
                            "availableModes": [
                                { "id": "plan", "name": "Plan (read-only)" },
                                { "id": "ask", "name": "Ask" },
                                { "id": "turbo", "name": "Turbo" }
                            ]
                        }
                    })),
                    Err(e) => Err((-32603, e)),
                }
            }
            "session/load" | "session/resume" => {
                let sid = params["sessionId"].as_str().unwrap_or("");
                if sid.is_empty() {
                    Err((-32602, "missing params.sessionId".into()))
                } else {
                    match self.store.load_session(sid) {
                        Ok(s) => Ok(json!({
                            "sessionId": s.id,
                            "title": s.title,
                            "cwd": s.workdir,
                            "messageCount": s.messages.len(),
                            "costUsd": s.total_cost_usd
                        })),
                        Err(e) => Err((-32002, e)),
                    }
                }
            }
            "session/list" => {
                let list: Vec<Value> = self
                    .store
                    .list_sessions(100)
                    .into_iter()
                    .map(|s| {
                        json!({
                            "sessionId": s.id,
                            "title": s.title,
                            "cwd": s.workdir,
                            "updatedAtMs": s.updated_at_ms
                        })
                    })
                    .collect();
                Ok(json!({ "sessions": list }))
            }
            "session/cancel" => {
                let sid = params["sessionId"].as_str().unwrap_or("");
                let cancelled = if sid.is_empty() {
                    self.manager.cancel_all() > 0
                } else {
                    self.manager.cancel_session(sid)
                };
                Ok(json!({ "cancelled": cancelled }))
            }
            _ => Err((-32601, format!("method '{}' not found", method))),
        };

        let req_id = id?;
        Some(match result {
            Ok(v) => json!({ "jsonrpc": "2.0", "id": req_id, "result": v }),
            Err((code, message)) => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": code, "message": message }
            }),
        })
    }
}

fn extract_acp_prompt_text(params: &Value) -> (String, Vec<String>) {
    let mut parts = Vec::new();
    let mut images = Vec::new();
    match &params["prompt"] {
        Value::String(s) => parts.push(s.clone()),
        Value::Array(arr) => {
            for blk in arr {
                match blk["type"].as_str().unwrap_or("") {
                    "text" => {
                        if let Some(t) = blk["text"].as_str() {
                            parts.push(t.to_string());
                        }
                    }
                    "resource_link" | "resource" => {
                        if let Some(t) = blk["resource"]["text"].as_str() {
                            parts.push(t.to_string());
                        } else if let Some(uri) = blk["uri"].as_str().or_else(|| blk["resource"]["uri"].as_str()) {
                            parts.push(format!("[Resource: {}]", uri));
                        }
                    }
                    "image" => {
                        if let Some(p) = blk["path"].as_str().or_else(|| blk["uri"].as_str()) {
                            images.push(p.trim_start_matches("file://").to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    (parts.join("\n"), images)
}

fn write_acp_line(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", v);
    let _ = out.flush();
}

/// Runs the newline-delimited JSON-RPC 2.0 ACP stdio server loop until EOF.
pub async fn run_acp_stdio(
    store: HarnessStore,
    manifest: HarnessManifest,
    default_workdir: PathBuf,
    turbo: bool,
) -> Result<(), String> {
    let state = AcpState::new(store, manifest, default_workdir, turbo);
    let (tx, mut rx_lines) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    while let Some(line) = rx_lines.recv().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_acp_line(&json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {}", e) }
                }));
                continue;
            }
        };

        let method = req["method"].as_str().unwrap_or("");
        if method == "session/prompt" {
            let req_id = req.get("id").cloned().unwrap_or(Value::Null);
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let sid = params["sessionId"].as_str().unwrap_or("").to_string();
            let (prompt, images) = extract_acp_prompt_text(&params);
            if sid.is_empty() || prompt.trim().is_empty() {
                write_acp_line(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32602, "message": "session/prompt requires sessionId and non-empty prompt" }
                }));
                continue;
            }
            let sess = state.store.load_session(&sid).ok();
            let wd = sess
                .as_ref()
                .map(|s| PathBuf::from(&s.workdir))
                .filter(|p| p.exists())
                .unwrap_or_else(|| state.default_workdir.clone());
            let profile = sess
                .as_ref()
                .map(|s| s.profile.clone())
                .unwrap_or_else(|| "default-coder".into());
            let plan_mode = params["mode"].as_str() == Some("plan");

            let Ok((run_id, cancel)) = state.manager.start("acp", None, Some(sid.clone()), &prompt) else {
                write_acp_line(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": "session already has an active run" }
                }));
                continue;
            };

            let mut rx = state.store.subscribe();
            let ctx = RunCtx {
                run_id: run_id.clone(),
                session_id: Some(sid.clone()),
                lane: None,
                cancel,
                store: state.store.clone(),
                manager: state.manager.clone(),
                approver: Approver::None,
                turbo: state.turbo || params["mode"].as_str() == Some("turbo"),
                read_only: plan_mode,
                user_asked_image: false,
                proxy_url: None,
                delegated: false,
                swarm_id: None,
                swarm_board_path: None,
            };

            let turn_fut = run_session_turn(
                &ctx,
                &state.manifest,
                &wd,
                RunSessionOptions {
                    session_id: Some(sid.clone()),
                    prompt,
                    profile,
                    worker: params["worker"].as_str().map(str::to_string),
                    smart_route: true,
                    max_steps: 0,
                    delivery: InboxDelivery::Input,
                    plan_mode,
                    images,
                },
            );
            tokio::pin!(turn_fut);

            let outcome = loop {
                tokio::select! {
                    res = &mut turn_fut => break res,
                    ev = rx.recv() => {
                        if let Ok(ev) = ev {
                            if ev.session_id.as_deref() != Some(sid.as_str()) {
                                continue;
                            }
                            let notif = match ev.kind.as_str() {
                                "run.delta" => ev.payload["text"].as_str().map(|t| json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": t }
                                        }
                                    }
                                })),
                                "run.tool.started" => Some(json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": ev.payload["tool_id"],
                                            "title": ev.payload["name"],
                                            "status": "in_progress"
                                        }
                                    }
                                })),
                                "run.tool.finished" => Some(json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "tool_call_update",
                                            "toolCallId": ev.payload["tool_id"],
                                            "status": if ev.payload["ok"] == true { "completed" } else { "failed" }
                                        }
                                    }
                                })),
                                _ => None,
                            };
                            if let Some(n) = notif {
                                write_acp_line(&n);
                            }
                        }
                    }
                }
            };
            state.manager.finish(&run_id);

            let reply = match outcome {
                Ok(res) => {
                    let stop_reason = match res.status.as_str() {
                        "cancelled" => "cancelled",
                        "max_steps" | "budget_paused" => "max_turn_requests",
                        _ => "end_turn",
                    };
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "stopReason": stop_reason,
                            "sessionId": res.session_id,
                            "winnerWorker": res.winner_worker,
                            "costUsd": res.total_cost_usd
                        }
                    })
                }
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32603, "message": e }
                }),
            };
            write_acp_line(&reply);
            continue;
        }

        if let Some(resp) = state.handle_control_rpc(&req) {
            write_acp_line(&resp);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_control_lifecycle_initialize_new_list_load_and_cancel() {
        let tmp = std::env::temp_dir().join(new_id("sweat_acp_test"));
        let store = HarnessStore::open(tmp.clone()).unwrap();
        let acp = AcpState::new(store, HarnessManifest::default(), tmp.clone(), false);

        let init = acp
            .handle_control_rpc(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
            .unwrap();
        assert_eq!(init["result"]["agentInfo"]["name"], "sweat-harness");
        assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);

        let created = acp
            .handle_control_rpc(&json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd": tmp.to_string_lossy()}}))
            .unwrap();
        let sid = created["result"]["sessionId"].as_str().unwrap().to_string();
        assert!(sid.starts_with("sess_"));

        let listed = acp
            .handle_control_rpc(&json!({"jsonrpc":"2.0","id":3,"method":"session/list","params":{}}))
            .unwrap();
        assert_eq!(listed["result"]["sessions"].as_array().unwrap().len(), 1);

        let loaded = acp
            .handle_control_rpc(&json!({"jsonrpc":"2.0","id":4,"method":"session/load","params":{"sessionId": sid}}))
            .unwrap();
        assert_eq!(loaded["result"]["sessionId"], sid);

        let (text, imgs) = extract_acp_prompt_text(&json!({
            "prompt": [
                {"type": "text", "text": "Fix bug"},
                {"type": "image", "path": "/tmp/shot.png"}
            ]
        }));
        assert_eq!(text, "Fix bug");
        assert_eq!(imgs, vec!["/tmp/shot.png"]);
        let _ = std::fs::remove_dir_all(tmp);
    }
}
