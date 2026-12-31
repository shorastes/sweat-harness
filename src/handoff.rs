//! Hands work from the agent the user talks to over to other agents ("image → agy", "code → Codex").
//!
//! API workers call `delegate` / `generate_image` as ordinary tools. Installed CLIs cannot receive
//! tools for a single run in a uniform way, so they get a small text protocol instead: the reply
//! ends with a `<sweat-handoff>` block, which becomes the same tool call an API worker would make.
//! It then goes through the same permission policy, approval cards and live view.

use serde_json::{json, Value};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use crate::config::HarnessManifest;
use crate::image_bridge::ready_image_worker;
use crate::providers::ParsedToolCall;
use crate::run_ctx::RunCtx;
use crate::snapshot::capture_workspace_git_diff;
use crate::store::{new_id, HarnessStore};
use crate::swarm::{agent_loop, run_universal_swarm, save_run, SwarmOptions, SwarmSubtask};

const OPEN: &str = "<sweat-handoff>";
const CLOSE: &str = "</sweat-handoff>";
const MAX_RESULT_CHARS: usize = 30_000;

pub struct Specialist {
    pub to: &'static str,
    pub worker: String,
    what: &'static str,
}

/// The agent chosen to talk to the user, when there is one and it can run.
pub fn lead(manifest: &HarnessManifest) -> Option<&str> {
    manifest
        .routing
        .lead_worker
        .as_deref()
        .filter(|id| manifest.workers.get(*id).is_some_and(|w| w.enabled))
}

/// Who `current` may hand text work to. Without a lead agent, roles only choose who starts a task.
pub fn specialists(manifest: &HarnessManifest, current: &str) -> Vec<Specialist> {
    if lead(manifest).is_none() {
        return vec![];
    }
    let r = &manifest.routing;
    [
        ("code", &r.code_worker, "writing or changing code and files in the project. Hand over the implementation instead of editing files yourself"),
        ("architecture", &r.architect_worker, "architecture decisions, hard debugging and deep reasoning"),
        ("mechanical", &r.mechanical_worker, "simple repetitive chores: renames, formatting, short summaries"),
        ("review", &r.reviewer_worker, "reviewing the current changes of the project; it receives the diff automatically"),
    ]
    .into_iter()
    .filter_map(|(to, worker, what)| {
        let worker = worker.clone()?;
        let usable = worker != current && manifest.workers.get(&worker).is_some_and(|w| w.enabled);
        usable.then_some(Specialist { to, worker, what })
    })
    .collect()
}

pub fn worker_for(manifest: &HarnessManifest, to: &str) -> Option<String> {
    specialists(manifest, "").into_iter().find(|s| s.to == to).map(|s| s.worker)
}

/// `delegate` in the tool format of API workers; `None` when there is nobody to delegate to.
pub fn delegate_schema(manifest: &HarnessManifest, current: &str) -> Option<Value> {
    let list = specialists(manifest, current);
    if list.is_empty() {
        return None;
    }
    let described: Vec<String> = list.iter().map(|s| format!("{} ({}): {}", s.to, s.worker, s.what)).collect();
    Some(json!({
        "type": "function",
        "function": {
            "name": "delegate",
            "description": format!(
                "Hand a task over to another agent working in the same project folder and get its answer back. Use it whenever the work matches a specialist:\n- {}",
                described.join("\n- ")
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "to": { "type": "string", "enum": list.iter().map(|s| s.to).collect::<Vec<_>>() },
                    "task": { "type": "string", "description": "Complete, self-contained instructions: the other agent does not see this conversation" }
                },
                "required": ["to", "task"]
            }
        }
    }))
}

