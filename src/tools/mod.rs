pub mod edit;
pub mod shell;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::config::HarnessManifest;
use crate::image_bridge::{generate_image_from_manifest, image_worker_id, ImageGenerateRequest};
use crate::permission::{wildcard_match, Effect, Policy};
use crate::snapshot::{capture_workspace_git_diff, rollback_snapshot};
use crate::run_ctx::{Decision, RunCtx};
use crate::store::{new_id, now_epoch_ms, HarnessStore, TelemetryEntry};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallResult {
    pub tool: String,
    pub ok: bool,
    pub denied: bool,
    pub needs_approval: bool,
    pub output: String,
    pub elapsed_ms: u64,
}

/// Resolves `..` and symlinks through the nearest existing ancestor, so a path cannot claim to be
/// inside the workspace while pointing elsewhere.
fn real_path(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                clean.pop();
            }
            std::path::Component::CurDir => {}
            other => clean.push(other),
        }
    }
    let mut existing = clean.clone();
    let mut tail = Vec::new();
    while !existing.exists() {
        match (existing.file_name().map(|n| n.to_os_string()), existing.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                existing = parent.to_path_buf();
            }
            _ => return clean,
        }
    }
    let mut out = fs::canonicalize(&existing).unwrap_or(existing);
    out.extend(tail.iter().rev());
    out
}

/// Paths inside the workspace are judged by their relative and absolute forms: any `deny` wins, and
/// a rule written in either form is enough to allow. Paths outside also need `external_directory`.
fn evaluate_path(policy: &Policy, action: &str, workdir: &Path, raw: &str) -> (Effect, String) {
    let real = real_path(&resolve_workspace_path(workdir, raw));
    let abs = strip_verbatim(&real.to_string_lossy());
    let root = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    match real.strip_prefix(&root) {
        Ok(rel) => {
            let rel = rel.to_string_lossy().replace('\\', "/");
            let effects = [policy.evaluate(action, &rel), policy.evaluate(action, &abs)];
            let effect = if effects.contains(&Effect::Deny) {
                Effect::Deny
            } else if effects.contains(&Effect::Allow) {
                Effect::Allow
            } else {
                Effect::Ask
            };
            (effect, rel)
        }
        Err(_) => {
            let effects = [
                policy.evaluate(action, &abs),
                policy.evaluate("external_directory", &abs),
            ];
            let effect = if effects.contains(&Effect::Deny) {
                Effect::Deny
            } else if effects.contains(&Effect::Ask) {
                Effect::Ask
            } else {
                Effect::Allow
            };
            (effect, abs)
        }
    }
}

fn strip_verbatim(p: &str) -> String {
    p.strip_prefix(r"\\?\").unwrap_or(p).to_string()
}

/// Returns OpenAI-compatible JSON schemas for all built-in Sweat Harness tools.
pub fn builtin_tool_schemas(enable_image_tool: bool) -> Vec<Value> {
    let mut tools = vec![
        tool_def(
            "read",
            "Read a file from the workspace with optional line range.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer" },
                    "end_line": { "type": "integer" }
                },
                "required": ["path"]
            }),
        ),
        tool_def(
            "edit",
            "Exact text replacement preserving CRLF/LF line endings.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_string": { "type": "string" },
                    "new_string": { "type": "string" },
                    "replace_all": { "type": "boolean" }
                },
                "required": ["path", "old_string", "new_string"]
            }),
        ),
        tool_def(
            "write",
            "Create or overwrite a file in the workspace.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        ),
        tool_def(
            "glob",
            "Find files matching a wildcard pattern inside the workspace.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" }
                },
                "required": ["pattern"]
            }),
        ),
        tool_def(
            "grep",
            "Search for a substring across workspace files.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["query"]
            }),
        ),
        tool_def(
            "shell",
            "Run a shell command in the workspace with timeout and output truncation.",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["command"]
            }),
        ),
        tool_def(
            "git_diff",
            "Inspect current git diff of the workspace.",
            json!({ "type": "object", "properties": {} }),
        ),
        tool_def(
            "snapshot_rollback",
            "Rollback workspace to a captured shadow-git snapshot tree ID.",
            json!({
                "type": "object",
                "properties": {
                    "tree_id": { "type": "string" },
                    "paths": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["tree_id"]
            }),
        ),
    ];

    if enable_image_tool {
        tools.push(tool_def(
            "generate_image",
            "Generate an image via Sweat Multimodal Bridge (sweat-mcp-image) and save it in the workspace.",
            json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "aspect_ratio": { "type": "string" },
                    "output_path": { "type": "string" },
                    "worker": { "type": "string" }
                },
                "required": ["prompt"]
            }),
        ));
    }

    tools
}

