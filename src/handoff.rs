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
use crate::store::new_id;
use crate::swarm::agent_loop;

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

/// Instructions for a CLI worker; `None` when it has nobody to hand work to.
pub fn protocol(manifest: &HarnessManifest, current: &str) -> Option<String> {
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
    let (to, task) = (v["to"].as_str()?, v["task"].as_str().filter(|t| !t.trim().is_empty())?);
    let finish = v["then"] == "finish";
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
        assert!(p.contains("\"image\" (agy-sub)") && !p.contains("codex-sub"), "roles need a lead: {p}");
        m.routing.lead_worker = Some("claude-sub".into());
        assert!(protocol(&m, "claude-sub").unwrap().contains("\"code\" (codex-sub)"));
        assert!(!protocol(&m, "codex-sub").unwrap().contains("\"code\""));
        assert!(!protocol(&m, "agy-sub").unwrap().contains("- \"image\""));
        m.workers.get_mut("codex-sub").unwrap().enabled = false;
        assert!(specialists(&m, "claude-sub").is_empty());
        m.mcp_gateway.enable_image_tool = false;
        assert!(protocol(&m, "claude-sub").is_none());
    }

    #[test]
    fn blocks_become_tool_calls() {
        let (text, calls) = extract(
            "Vou pedir.\n<sweat-handoff>{\"to\":\"image\",\"task\":\"um gato\",\"aspect_ratio\":\"16:9\",\"then\":\"finish\"}</sweat-handoff>\n<sweat-handoff>\n{\"to\":\"code\",\"task\":\"linha 1\nlinha 2\",\"then\":\"resume\"}\n</sweat-handoff>",
        );
        assert_eq!(text, "Vou pedir.");
        assert_eq!((calls[0].name.as_str(), &calls[0].arguments["aspect_ratio"]), ("generate_image", &json!("16:9")));
        assert_eq!(calls[0].arguments["finish"], true);
        assert_eq!(calls[1].arguments, json!({"to":"code","task":"linha 1\nlinha 2","finish":false}));
        for odd in ["<sweat-handoff>{oops}</sweat-handoff>", "<sweat-handoff>{\"to\":", "sem bloco"] {
            assert_eq!(extract(odd), (odd.to_string(), vec![]));
        }
    }
}