/// `launch_swarm` tool schema for API workers so users can ask in natural language chat:
/// "spin up a swarm with 3 subagents: one on claude, one on codex, one on gpt-4.1".
pub fn launch_swarm_schema(manifest: &HarnessManifest, store: &HarnessStore) -> Option<Value> {
    let enabled_workers: Vec<String> = manifest
        .workers
        .iter()
        .filter(|(_, w)| w.enabled)
        .map(|(id, w)| {
            let detail = w.model.as_deref().or(w.preset.as_deref()).or(w.command.as_deref()).unwrap_or(&w.worker_type);
            format!("{} ({})", id, detail)
        })
        .collect();
    if enabled_workers.is_empty() && manifest.routers.is_empty() {
        return None;
    }
    let mut models_hint = Vec::new();
    for (rid, rec) in store.load_probed_routers() {
        for m in rec.models.into_iter().take(6) {
            models_hint.push(format!("{} [{}]", m, rid));
        }
    }
    let models_line = if models_hint.is_empty() {
        String::new()
    } else {
        format!("\nAvailable API models: {}", models_hint.into_iter().take(18).collect::<Vec<_>>().join(", "))
    };
    Some(json!({
        "type": "function",
        "function": {
            "name": "launch_swarm",
            "description": format!(
                "Launch a parallel Universal Swarm of isolated subagents (git worktrees) directly from chat. Use this whenever the user asks to create a swarm with specific subagents, counts, roles, or models.\nAvailable workers: {}{}",
                enabled_workers.join(", "),
                models_line
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "goal": { "type": "string", "description": "Overall goal of the swarm" },
                    "count": { "type": "integer", "description": "Number of parallel subagents when subtasks is omitted (1-64)" },
                    "workers": { "type": "array", "items": { "type": "string" }, "description": "Worker IDs or model names to form the swarm pool" },
                    "orchestrator": { "type": "string", "description": "Optional worker/model to act as Coordinator" },
                    "merge": { "type": "boolean", "description": "Auto-merge clean lanes at the end (default false)" },
                    "subtasks": {
                        "type": "array",
                        "description": "Explicit list of subagents to launch in parallel with their own title, prompt, and worker/model",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "title": { "type": "string" },
                                "worker": { "type": "string", "description": "Worker ID, CLI name (claude, codex, opencode), or model name" },
                                "model": { "type": "string", "description": "Optional explicit model override for this subagent" },
                                "prompt": { "type": "string", "description": "Complete self-contained instructions for this subagent" },
                                "files": { "type": "array", "items": { "type": "string" } }
                            },
                            "required": ["title", "prompt"]
                        }
                    }
                },
                "required": ["goal"]
            }
        }
    }))
}

/// Instructions for a CLI worker; `None` when it has nobody to hand work to.
pub fn protocol(manifest: &HarnessManifest, current: &str) -> Option<String> {
    protocol_with_store(manifest, None, current)
}

/// Same as [`protocol`], also listing probed API models from the local store so CLI workers can
/// launch Universal Swarms with explicit models requested by the user in chat.
pub fn protocol_with_store(
    manifest: &HarnessManifest,
    store: Option<&HarnessStore>,
    current: &str,
) -> Option<String> {
    let mut lines = Vec::new();
    if let Some((id, cfg)) = ready_image_worker(manifest) {
        if cfg.agent.as_deref() != Some(current) {
            lines.push(format!(
                "- \"image\" ({}): creating pictures, illustrations, logos, photos. \"task\" is the full description of the picture. Optional fields: \"aspect_ratio\" (1:1, 16:9, 9:16, 4:3, 3:4) and \"output_path\" (relative, ending in .png)",
                cfg.agent.as_deref().unwrap_or(id)
            ));
        }
    }
    lines.extend(specialists(manifest, current).iter().map(|s| format!("- \"{}\" ({}): {}", s.to, s.worker, s.what)));
    let enabled_workers: Vec<String> = manifest
        .workers
        .iter()
        .filter(|(_, w)| w.enabled)
        .map(|(id, w)| format!("{} ({})", id, w.model.as_deref().or(w.preset.as_deref()).unwrap_or(&w.worker_type)))
        .collect();
    let mut models_hint = Vec::new();
    if let Some(st) = store {
        for (rid, rec) in st.load_probed_routers() {
            for m in rec.models.into_iter().take(6) {
                models_hint.push(format!("{} [{}]", m, rid));
            }
        }
    }
    if !enabled_workers.is_empty() || !models_hint.is_empty() {
        let models_suffix = if models_hint.is_empty() {
            String::new()
        } else {
            format!(" | API models: {}", models_hint.into_iter().take(16).collect::<Vec<_>>().join(", "))
        };
        lines.push(format!(
            "- \"swarm\": launching parallel isolated subagents when the user asks for a Swarm with N agents/models. Use JSON fields: \"goal\", optional \"count\", optional \"workers\" (array of worker IDs, CLI names like claude/codex/opencode/gemini/agy/hermes, or API model names), optional \"orchestrator\", optional \"merge\" (bool), and optional \"subtasks\" ([{{\"title\":\"...\",\"worker\":\"...\",\"model\":\"...\",\"prompt\":\"...\",\"files\":[...]}}]). Available workers: {}{}",
            enabled_workers.join(", "),
            models_suffix
        ));
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        r#"<handoffs>
You work together with other agents. The user chose who does what:
{}

To hand work over, end your reply with one block per task, exactly in this form, and stop there:
{OPEN}{{"to":"image","task":"...","then":"finish"}}{CLOSE}

- "task" must be complete and self-contained: the other agent does not see this conversation.
- For "to":"swarm", provide "goal" plus optional "subtasks"/"count"/"workers"/"orchestrator"/"merge" (set "then":"finish" to show the swarm summary right away).
- "then":"finish" when the result is itself what the user asked for. "then":"resume" when you need the result to go on: you are called again with it.
- Whenever a request matches the list, hand it over. Never answer that you cannot do it, never draw a picture with code or SVG as a substitute, and never claim a result you have not received.
- Everything else you do yourself, without any block.
</handoffs>"#,
        lines.join("\n")
    ))
}

