use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

use crate::config::HarnessManifest;
use crate::context::{
    analyze_context_usage, build_workspace_environment_context, compact_messages, estimate_tokens,
    load_dynamic_context, offload_large_tool_output, prune_old_tool_results, ContextUsageReport,
    DEFAULT_CONTEXT_WINDOW,
};
use crate::forge::resolve_profile_prompt;
use crate::handoff;
use crate::providers::{execute_chain_with_failover, ChainRequest};
use crate::run_ctx::{Approver, Decision, RunCtx};
use crate::snapshot::capture_snapshot;
use crate::store::{
    new_id, now_epoch_ms, InboxDelivery, SessionMessage, SessionRecord, WorkerAttempt,
};
use crate::tools::{builtin_tool_schemas, dispatch_tool, is_read_only_tool, ToolCallResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSessionOptions {
    pub session_id: Option<String>,
    pub prompt: String,
    pub profile: String,
    pub worker: Option<String>,
    pub smart_route: bool,
    pub max_steps: usize,
    pub delivery: InboxDelivery,
    #[serde(default)]
    pub plan_mode: bool,
    #[serde(default)]
    pub images: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSessionResult {
    pub session_id: String,
    pub status: String, // "completed" | "rate_limited" | "failed" | "cancelled" | "denied" | "awaiting_approval" | "max_steps"
    pub exit_code: u8,  // 0 success, 1 config/runtime error, 2 rate limit exhausted
    pub winner_worker: String,
    pub winner_model: String,
    pub output: String,
    pub failover_timeline: String,
    pub attempts: Vec<WorkerAttempt>,
    pub tool_results: Vec<ToolCallResult>,
    pub snapshot_before: Option<String>,
    pub snapshot_after: Option<String>,
    pub total_cost_usd: f64,
    pub context_usage: ContextUsageReport,
}

fn generated_image(tr: &ToolCallResult) -> Vec<String> {
    if tr.tool != "generate_image" || !tr.ok {
        return vec![];
    }
    serde_json::from_str::<Value>(&tr.output)
        .ok()
        .and_then(|v| v["output_path"].as_str().map(|s| vec![s.to_string()]))
        .unwrap_or_default()
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

fn encode_user_message_wire(m: &SessionMessage) -> Value {
    if m.images.is_empty() {
        return json!({ "role": "user", "content": m.content });
    }
    const MAX_VISION_BYTES: usize = 8 * 1024 * 1024;
    let mut parts = vec![json!({ "type": "text", "text": m.content })];
    for p in &m.images {
        if let Ok(bytes) = std::fs::read(p) {
            if bytes.len() <= MAX_VISION_BYTES {
                if let Some(mime) = detect_image_mime(&bytes) {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{};base64,{}", mime, b64) }
                    }));
                }
            }
        }
    }
    if parts.len() == 1 {
        json!({ "role": "user", "content": m.content, "_sweat_images": m.images })
    } else {
        json!({ "role": "user", "content": parts, "_sweat_images": m.images })
    }
}

/// Transcript in OpenAI wire format. Tool results are only valid right after the assistant message
/// that requested them, so orphans (left by compaction or an interrupted turn) become plain text.
fn to_wire(messages: &[SessionMessage]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut open: Vec<String> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        match m.role.as_str() {
            "tool" => {
                let id = m.tool_call_id.clone().unwrap_or_default();
                if let Some(pos) = open.iter().position(|o| *o == id) {
                    open.remove(pos);
                    out.push(json!({ "role": "tool", "tool_call_id": id, "content": m.content }));
                } else {
                    out.push(json!({
                        "role": "user",
                        "content": format!("[tool result: {}]\n{}", m.tool_name.as_deref().unwrap_or("tool"), m.content)
                    }));
                }
            }
            "assistant" => {
                open.clear();
                let answered: Vec<_> = m
                    .tool_calls
                    .iter()
                    .filter(|tc| {
                        messages[i + 1..]
                            .iter()
                            .take_while(|n| n.role == "tool")
                            .any(|n| n.tool_call_id.as_deref() == Some(&tc.id))
                    })
                    .collect();
                if answered.is_empty() {
                    if !m.content.trim().is_empty() {
                        out.push(json!({ "role": "assistant", "content": m.content }));
                    }
                    continue;
                }
                open.extend(answered.iter().map(|tc| tc.id.clone()));
                out.push(json!({
                    "role": "assistant",
                    "content": m.content,
                    "tool_calls": answered.iter().map(|tc| json!({
                        "id": tc.id, "type": "function",
                        "function": { "name": tc.name, "arguments": tc.arguments.to_string() }
                    })).collect::<Vec<_>>()
                }));
            }
            // A system message after the first position is rejected by several providers.
            "system" => out.push(json!({ "role": "user", "content": m.content })),
            "user" => out.push(encode_user_message_wire(m)),
            _ => out.push(json!({ "role": m.role, "content": m.content })),
        }
    }
    out
}

