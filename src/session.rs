use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

use crate::config::HarnessManifest;
use crate::context::{
    analyze_context_usage, compact_messages, estimate_tokens, load_dynamic_context,
    ContextUsageReport, DEFAULT_CONTEXT_WINDOW,
};
use crate::forge::resolve_profile_prompt;
use crate::permission::Policy;
use crate::providers::execute_chain_with_failover;
use crate::snapshot::capture_snapshot;
use crate::store::{
    new_id, now_epoch_ms, HarnessStore, InboxDelivery, SessionMessage, SessionRecord, WorkerAttempt,
};
use crate::tools::{builtin_tool_schemas, dispatch_tool, ToolCallResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSessionOptions {
    pub session_id: Option<String>,
    pub prompt: String,
    pub profile: String,
    pub worker: Option<String>,
    pub smart_route: bool,
    pub auto_approve: bool,
    pub max_steps: usize,
    pub proxy_url: Option<String>,
    pub delivery: InboxDelivery,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSessionResult {
    pub session_id: String,
    pub status: String, // "completed" | "rate_limited" | "failed" | "awaiting_approval"
    pub exit_code: u8,  // 0 success, 1 config/runtime error, 2 rate limit exhausted
    pub winner_worker: String,
    pub winner_model: String,
    pub output: String,
    pub failover_timeline: String,
    pub attempts: Vec<WorkerAttempt>,
    pub tool_results: Vec<ToolCallResult>,
    pub snapshot_before: Option<String>,
    pub snapshot_after: Option<String>,
    pub context_usage: ContextUsageReport,
}

/// Executes a durable step-by-step agentic session (clean-room OpenCode SessionRunner design):
/// 1. Durable inbox admission (`session_inbox`)
/// 2. Pre-step shadow-git snapshot capture (for instant rollback)
/// 3. Dynamic Context Loading from Sweat Hub + Instruction Forge profile
/// 4. Context X-Ray + automatic compaction when crossing 85% / 16k reserve
/// 5. Step loop with built-in tool calling & composable Permission Policy
/// 6. Auto-Failover with `git diff` handoff across `routing.default_chain`
pub async fn run_session_turn(
    store: &HarnessStore,
    manifest: &HarnessManifest,
    workdir: &Path,
    opts: RunSessionOptions,
) -> Result<RunSessionResult, String> {
    let session_id = opts.session_id.unwrap_or_else(|| new_id("sess"));
    let mut session = store.load_session(&session_id).unwrap_or_else(|_| SessionRecord {
        id: session_id.clone(),
        title: opts.prompt.chars().take(64).collect(),
        workdir: workdir.to_string_lossy().to_string(),
        profile: opts.profile.clone(),
        status: "running".into(),
        created_at_ms: now_epoch_ms(),
        updated_at_ms: now_epoch_ms(),
        messages: vec![],
        inbox: vec![],
        attempts: vec![],
        failover_timeline: String::new(),
        snapshots: vec![],
        total_prompt_tokens: 0,
        total_completion_tokens: 0,
    });
    session.status = "running".into();
    store.save_session(&session)?;

    // 1. Durable prompt admission into session inbox
    let inbox_item = store.enqueue_inbox(&session_id, None, opts.delivery, opts.prompt.clone())?;
    session = store.load_session(&session_id)?;
    for item in &mut session.inbox {
        if item.id == inbox_item.id {
            item.delivered = true;
        }
    }
    session.messages.push(SessionMessage {
        id: new_id("msg"),
        role: "user".into(),
        content: opts.prompt.clone(),
        tool_name: None,
        tool_call_id: None,
        tokens_est: estimate_tokens(&opts.prompt),
        created_at_ms: now_epoch_ms(),
    });
    store.save_session(&session)?;

    // 2. Capture shadow-git snapshot BEFORE any tools mutate the workspace
    let snapshot_before = capture_snapshot(workdir).ok().map(|s| s.tree_id);
    if let Some(ref snap) = snapshot_before {
        session.snapshots.push(snap.clone());
        store.emit(
            "snapshot.captured",
            Some(session_id.clone()),
            json!({ "phase": "before", "tree_id": snap }),
        );
    }

    // 3. System prompt (Instruction Forge) + Dynamic Context Loading
    let base_system = resolve_profile_prompt(&opts.profile);
    let injected = load_dynamic_context(manifest, &opts.prompt, 6);
    let full_system = if injected.system_appendix.is_empty() {
        base_system
    } else {
        format!("{}\n{}", base_system, injected.system_appendix)
    };

    let tools = builtin_tool_schemas(manifest.mcp_gateway.enable_image_tool);
    let tool_schemas_chars = serde_json::to_string(&tools).map(|s| s.len()).unwrap_or(0);
    let saved_approvals = store.load_approvals();
    let policy = Policy::from_config(&manifest.permissions, &saved_approvals);

    let context_window = opts
        .worker
        .as_deref()
        .and_then(|id| manifest.workers.get(id))
        .and_then(|w| w.context_window)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW);

    let mut all_tool_results = Vec::new();
    let mut final_output = String::new();
    let mut final_worker = String::new();
    let mut final_model = String::new();
    let mut all_attempts = Vec::new();
    let mut timeline = String::new();
    let mut status = "completed".to_string();
    let mut exit_code = 0u8;

    let max_steps = opts.max_steps.clamp(1, 12);
    let extra_env: Vec<(String, String)> = opts
        .proxy_url
        .as_ref()
        .map(|px| {
            vec![
                ("OPENAI_BASE_URL".into(), format!("{}/v1", px.trim_end_matches('/'))),
                ("ANTHROPIC_BASE_URL".into(), px.trim_end_matches('/').to_string()),
                ("SWEAT_SESSION_ID".into(), session_id.clone()),
            ]
        })
        .unwrap_or_else(|| vec![("SWEAT_SESSION_ID".into(), session_id.clone())]);

    for step in 0..max_steps {
        // 4. Context X-Ray & Auto-Compaction before step
        let usage = analyze_context_usage(
            &full_system,
            &injected,
            tool_schemas_chars,
            &session.messages,
            context_window,
        );
        if usage.needs_compaction {
            let target = context_window.saturating_sub(usage.reserve_tokens);
            session.messages = compact_messages(&session.messages, target);
            store.emit(
                "session.compacted",
                Some(session_id.clone()),
                json!({ "step": step + 1, "target_tokens": target }),
            );
        }

        let wire_messages: Vec<Value> = session
            .messages
            .iter()
            .map(|m| {
                if m.role == "tool" {
                    json!({
                        "role": "tool",
                        "tool_call_id": m.tool_call_id.clone().unwrap_or_else(|| "call_1".into()),
                        "content": m.content
                    })
                } else {
                    json!({ "role": m.role, "content": m.content })
                }
            })
            .collect();

        store.emit(
            "session.step.started",
            Some(session_id.clone()),
            json!({ "step": step + 1 }),
        );

        let outcome = execute_chain_with_failover(
            store,
            manifest,
            workdir,
            Some(&session_id),
            &full_system,
            &wire_messages,
            &tools,
            opts.worker.as_deref(),
            opts.smart_route,
            opts.proxy_url.as_deref(),
        )
        .await;

        all_attempts.extend(outcome.attempts.clone());
        timeline = outcome.timeline.clone();
        session.total_prompt_tokens += outcome.prompt_tokens;
        session.total_completion_tokens += outcome.completion_tokens;

        if !outcome.succeeded {
            status = if outcome.saw_rate_limit {
                exit_code = 2;
                "rate_limited".into()
            } else {
                exit_code = 1;
                "failed".into()
            };
            final_output = if outcome.output.is_empty() {
                outcome.last_error.clone()
            } else {
                format!("{}\n\n[Error]: {}", outcome.output, outcome.last_error)
            };
            break;
        }

        final_worker = outcome.winner_worker.clone();
        final_model = outcome.winner_model.clone();
        final_output = outcome.output.clone();

        session.messages.push(SessionMessage {
            id: new_id("msg"),
            role: "assistant".into(),
            content: outcome.output.clone(),
            tool_name: None,
            tool_call_id: None,
            tokens_est: estimate_tokens(&outcome.output),
            created_at_ms: now_epoch_ms(),
        });

        // If no tool calls were requested, this turn is complete
        if outcome.tool_calls.is_empty() {
            status = "completed".into();
            exit_code = 0;
            break;
        }

        // Execute requested tool calls via Permission Policy
        let mut paused_for_approval = false;
        for tc in &outcome.tool_calls {
            let tr = dispatch_tool(
                store,
                manifest,
                &policy,
                workdir,
                Some(&session_id),
                &tc.name,
                &tc.arguments,
                opts.auto_approve,
                &extra_env,
            )
            .await;

            session.messages.push(SessionMessage {
                id: new_id("msg"),
                role: "tool".into(),
                content: tr.output.clone(),
                tool_name: Some(tc.name.clone()),
                tool_call_id: Some(tc.id.clone()),
                tokens_est: estimate_tokens(&tr.output),
                created_at_ms: now_epoch_ms(),
            });

            if tr.needs_approval {
                paused_for_approval = true;
            }
            all_tool_results.push(tr);
        }

        store.save_session(&session)?;
        if paused_for_approval {
            status = "awaiting_approval".into();
            exit_code = 1;
            break;
        }
    }

    let snapshot_after = capture_snapshot(workdir).ok().map(|s| s.tree_id);
    if let Some(ref snap) = snapshot_after {
        if snapshot_before.as_deref() != Some(snap.as_str()) {
            session.snapshots.push(snap.clone());
        }
    }

    session.status = status.clone();
    session.attempts = all_attempts.clone();
    session.failover_timeline = timeline.clone();
    session.updated_at_ms = now_epoch_ms();
    store.save_session(&session)?;

    let final_usage = analyze_context_usage(
        &full_system,
        &injected,
        tool_schemas_chars,
        &session.messages,
        context_window,
    );

    store.emit(
        "session.finished",
        Some(session_id.clone()),
        json!({
            "status": status,
            "winner_worker": final_worker,
            "timeline": timeline,
            "total_tokens": final_usage.total_tokens
        }),
    );

    Ok(RunSessionResult {
        session_id,
        status,
        exit_code,
        winner_worker: final_worker,
        winner_model: final_model,
        output: final_output,
        failover_timeline: timeline,
        attempts: all_attempts,
        tool_results: all_tool_results,
        snapshot_before,
        snapshot_after,
        context_usage: final_usage,
    })
}