fn parse_block(raw: &str) -> Option<ParsedToolCall> {
    let raw = raw.trim().trim_start_matches("```json").trim_matches('`').trim();
    // Models sometimes write real line breaks inside the JSON string.
    let v: Value = serde_json::from_str(raw)
        .or_else(|_| serde_json::from_str(&raw.replace("\r\n", "\n").replace('\n', "\\n")))
        .ok()?;
    let to = v["to"].as_str()?;
    let finish = v["then"] == "finish";
    if to == "swarm" {
        let goal = v["goal"]
            .as_str()
            .or_else(|| v["task"].as_str())
            .filter(|s| !s.trim().is_empty())?;
        let mut args = json!({ "goal": goal, "finish": finish });
        for key in ["count", "workers", "subtasks", "merge", "orchestrator"] {
            if !v[key].is_null() {
                args[key] = v[key].clone();
            }
        }
        return Some(ParsedToolCall {
            id: new_id("call"),
            name: "launch_swarm".into(),
            arguments: args,
        });
    }
    let task = v["task"].as_str().filter(|t| !t.trim().is_empty())?;
    let (name, arguments) = if to == "image" {
        let mut args = json!({ "prompt": task, "finish": finish });
        for key in ["aspect_ratio", "output_path"] {
            if let Some(s) = v[key].as_str().filter(|s| !s.is_empty()) {
                args[key] = json!(s);
            }
        }
        ("generate_image", args)
    } else {
        ("delegate", json!({ "to": to, "task": task, "finish": finish }))
    };
    Some(ParsedToolCall { id: new_id("call"), name: name.into(), arguments })
}

/// Splits a CLI answer into the text for the user and the requested handoffs. A block that cannot
/// be understood stays visible in the text instead of vanishing.
pub fn extract(output: &str) -> (String, Vec<ParsedToolCall>) {
    let (mut text, mut calls, mut rest) = (String::new(), Vec::new(), output);
    while let Some(start) = rest.find(OPEN) {
        let body = &rest[start + OPEN.len()..];
        let Some(end) = body.find(CLOSE) else { break };
        text.push_str(&rest[..start]);
        match parse_block(&body[..end]) {
            Some(call) => calls.push(call),
            None => text.push_str(&rest[start..start + OPEN.len() + end + CLOSE.len()]),
        }
        rest = &body[end + CLOSE.len()..];
    }
    text.push_str(rest);
    (text.trim().to_string(), calls)
}