async fn snapshot(workdir: &Path) -> Option<String> {
    let dir = workdir.to_path_buf();
    tokio::task::spawn_blocking(move || capture_snapshot(&dir).ok().map(|s| s.tree_id))
        .await
        .ok()
        .flatten()
}

/// Executes a durable step-by-step agentic session (clean-room OpenCode SessionRunner design):
/// 1. Durable inbox admission (`session_inbox`)
/// 2. Pre-step shadow-git snapshot capture (for instant rollback)
/// 3. Dynamic Context Loading from Sweat Hub + Instruction Forge profile
/// 4. Context X-Ray + automatic compaction when crossing 85% / 16k reserve
/// 5. Step loop with built-in tool calling & composable Permission Policy
/// 6. Auto-Failover with `git diff` handoff across `routing.default_chain`
pub async fn run_session_turn(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    workdir: &Path,
    opts: RunSessionOptions,
) -> Result<RunSessionResult, String> {
    let store = &ctx.store;
    if opts.prompt.trim().is_empty() {
        return Err("o prompt não pode ser vazio".into());
    }
    let session_id = opts
        .session_id
        .clone()
        .or_else(|| ctx.session_id.clone())
        .unwrap_or_else(|| new_id("sess"));
    let mut ctx = ctx.clone();
    ctx.session_id = Some(session_id.clone());
    if opts.plan_mode {
        ctx.read_only = true;
    }
    let ctx = &ctx;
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
        total_cache_read_tokens: 0,
        total_cache_saved_usd: 0.0,
        total_cost_usd: 0.0,
        pinned: false,
    });
    session.status = "running".into();
    if session.messages.is_empty() && matches!(session.title.as_str(), "" | "Nova conversa" | "New conversation") {
        session.title = opts.prompt.chars().take(64).collect();
    }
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
        images: opts.images.clone(),
        mode: if opts.plan_mode { Some("plan".into()) } else { None },
        tokens_est: estimate_tokens(&opts.prompt),
        created_at_ms: now_epoch_ms(),
        ..Default::default()
    });
    store.save_session(&session)?;

    // 2. Capture shadow-git snapshot BEFORE any tools mutate the workspace
    let snapshot_before = snapshot(workdir).await;
    if let Some(ref snap) = snapshot_before {
        session.snapshots.push(snap.clone());
        if let Some(m) = session.messages.last_mut() {
            m.snapshot = Some(snap.clone());
        }
        session.updated_at_ms = now_epoch_ms();
        let _ = store.save_session(&session);
        store.emit(
            "snapshot.captured",
            Some(session_id.clone()),
            json!({ "phase": "before", "tree_id": snap }),
        );
    }

    // 3. System prompt (Instruction Forge) + Workspace Environment + Dynamic Context Loading
    let base_system = resolve_profile_prompt(&opts.profile);
    let env_ctx = build_workspace_environment_context(workdir);
    let injected = load_dynamic_context(manifest, &opts.prompt, 6);
    let mut full_system = if injected.system_appendix.is_empty() {
        format!("{}\n\n{}", base_system, env_ctx)
    } else {
        format!("{}\n\n{}\n{}", base_system, env_ctx, injected.system_appendix)
    };
    full_system.push_str(&crate::memory::build_memory_system_appendix(workdir));
    if opts.plan_mode {
        full_system.push_str(
            "\n\n<plan-mode>\nYou are currently in PLAN MODE (strictly read-only).\n- Explore the workspace freely with read/list_dir/glob/grep/git_status/git_diff.\n- Do NOT edit files, write files, delete files, or run mutating shell commands.\n- Produce a clear, structured implementation plan with numbered steps, exact files to modify, key risks, and verification commands.\n- The user will review your plan and click 'Approve & Execute' to switch into execution mode.\n</plan-mode>",
        );
    }

    let mut tools = builtin_tool_schemas(manifest.mcp_gateway.enable_image_tool);
    // Read-only turns (reviews, plans) must not start agents that edit.
    let handoffs = !ctx.read_only;
    if handoffs {
        let current = opts.worker.as_deref().or(handoff::lead(manifest)).unwrap_or("");
        tools.extend(handoff::delegate_schema(manifest, current));
        tools.extend(handoff::launch_swarm_schema(manifest, store));
    }
    let tool_schemas_chars = serde_json::to_string(&tools).map(|s| s.len()).unwrap_or(0);

    // Local LLMs (Ollama / LM Studio / llama.cpp) commonly run with 32k context windows unless configured otherwise.
    let resolved_worker = opts
        .worker
        .as_deref()
        .and_then(|id| manifest.workers.get(id))
        .or_else(|| {
            manifest
                .routing
                .default_chain
                .first()
                .and_then(|id| manifest.workers.get(id))
        });
    let context_window = resolved_worker
        .and_then(|w| w.context_window)
        .unwrap_or_else(|| {
            if resolved_worker.is_some_and(|w| w.worker_type == "local") {
                32_768
            } else {
                DEFAULT_CONTEXT_WINDOW
            }
        });

    let mut all_tool_results = Vec::new();
    let mut final_output = String::new();
    let mut final_worker = String::new();
    let mut final_model = String::new();
    let mut all_attempts = Vec::new();
    let mut timeline = String::new();
    let mut status = "completed".to_string();
    let mut exit_code = 0u8;

    // max_steps == 0 means unlimited (runs until completion, approval pause, or user Stop).
    let step_limit = if opts.max_steps == 0 { None } else { Some(opts.max_steps) };
    let mut last_tool_sig = String::new();
    let mut repeated_sig_count = 0usize;
    let mut extra_env = vec![("SWEAT_SESSION_ID".to_string(), session_id.clone())];
    if let Some(px) = &ctx.proxy_url {
        // Not OPENAI_BASE_URL: that would hijack the login of any CLI started from the shell tool.
        let base = px.trim_end_matches('/').to_string();
        // MCP servers started by tools (sweat-image) reach the Studio through this to ask approvals.
        extra_env.push(("SWEAT_HARNESS_URL".into(), base.clone()));
        extra_env.push(("SWEAT_PROXY_URL".into(), base));
    }

    let mut step = 0usize;
    let mut budget_override = false;
    let mut stop_hook_nudges = 0usize;
    loop {
        if let Some(cap) = manifest.routing.max_session_usd.filter(|v| v.is_finite() && *v > 0.0) {
            if session.total_cost_usd >= cap && !budget_override {
                let msg = format!(
                    "Esta sessão já gastou ${:.4} em API, atingindo o teto configurado de ${:.2}. Permitir continuar?",
                    session.total_cost_usd, cap
                );
                let allowed = if matches!(ctx.approver, Approver::None) {
                    false
                } else {
                    ctx.ask("budget_limit", &format!("${:.2}", cap), &msg).await != Decision::Deny
                };
                if allowed {
                    budget_override = true;
                } else {
                    status = "budget_paused".into();
                    exit_code = 1;
                    final_output = format!(
                        "**Orçamento de sessão atingido (${:.4} / ${:.2}).** Aumente `max_session_usd` nas configurações ou aprove para continuar.",
                        session.total_cost_usd, cap
                    );
                    session.messages.push(SessionMessage {
                        id: new_id("msg"),
                        role: "assistant".into(),
                        content: final_output.clone(),
                        tokens_est: estimate_tokens(&final_output),
                        created_at_ms: now_epoch_ms(),
                        ..Default::default()
                    });
                    break;
                }
            }
        }
        if let Some(limit) = step_limit {
            if step >= limit {
                status = "max_steps".into();
                exit_code = 1;
                let note = format!(
                    "Reached configured limit of {} steps. Send \"continue\" to keep going.",
                    limit
                );
                session.messages.push(SessionMessage {
                    id: new_id("msg"),
                    role: "assistant".into(),
                    tokens_est: estimate_tokens(&note),
                    content: note,
                    created_at_ms: now_epoch_ms(),
                    ..Default::default()
                });
                break;
            }
        }
        // 4. Context X-Ray, Stage-2.5 Tool-Result Pruning & Auto-Compaction before step
        let mut usage = analyze_context_usage(
            &full_system,
            &injected,
            tool_schemas_chars,
            &session.messages,
            context_window,
        );
        if usage.utilization_pct >= 72.0 {
            let (pruned_msgs, pruned_count) = prune_old_tool_results(&session.messages, 8);
            if pruned_count > 0 {
                session.messages = pruned_msgs;
                store.emit(
                    "session.pruned",
                    Some(session_id.clone()),
                    json!({ "step": step + 1, "pruned_tools": pruned_count }),
                );
                usage = analyze_context_usage(
                    &full_system,
                    &injected,
                    tool_schemas_chars,
                    &session.messages,
                    context_window,
                );
            }
        }
        if usage.needs_compaction {
            let target = context_window.saturating_sub(usage.reserve_tokens);
            session.messages = compact_messages(&session.messages, target);
            store.emit(
                "session.compacted",
                Some(session_id.clone()),
                json!({ "step": step + 1, "target_tokens": target }),
            );
        }

        let wire_messages = to_wire(&session.messages);

        store.emit(
            "session.step.started",
            Some(session_id.clone()),
            json!({ "step": step + 1 }),
        );

        let outcome = execute_chain_with_failover(
            ctx,
            manifest,
            workdir,
            &ChainRequest {
                system_prompt: &full_system,
                messages: &wire_messages,
                tools: &tools,
                explicit_worker: opts.worker.as_deref(),
                smart_route: opts.smart_route,
                handoffs,
            },
        )
        .await;

        all_attempts.extend(outcome.attempts.clone());
        timeline = outcome.timeline.clone();
        session.total_prompt_tokens += outcome.prompt_tokens;
        session.total_completion_tokens += outcome.completion_tokens;
        session.total_cache_read_tokens += outcome.cache_read_tokens;
        session.total_cache_saved_usd += outcome.cache_saved_usd;
        session.total_cost_usd += outcome.cost_usd;

        if !outcome.succeeded {
            status = if outcome.cancelled {
                exit_code = 1;
                "cancelled".into()
            } else if outcome.denied {
                exit_code = 1;
                "denied".into()
            } else if outcome.saw_rate_limit {
                exit_code = 2;
                "rate_limited".into()
            } else {
                exit_code = 1;
                "failed".into()
            };
            final_output = if outcome.cancelled {
                format!("{}\n\n*(interrompido por você)*", outcome.output.trim())
                    .trim()
                    .to_string()
            } else if outcome.output.is_empty() {
                format!("**Falha na execução:** {}", outcome.last_error)
            } else {
                format!("{}\n\n**Falha na execução:** {}", outcome.output, outcome.last_error)
            };
            // Kept in the transcript so the user still sees what happened after a reload.
            session.messages.push(SessionMessage {
                id: new_id("msg"),
                role: "assistant".into(),
                content: final_output.clone(),
                tokens_est: estimate_tokens(&final_output),
                created_at_ms: now_epoch_ms(),
                worker: outcome.attempts.last().map(|a| a.worker_id.clone()),
                ..Default::default()
            });
            session.attempts = all_attempts.clone();
            session.failover_timeline = timeline.clone();
            session.updated_at_ms = now_epoch_ms();
            let _ = store.save_session(&session);
            break;
        }

        final_worker = outcome.winner_worker.clone();
        final_model = outcome.winner_model.clone();
        final_output = outcome.output.clone();

        session.messages.push(SessionMessage {
            id: new_id("msg"),
            role: "assistant".into(),
            content: outcome.output.clone(),
            mode: if opts.plan_mode && outcome.tool_calls.is_empty() {
                Some("plan".into())
            } else {
                None
            },
            tokens_est: estimate_tokens(&outcome.output),
            cost_usd: outcome.cost_usd,
            created_at_ms: now_epoch_ms(),
            tool_calls: outcome.tool_calls.clone(),
            worker: Some(outcome.winner_worker.clone()),
            ..Default::default()
        });
        session.attempts = all_attempts.clone();
        session.failover_timeline = timeline.clone();
        session.updated_at_ms = now_epoch_ms();
        store.save_session(&session)?;

        // If no tool calls were requested, run `Stop` lifecycle hooks before completing.
        if outcome.tool_calls.is_empty() {
            if !opts.plan_mode && !manifest.hooks.is_empty() && stop_hook_nudges < 2 && !ctx.cancel.is_cancelled() {
                let stop_res = crate::hooks::run_hooks(
                    &manifest.hooks,
                    "Stop",
                    "stop",
                    "",
                    workdir,
                    &json!({ "session_id": session_id, "worker": outcome.winner_worker }),
                    &ctx.cancel,
                )
                .await;
                if !stop_res.feedback.is_empty() {
                    stop_hook_nudges += 1;
                    session.messages.push(SessionMessage {
                        id: new_id("msg"),
                        role: "system".into(),
                        content: format!(
                            "{}\nPlease resolve the Stop hook failure above before finishing.",
                            stop_res.feedback
                        ),
                        created_at_ms: now_epoch_ms(),
                        ..Default::default()
                    });
                    store.save_session(&session)?;
                    step += 1;
                    continue;
                }
            }
            status = "completed".into();
            exit_code = 0;
            break;
        }

        // Execute requested tool calls via Permission Policy.
        // Batch of strictly read-only calls runs in parallel for much faster exploration!
        let mut paused_for_approval = false;
        let all_readonly = outcome.tool_calls.len() > 1
            && outcome.tool_calls.iter().all(|tc| is_read_only_tool(&tc.name));
        let step_results: Vec<ToolCallResult> = if all_readonly {
            let mut handles = Vec::with_capacity(outcome.tool_calls.len());
            for tc in &outcome.tool_calls {
                let ctx_c = ctx.clone();
                let manifest_c = manifest.clone();
                let dir_c = workdir.to_path_buf();
                let id_c = tc.id.clone();
                let name_c = tc.name.clone();
                let args_c = tc.arguments.clone();
                let env_c = extra_env.clone();
                handles.push(tokio::spawn(async move {
                    dispatch_tool(&ctx_c, &manifest_c, &dir_c, &id_c, &name_c, &args_c, &env_c).await
                }));
            }
            let mut out_vec = Vec::with_capacity(handles.len());
            for h in handles {
                out_vec.push(h.await.unwrap_or_else(|e| ToolCallResult {
                    tool: "tool".into(),
                    ok: false,
                    denied: false,
                    needs_approval: false,
                    output: format!("parallel tool panic: {}", e),
                    elapsed_ms: 0,
                }));
            }
            out_vec
        } else {
            let mut out_vec = Vec::with_capacity(outcome.tool_calls.len());
            for tc in &outcome.tool_calls {
                out_vec.push(
                    dispatch_tool(ctx, manifest, workdir, &tc.id, &tc.name, &tc.arguments, &extra_env).await,
                );
            }
            out_vec
        };

        let mut sig_parts = Vec::with_capacity(outcome.tool_calls.len());
        for (tc, tr) in outcome.tool_calls.iter().zip(step_results.into_iter()) {
            sig_parts.push(format!("{}:{}", tc.name, tc.arguments));
            let stored_output = offload_large_tool_output(
                store.root(),
                &session_id,
                &tc.id,
                &tc.name,
                &tr.output,
            );
            session.messages.push(SessionMessage {
                id: new_id("msg"),
                role: "tool".into(),
                content: stored_output.clone(),
                tool_name: Some(tc.name.clone()),
                tool_call_id: Some(tc.id.clone()),
                tokens_est: estimate_tokens(&stored_output),
                created_at_ms: now_epoch_ms(),
                images: generated_image(&tr),
                ..Default::default()
            });
            if tr.needs_approval {
                paused_for_approval = true;
            }
            all_tool_results.push(tr);
        }
        session.updated_at_ms = now_epoch_ms();
        store.save_session(&session)?;

        // Gentle stuck-loop guard: if the exact same tool call repeats 5 times in a row, nudge the model.
        let sig = sig_parts.join("|");
        if !sig.is_empty() && sig == last_tool_sig {
            repeated_sig_count += 1;
            if repeated_sig_count >= 4 {
                session.messages.push(SessionMessage {
                    id: new_id("msg"),
                    role: "system".into(),
                    content: "<system-update kind=\"loop-guard\">You repeated the exact same tool call multiple times in a row. Stop repeating it, try a different approach, or report your findings clearly to the user.</system-update>".into(),
                    created_at_ms: now_epoch_ms(),
                    ..Default::default()
                });
                repeated_sig_count = 0;
            }
        } else {
            last_tool_sig = sig;
            repeated_sig_count = 0;
        }

        let finished = outcome.tool_calls.iter().all(|tc| tc.arguments["finish"] == true)
            && all_tool_results.iter().rev().take(outcome.tool_calls.len()).all(|r| r.ok);
        if finished {
            // The handed-over result is the answer; calling the first agent again would only spend
            // quota to repeat it.
            let results = &all_tool_results[all_tool_results.len() - outcome.tool_calls.len()..];
            for (tc, tr) in outcome.tool_calls.iter().zip(results) {
                let text = match generated_image(tr).first() {
                    Some(path) => format!("Imagem salva em {}", path),
                    None => tr.output.clone(),
                };
                final_output = format!("{}\n\n{}", final_output, text).trim().to_string();
                if tc.name == "delegate" || tc.name == "launch_swarm" {
                    session.messages.push(SessionMessage {
                        id: new_id("msg"),
                        role: "assistant".into(),
                        tokens_est: estimate_tokens(&text),
                        content: text,
                        created_at_ms: now_epoch_ms(),
                        worker: if tc.name == "launch_swarm" {
                            Some("swarm".into())
                        } else {
                            handoff::worker_for(manifest, tc.arguments["to"].as_str().unwrap_or(""))
                        },
                        ..Default::default()
                    });
                }
            }
            break;
        }

        store.save_session(&session)?;
        if paused_for_approval {
            status = "awaiting_approval".into();
            exit_code = 1;
            break;
        }
        if ctx.cancel.is_cancelled() {
            status = "cancelled".into();
            exit_code = 1;
            break;
        }
        step += 1;
    }

    let snapshot_after = snapshot(workdir).await;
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
        total_cost_usd: session.total_cost_usd,
        context_usage: final_usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ParsedToolCall;

    fn msg(role: &str, content: &str, call: Option<&str>) -> SessionMessage {
        SessionMessage {
            role: role.into(),
            content: content.into(),
            tool_call_id: call.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn wire_transcript_pairs_tool_calls_and_demotes_orphans() {
        let mut asst = msg("assistant", "", None);
        for id in ["c1", "c2"] {
            asst.tool_calls.push(ParsedToolCall {
                id: id.into(),
                name: "read".into(),
                arguments: json!({"path": "a"}),
            });
        }
        let wire = to_wire(&[
            msg("tool", "órfão", Some("c0")),
            msg("user", "oi", None),
            asst,
            msg("tool", "conteúdo", Some("c1")),
            msg("user", "segue", None),
        ]);
        assert_eq!(wire[0]["role"], "user");
        assert_eq!(wire[2]["tool_calls"].as_array().unwrap().len(), 1, "c2 was never answered");
        assert_eq!(wire[3]["role"], "tool");
    }
}