fn tool_def(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters
        }
    })
}

fn resolve_workspace_path(workdir: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        workdir.join(p)
    }
}

/// What the user sees on the approval card.
fn describe_call(tool: &str, args: &Value) -> String {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
    match tool {
        "shell" => s("command").to_string(),
        "edit" => format!("- {}\n+ {}", s("old_string"), s("new_string")),
        "write" => s("content").to_string(),
        "generate_image" => {
            let ratio = if s("aspect_ratio").is_empty() { "1:1" } else { s("aspect_ratio") };
            let mut out = format!("Proporção: {}\n\n{}", ratio, s("prompt"));
            let path = s("output_path");
            if !path.is_empty() {
                out.push_str(&format!("\n\nArquivo: {}", path));
            }
            out
        }
        _ => args.to_string(),
    }
}

pub async fn dispatch_tool(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    workdir: &Path,
    call_id: &str,
    tool_name: &str,
    args: &Value,
    extra_env: &[(String, String)],
) -> ToolCallResult {
    let started = Instant::now();
    let store = &ctx.store;
    let session_id = ctx.session_id.as_deref();
    // Reloaded per call so "always allow" takes effect within the same turn.
    let policy = Policy::from_config(&manifest.permissions, &store.load_approvals());
    // Handoffs are identified by who receives them.
    let target = match tool_name {
        "delegate" => crate::handoff::worker_for(manifest, args["to"].as_str().unwrap_or("")),
        "generate_image" => image_worker_id(manifest, args["worker"].as_str()),
        _ => None,
    };
    let raw_resource = ["path", "command", "output_path", "tree_id", "pattern", "query"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .or(target.as_deref())
        .unwrap_or("*");
    let is_path = matches!(tool_name, "read" | "edit" | "write")
        || (matches!(tool_name, "grep" | "generate_image")
            && (args["path"].is_string() || args["output_path"].is_string()));
    let (effect, resource) = if is_path {
        evaluate_path(&policy, tool_name, workdir, raw_resource)
    } else {
        (
            policy.evaluate(tool_name, raw_resource),
            raw_resource.to_string(),
        )
    };
    let resource = resource.as_str();
    ctx.tool_started(call_id, tool_name, resource);

    let blocked = |denied: bool, output: String| {
        let res = ToolCallResult {
            tool: tool_name.into(),
            ok: false,
            denied,
            needs_approval: !denied,
            output,
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
        log_tool(store, session_id, &res, resource);
        ctx.tool_finished(call_id, false, &res.output);
        res
    };
    let mutates = matches!(tool_name, "edit" | "write" | "shell" | "snapshot_rollback" | "generate_image" | "delegate" | "launch_swarm");
    if ctx.read_only && mutates {
        return blocked(true, format!("{} is not available: this is a read-only turn (review). Answer with text.", tool_name));
    }
    if effect == Effect::Deny {
        return blocked(
            true,
            format!("Permission denied by policy for {} ({})", tool_name, resource),
        );
    }
    // Delegating & launching a swarm ask per-lane/per-tool instead of double-prompting.
    if effect == Effect::Ask && !ctx.turbo && !matches!(tool_name, "delegate" | "launch_swarm") {
        if matches!(ctx.approver, crate::run_ctx::Approver::None) {
            return blocked(
                false,
                format!(
                    "Approval required for {} ({}). Re-run with --yes or approve in Sweat Harness UI.",
                    tool_name, resource
                ),
            );
        }
        if ctx.ask(tool_name, resource, &describe_call(tool_name, args)).await == Decision::Deny {
            return blocked(
                true,
                format!("The user denied {} ({}). Do not retry it; ask or choose another approach.", tool_name, resource),
            );
        }
    }

    let result: Result<String, String> = match tool_name {
        "read" => {
            let p = resolve_workspace_path(
                workdir,
                args.get("path").and_then(|v| v.as_str()).unwrap_or(""),
            );
            fs::read_to_string(&p)
                .map(|content| {
                    let start = args
                        .get("start_line")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1)
                        .max(1) as usize;
                    let end = args
                        .get("end_line")
                        .and_then(|v| v.as_u64())
                        .map(|v| v as usize);
                    content
                        .lines()
                        .enumerate()
                        .filter(|(idx, _)| {
                            let ln = idx + 1;
                            ln >= start && end.map(|e| ln <= e).unwrap_or(true)
                        })
                        .map(|(idx, line)| format!("{:4} | {}", idx + 1, line))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .map_err(|e| format!("read error {}: {}", p.display(), e))
        }
        "edit" => {
            let p = resolve_workspace_path(
                workdir,
                args.get("path").and_then(|v| v.as_str()).unwrap_or(""),
            );
            let old_s = args.get("old_string").and_then(|v| v.as_str()).unwrap_or("");
            let new_s = args.get("new_string").and_then(|v| v.as_str()).unwrap_or("");
            let replace_all = args
                .get("replace_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            edit::apply_exact_edit(&p, old_s, new_s, replace_all)
                .map(|o| format!("Edited {} ({} replacement(s), {} bytes)", p.display(), o.replacements, o.bytes_written))
        }
        "write" => {
            let p = resolve_workspace_path(
                workdir,
                args.get("path").and_then(|v| v.as_str()).unwrap_or(""),
            );
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            fs::write(&p, content)
                .map(|_| format!("Wrote {} ({} bytes)", p.display(), content.len()))
                .map_err(|e| format!("write error {}: {}", p.display(), e))
        }
        "glob" => {
            let pat = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("*");
            let mut found = Vec::new();
            walk_files(workdir, workdir, &mut |rel| {
                if found.len() < 200 && wildcard_match(rel, pat, cfg!(windows)) {
                    found.push(rel.to_string());
                }
            });
            Ok(if found.is_empty() {
                "(no matches)".into()
            } else {
                found.join("\n")
            })
        }
        "grep" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let sub = args
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| resolve_workspace_path(workdir, s))
                .unwrap_or_else(|| workdir.to_path_buf());
            let mut hits = Vec::new();
            walk_files(&sub, workdir, &mut |rel| {
                if hits.len() >= 100 {
                    return;
                }
                let full = workdir.join(rel);
                if let Ok(content) = fs::read_to_string(&full) {
                    for (idx, line) in content.lines().enumerate() {
                        if line.contains(query) {
                            hits.push(format!("{}:{}: {}", rel, idx + 1, line.trim()));
                            if hits.len() >= 100 {
                                break;
                            }
                        }
                    }
                }
            });
            Ok(if hits.is_empty() {
                "(no matches)".into()
            } else {
                hits.join("\n")
            })
        }
        "shell" => {
            let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let timeout = args.get("timeout_ms").and_then(|v| v.as_u64());
            shell::run_shell_command(store, cmd, workdir, timeout, extra_env, &ctx.cancel)
                .await
                .map(|o| serde_json::to_string_pretty(&o).unwrap_or(o.output))
        }
        "git_diff" => Ok(capture_workspace_git_diff(workdir, 32_768)),
        "snapshot_rollback" => {
            let tree_id = args.get("tree_id").and_then(|v| v.as_str()).unwrap_or("");
            let paths: Vec<String> = args
                .get("paths")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            rollback_snapshot(workdir, tree_id, &paths)
                .map(|files| format!("Rolled back {} file(s) to snapshot {}", files.len(), tree_id))
        }
        "generate_image" => {
            let req = ImageGenerateRequest {
                prompt: args
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                aspect_ratio: args
                    .get("aspect_ratio")
                    .and_then(|v| v.as_str())
                    .unwrap_or("1:1")
                    .to_string(),
                output_path: args
                    .get("output_path")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                worker: args
                    .get("worker")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            };
            let mut ctx = ctx.clone();
            ctx.lane.get_or_insert_with(|| call_id.to_string());
            generate_image_from_manifest(&ctx, manifest, workdir, &req)
                .await
                .map(|rec| serde_json::to_string_pretty(&rec).unwrap_or(rec.output_path))
        }
        "delegate" => {
            let arg = |k: &str| args[k].as_str().unwrap_or("");
            crate::handoff::run_delegate(ctx, manifest, workdir, call_id, arg("to"), arg("task")).await
        }
        "launch_swarm" => {
            crate::handoff::run_chat_swarm(ctx, manifest, workdir, args).await
        }
        other => Err(format!("unknown tool: {}", other)),
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let out = match result {
        Ok(text) => ToolCallResult {
            tool: tool_name.into(),
            ok: true,
            denied: false,
            needs_approval: false,
            output: text,
            elapsed_ms,
        },
        Err(err) => ToolCallResult {
            tool: tool_name.into(),
            ok: false,
            denied: false,
            needs_approval: false,
            output: err,
            elapsed_ms,
        },
    };
    log_tool(store, session_id, &out, resource);
    ctx.tool_finished(call_id, out.ok, &out.output);
    out
}

fn log_tool(store: &HarnessStore, session_id: Option<&str>, res: &ToolCallResult, detail: &str) {
    store.record_telemetry(TelemetryEntry {
        id: new_id("tel"),
        ts_ms: now_epoch_ms(),
        session_id: session_id.map(|s| s.to_string()),
        category: if res.tool == "generate_image" {
            "image".into()
        } else {
            "tool".into()
        },
        name: res.tool.clone(),
        status: if res.ok {
            "ok".into()
        } else if res.denied {
            "denied".into()
        } else if res.needs_approval {
            "ask".into()
        } else {
            "error".into()
        },
        elapsed_ms: res.elapsed_ms,
        tokens: (res.output.len() as u64 + 3) / 4,
        detail: detail.to_string(),
    });
}

fn walk_files(dir: &Path, root: &Path, visit: &mut impl FnMut(&str)) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git" | "target" | "node_modules" | ".blood" | ".sweat-tmp"
        ) {
            continue;
        }
        if p.is_dir() {
            walk_files(&p, root, visit);
        } else if p.is_file() {
            if let Ok(rel) = p.strip_prefix(root) {
                let norm = rel.to_string_lossy().replace('\\', "/");
                visit(&norm);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PermissionConfig, PermissionRuleConfig};

    #[tokio::test]
    async fn generate_image_tool_asks_permission_before_drawing() {
        let dir = std::env::temp_dir().join(new_id("sweat_img_gate"));
        fs::create_dir_all(&dir).unwrap();
        let store = crate::store::HarnessStore::open(dir.join("store")).unwrap();
        let mut manifest = crate::config::HarnessManifest::default();
        manifest.image_workers.workers.insert(
            "gemini".into(),
            crate::config::ImageWorkerConfig { provider: "gemini".into(), api_key_env: "sk-test-123".into(), ..Default::default() },
        );
        manifest.image_workers.default = Some("gemini".into());
        let mut ctx = crate::run_ctx::RunCtx::detached(&store);
        let (id, cancel) = ctx.manager.start("chat", None, Some("s1".into()), "p").unwrap();
        ctx.run_id = id;
        ctx.cancel = cancel;
        ctx.session_id = Some("s1".into());
        ctx.approver = crate::run_ctx::Approver::Ui;
        let args = json!({ "prompt": "um gato", "aspect_ratio": "16:9" });

        // 1. The agent calls generate_image: the call blocks on an approval card.
        let call = {
            let (ctx, manifest, dir) = (ctx.clone(), manifest.clone(), dir.clone());
            tokio::spawn(async move {
                dispatch_tool(&ctx, &manifest, &dir, "c1", "generate_image", &args, &[]).await
            })
        };
        let mut approval_id = String::new();
        let mut card = Value::Null;
        for _ in 0..400 {
            if let Some(a) = ctx.manager.list().first().and_then(|r| r["approvals"][0].as_object().cloned()) {
                approval_id = a["approval_id"].as_str().unwrap().to_string();
                card = Value::Object(a);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!approval_id.is_empty(), "generate_image did not ask for permission");
        assert_eq!(card["action"], "generate_image");
        assert_eq!(card["resource"], "gemini");
        assert!(card["detail"].as_str().unwrap().contains("Proporção: 16:9"));
        assert!(card["detail"].as_str().unwrap().contains("um gato"));

        // 2. The user denies it: the tool fails as denied and no image is produced.
        ctx.manager.decide(&approval_id, crate::run_ctx::Decision::Deny, None).unwrap();
        let res = call.await.unwrap();
        assert!(!res.ok && res.denied);
        assert!(res.output.contains("denied"), "{}", res.output);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn relative_allow_rules_work_and_escapes_do_not() {
        let dir = std::env::temp_dir().join(new_id("sweat_perm"));
        fs::create_dir_all(dir.join("src")).unwrap();
        let rule = |r: &str, e: &str| PermissionRuleConfig {
            action: "edit".into(),
            resource: r.into(),
            effect: e.into(),
        };
        let policy = Policy::from_config(
            &PermissionConfig {
                default: "ask".into(),
                rules: vec![rule("src/*", "allow"), rule("*.env", "deny")],
            },
            &[],
        );
        let eval = |p: &str| evaluate_path(&policy, "edit", &dir, p).0;
        assert_eq!(eval("src/a.rs"), Effect::Allow);
        assert_eq!(eval("docs/a.md"), Effect::Ask);
        assert_eq!(eval("src/../../fora.rs"), Effect::Ask);
        assert_eq!(eval("src/x.env"), Effect::Deny);
        let _ = fs::remove_dir_all(dir);
    }
}