/// Runs a task on the agent responsible for it. Boxed because an API specialist runs tools itself,
/// which makes the call graph recursive; it never receives `delegate`, so the depth stays at one.
pub fn run_delegate<'a>(
    ctx: &'a RunCtx,
    manifest: &'a HarnessManifest,
    workdir: &'a Path,
    lane: &'a str,
    to: &'a str,
    task: &'a str,
) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
    Box::pin(async move {
        if ctx.delegated {
            return Err("um agente que recebeu uma tarefa não pode repassá-la".into());
        }
        if task.trim().is_empty() {
            return Err("a tarefa repassada está vazia".into());
        }
        let worker = worker_for(manifest, to).ok_or_else(|| {
            let known: Vec<&str> = specialists(manifest, "").iter().map(|s| s.to).collect();
            format!("ninguém está configurado para '{}' (disponíveis: {:?})", to, known)
        })?;
        let mut ctx = ctx.clone();
        ctx.lane = Some(lane.to_string());
        ctx.delegated = true;
        let mut prompt = task.to_string();
        if to == "review" {
            ctx.read_only = true;
            let diff = capture_workspace_git_diff(workdir, 48 * 1024);
            prompt.push_str(&format!("\n\nCurrent changes:\n```diff\n{}\n```\nDo not edit files.", diff));
        }
        let mut m = manifest.clone();
        m.routing.default_chain.retain(|w| w != &worker);
        m.routing.default_chain.insert(0, worker.clone());
        let out = agent_loop(&ctx, &m, workdir, &prompt).await;
        if out.succeeded {
            let mut text: String = out.output.chars().take(MAX_RESULT_CHARS).collect();
            if out.winner_worker != worker {
                text = format!("[{} assumiu porque {} falhou]\n{}", out.winner_worker, worker, text);
            }
            return Ok(text);
        }
        Err(format!("{} não concluiu: {}", worker, if out.last_error.is_empty() { out.output } else { out.last_error }))
    })
}

/// Runs a Universal Swarm triggered directly from a chat message (`launch_swarm` tool or CLI handoff).
pub fn run_chat_swarm<'a>(
    ctx: &'a RunCtx,
    manifest: &'a HarnessManifest,
    workdir: &'a Path,
    args: &'a Value,
) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
    Box::pin(async move {
        if ctx.delegated {
            return Err("a delegated subagent cannot launch a nested swarm".into());
        }
        let goal = args["goal"]
            .as_str()
            .or_else(|| args["task"].as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if goal.is_empty() {
            return Err("launch_swarm requires a non-empty goal".into());
        }
        let subtasks: Option<Vec<SwarmSubtask>> = match args.get("subtasks").filter(|v| v.is_array()) {
            Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| format!("invalid subtasks: {}", e))?),
            None => None,
        };
        let workers: Vec<String> = args["workers"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let options = SwarmOptions {
            workers,
            count: args["count"].as_u64().map(|n| n as usize),
            max_parallel: args["max_parallel"].as_u64().map(|n| n as usize),
            orchestrator: args["orchestrator"].as_str().map(str::to_string),
        };
        let auto_merge = args["merge"] == true;
        let mut sub_ctx = ctx.clone();
        sub_ctx.delegated = true;
        let res = run_universal_swarm(&sub_ctx, manifest, workdir, &goal, subtasks, auto_merge, &options).await?;
        let _ = save_run(ctx.store.root(), &res);
        ctx.emit(
            "swarm.chat_launched",
            json!({
                "swarm_id": res.swarm_id,
                "goal": res.goal,
                "status": res.status,
                "lanes": res.workers.len(),
                "total_cost_usd": res.total_cost_usd,
            }),
        );
        let lane_lines: Vec<String> = res
            .workers
            .iter()
            .map(|w| {
                let cost = if w.cost_usd > 0.0 { format!(" · ${:.4}", w.cost_usd) } else { String::new() };
                format!(
                    "- **{}** (`{}` via `{}`{}): {}",
                    w.title,
                    w.status,
                    if w.winner_worker.is_empty() { &w.assigned_worker } else { &w.winner_worker },
                    cost,
                    w.output.lines().next().unwrap_or("").chars().take(140).collect::<String>()
                )
            })
            .collect();
        let cost_line = if res.total_cost_usd > 0.0 {
            format!(" · API cost: **${:.4}**", res.total_cost_usd)
        } else {
            String::new()
        };
        Ok(format!(
            "Swarm `{}` finished (**{}**, {} subagent(s){}).\n\n{}\n\n{}",
            res.swarm_id,
            res.status,
            res.workers.len(),
            cost_line,
            lane_lines.join("\n"),
            res.merge_summary
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ImageWorkerConfig, WorkerConfig};

    fn manifest() -> HarnessManifest {
        let mut m = HarnessManifest::default();
        for id in ["claude-sub", "codex-sub", "agy-sub"] {
            m.workers.insert(id.into(), WorkerConfig { worker_type: "cli-bridge".into(), command: Some(id.into()), ..Default::default() });
        }
        m.routing.code_worker = Some("codex-sub".into());
        m.mcp_gateway.enable_image_tool = true;
        m.image_workers.default = Some("agy-image".into());
        m.image_workers.workers.insert(
            "agy-image".into(),
            ImageWorkerConfig { provider: "agent".into(), agent: Some("agy-sub".into()), ..Default::default() },
        );
        m
    }

    #[test]
    fn protocol_lists_only_other_agents() {
        let mut m = manifest();
        let p = protocol(&m, "claude-sub").unwrap();
        assert!(p.contains("\"image\" (agy-sub)") && !p.contains("- \"code\" (codex-sub)"), "roles need a lead: {p}");
        m.routing.lead_worker = Some("claude-sub".into());
        assert!(protocol(&m, "claude-sub").unwrap().contains("\"code\" (codex-sub)"));
        assert!(!protocol(&m, "codex-sub").unwrap().contains("\"code\""));
        assert!(!protocol(&m, "agy-sub").unwrap().contains("- \"image\""));
        m.workers.get_mut("codex-sub").unwrap().enabled = false;
        assert!(specialists(&m, "claude-sub").is_empty());
        m.mcp_gateway.enable_image_tool = false;
        // Swarm handoff stays available whenever enabled workers exist.
        assert!(protocol(&m, "claude-sub").unwrap().contains("\"swarm\""));
        for w in m.workers.values_mut() {
            w.enabled = false;
        }
        assert!(protocol(&m, "claude-sub").is_none());
    }

    #[test]
    fn blocks_become_tool_calls() {
        let (text, calls) = extract(
            "Vou pedir.\n<sweat-handoff>{\"to\":\"image\",\"task\":\"um gato\",\"aspect_ratio\":\"16:9\",\"then\":\"finish\"}</sweat-handoff>\n<sweat-handoff>\n{\"to\":\"code\",\"task\":\"linha 1\nlinha 2\",\"then\":\"resume\"}\n</sweat-handoff>",
        );
        assert_eq!(text, "Vou pedir.");
        assert_eq!((calls[0].name.as_str(), &calls[0].arguments["aspect_ratio"]), ("generate_image", &json!("16:9")));
        assert_eq!(calls[1].name, "delegate");

        let (t2, c2) = extract(
            "Launching colony.\n<sweat-handoff>{\"to\":\"swarm\",\"goal\":\"Build auth + tests\",\"subtasks\":[{\"title\":\"Auth\",\"worker\":\"claude-sub\",\"prompt\":\"build auth\"},{\"title\":\"Tests\",\"worker\":\"codex-sub\",\"prompt\":\"write tests\"}],\"then\":\"finish\"}</sweat-handoff>",
        );
        assert_eq!(t2, "Launching colony.");
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0].name, "launch_swarm");
        assert_eq!(c2[0].arguments["goal"], json!("Build auth + tests"));
        assert_eq!(c2[0].arguments["subtasks"].as_array().unwrap().len(), 2);
        assert_eq!(calls[0].arguments["finish"], true);
        assert_eq!(calls[1].arguments, json!({"to":"code","task":"linha 1\nlinha 2","finish":false}));
        for odd in ["<sweat-handoff>{oops}</sweat-handoff>", "<sweat-handoff>{\"to\":", "sem bloco"] {
            assert_eq!(extract(odd), (odd.to_string(), vec![]));
        }
    }
}
