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
            "Read a file from the workspace with line numbers. Defaults to the first 300 lines; pass start_line/end_line to inspect further sections.",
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
            "list_dir",
            "List files and subdirectories inside a workspace directory (read-only, skips .git/target/node_modules).",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative directory path (defaults to workspace root)" },
                    "max_depth": { "type": "integer", "description": "Depth to traverse (1-4, default 2)" }
                }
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
            "multi_edit",
            "Apply multiple exact text replacements to a single file atomically in one call.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "edits": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_string": { "type": "string" },
                                "new_string": { "type": "string" },
                                "replace_all": { "type": "boolean" }
                            },
                            "required": ["old_string", "new_string"]
                        }
                    }
                },
                "required": ["path", "edits"]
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
            "delete_file",
            "Delete a file inside the workspace (protected by shadow snapshots and permissions).",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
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
            "Search for text across workspace files (case-insensitive by default).",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "path": { "type": "string" },
                    "case_insensitive": { "type": "boolean" }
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
            "git_status",
            "Inspect current git branch and modified/untracked files (read-only).",
            json!({ "type": "object", "properties": {} }),
        ),
        tool_def(
            "git_diff",
            "Inspect current git diff of the workspace.",
            json!({ "type": "object", "properties": {} }),
        ),
        tool_def(
            "web_fetch",
            "Fetch a public http/https documentation page or raw file and return clean readable text.",
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "max_chars": { "type": "integer" }
                },
                "required": ["url"]
            }),
        ),
        tool_def(
            "todo_write",
            "Record or update your structured task checklist for complex multi-step work.",
            json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": { "type": "string" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "done"] }
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["todos"]
            }),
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
        tool_def(
            "mcp_list_tools",
            "Discover tools exposed by enabled Sweat Hub MCP servers (deferred loading; read-only). Pass optional server id or keyword query.",
            json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "Optional MCP server id to inspect" },
                    "query": { "type": "string", "description": "Optional keyword filter across tool names and descriptions" }
                }
            }),
        ),
        tool_def(
            "mcp_call_tool",
            "Invoke a tool from an enabled Sweat Hub MCP server discovered via mcp_list_tools.",
            json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP server id" },
                    "tool": { "type": "string", "description": "Exact MCP tool name" },
                    "arguments": { "type": "object", "description": "JSON arguments matching the tool inputSchema" }
                },
                "required": ["server", "tool"]
            }),
        ),
        tool_def(
            "memory_read",
            "Read persistent cross-session MEMORY.md for the current project (.sweat/MEMORY.md) or user (~/.sweat/memory/user.md).",
            json!({
                "type": "object",
                "properties": {
                    "scope": { "type": "string", "enum": ["project", "user"], "description": "Memory scope (default: project)" }
                }
            }),
        ),
        tool_def(
            "memory_save",
            "Persist durable project conventions, architecture decisions, or user preferences into cross-session MEMORY.md.",
            json!({
                "type": "object",
                "properties": {
                    "scope": { "type": "string", "enum": ["project", "user"], "description": "Memory scope (default: project)" },
                    "mode": { "type": "string", "enum": ["append", "replace"], "description": "Append new bullet(s) or replace curated file (default: append)" },
                    "content": { "type": "string", "description": "Concise Markdown note(s) to persist" }
                },
                "required": ["content"]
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
        "multi_edit" => format!("{} ({} edit(s))", s("path"), args["edits"].as_array().map(|a| a.len()).unwrap_or(0)),
        "delete_file" => format!("Delete {}", s("path")),
        "web_fetch" => s("url").to_string(),
        "write" => s("content").to_string(),
        "mcp_call_tool" => format!(
            "MCP {}/{}\n{}",
            s("server"),
            s("tool"),
            serde_json::to_string_pretty(&args["arguments"]).unwrap_or_else(|_| "{}".into())
        ),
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
        "mcp_call_tool" => Some(format!(
            "{}/{}",
            args["server"].as_str().unwrap_or("*"),
            args["tool"].as_str().unwrap_or("*")
        )),
        _ => None,
    };
    let raw_resource = ["path", "command", "url", "output_path", "tree_id", "pattern", "query"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .or(target.as_deref())
        .unwrap_or("*");
    let is_path = matches!(tool_name, "read" | "list_dir" | "edit" | "multi_edit" | "write" | "delete_file")
        || (matches!(tool_name, "grep" | "generate_image")
            && (args["path"].is_string() || args["output_path"].is_string()));
    let policy_action = match tool_name {
        "list_dir" | "git_status" | "mcp_list_tools" | "memory_read" => "read",
        "multi_edit" | "delete_file" => "edit",
        "mcp_call_tool" => "mcp",
        "memory_save" => "write",
        other => other,
    };
    let (effect, resource) = if is_path {
        evaluate_path(&policy, policy_action, workdir, raw_resource)
    } else {
        (
            policy.evaluate(policy_action, raw_resource),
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
    let mutates = matches!(
        tool_name,
        "edit" | "multi_edit" | "write" | "delete_file" | "shell" | "snapshot_rollback" | "generate_image" | "delegate" | "launch_swarm" | "mcp_call_tool" | "memory_save"
    );
    if ctx.read_only && mutates {
        return blocked(true, format!("{} is not available: this is a read-only turn (plan/review). Answer with text.", tool_name));
    }
    if tool_name == "shell" {
        let cmd_str = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(reason) = shell::check_hardline_shell_floor(cmd_str) {
            return blocked(true, reason.to_string());
        }
    }
    if effect == Effect::Deny {
        return blocked(
            true,
            format!("Permission denied by policy for {} ({})", tool_name, resource),
        );
    }
    // PreToolUse lifecycle hooks (exit 2 blocks tool execution with feedback to the model).
    if !manifest.hooks.is_empty() {
        let hook_path = if is_path { resource } else { "" };
        let pre = crate::hooks::run_hooks(
            &manifest.hooks,
            "PreToolUse",
            tool_name,
            hook_path,
            workdir,
            args,
            &ctx.cancel,
        )
        .await;
        if pre.blocked {
            return blocked(true, pre.block_reason);
        }
    }
    // Read-only planning/metadata tools never prompt; delegating & swarms ask per-tool.
    if effect == Effect::Ask && !ctx.turbo && !matches!(tool_name, "delegate" | "launch_swarm" | "todo_write" | "git_status" | "git_diff" | "mcp_list_tools" | "memory_read" | "memory_save") {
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
                    let all_lines: Vec<&str> = content.lines().collect();
                    let total = all_lines.len();
                    let start = args
                        .get("start_line")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1)
                        .max(1) as usize;
                    let explicit_end = args.get("end_line").and_then(|v| v.as_u64()).map(|v| v as usize);
                    let end = explicit_end.unwrap_or_else(|| (start + 299).min(total));
                    let mut body = all_lines
                        .iter()
                        .enumerate()
                        .filter(|(idx, _)| {
                            let ln = idx + 1;
                            ln >= start && ln <= end
                        })
                        .map(|(idx, line)| format!("{:4} | {}", idx + 1, line))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if end < total {
                        body.push_str(&format!(
                            "\n... [showing lines {}-{} of {}; pass start_line/end_line to read more]",
                            start, end, total
                        ));
                    }
                    body
                })
                .map_err(|e| format!("read error {}: {}", p.display(), e))
        }
        "list_dir" => {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
            let dir = if rel.is_empty() || rel == "." {
                workdir.to_path_buf()
            } else {
                resolve_workspace_path(workdir, rel)
            };
            let max_depth = args.get("max_depth").and_then(|v| v.as_u64()).unwrap_or(2).clamp(1, 4) as usize;
            let mut lines = Vec::new();
            list_dir_recursive(&dir, &dir, 0, max_depth, &mut lines);
            Ok(if lines.is_empty() {
                "(empty directory)".into()
            } else {
                lines.join("\n")
            })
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
        "multi_edit" => {
            let p = resolve_workspace_path(
                workdir,
                args.get("path").and_then(|v| v.as_str()).unwrap_or(""),
            );
            let edits = args.get("edits").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            if edits.is_empty() {
                Err("multi_edit requires a non-empty edits array".into())
            } else {
                match fs::read_to_string(&p) {
                    Err(e) => Err(format!("read error {}: {}", p.display(), e)),
                    Ok(original) => {
                        let mut total_repl = 0usize;
                        let mut last_err = None;
                        for (idx, item) in edits.iter().enumerate() {
                            let old_s = item["old_string"]
                                .as_str()
                                .or_else(|| item["old_text"].as_str())
                                .unwrap_or("");
                            let new_s = item["new_string"]
                                .as_str()
                                .or_else(|| item["new_text"].as_str())
                                .unwrap_or("");
                            let replace_all = item["replace_all"].as_bool().unwrap_or(false);
                            match edit::apply_exact_edit(&p, old_s, new_s, replace_all) {
                                Ok(o) => total_repl += o.replacements,
                                Err(e) => {
                                    // Roll back to original so multi_edit stays atomic on error
                                    let _ = fs::write(&p, &original);
                                    last_err = Some(format!("edit #{} failed (rolled back): {}", idx + 1, e));
                                    break;
                                }
                            }
                        }
                        match last_err {
                            Some(e) => Err(e),
                            None => Ok(format!(
                                "Applied {} edit(s) ({} replacement(s)) to {}",
                                edits.len(),
                                total_repl,
                                p.display()
                            )),
                        }
                    }
                }
            }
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
        "delete_file" => {
            let p = resolve_workspace_path(
                workdir,
                args.get("path").and_then(|v| v.as_str()).unwrap_or(""),
            );
            let real = real_path(&p);
            let root = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
            if !real.starts_with(&root) {
                Err("delete_file refuses paths outside the workspace".into())
            } else if real.is_dir() {
                Err("delete_file only deletes files, not directories".into())
            } else {
                fs::remove_file(&real)
                    .map(|_| format!("Deleted {}", real.display()))
                    .map_err(|e| format!("delete_file error {}: {}", real.display(), e))
            }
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
            let ci = args.get("case_insensitive").and_then(|v| v.as_bool()).unwrap_or(true);
            let needle = if ci { query.to_lowercase() } else { query.to_string() };
            let sub = args
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| resolve_workspace_path(workdir, s))
                .unwrap_or_else(|| workdir.to_path_buf());
            let mut hits = Vec::new();
            walk_files(&sub, workdir, &mut |rel| {
                if hits.len() >= 120 {
                    return;
                }
                let full = workdir.join(rel);
                if let Ok(content) = fs::read_to_string(&full) {
                    for (idx, line) in content.lines().enumerate() {
                        let matched = if ci {
                            line.to_lowercase().contains(&needle)
                        } else {
                            line.contains(&needle)
                        };
                        if matched {
                            let clipped: String = line.trim().chars().take(240).collect();
                            hits.push(format!("{}:{}: {}", rel, idx + 1, clipped));
                            if hits.len() >= 120 {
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
            shell::run_shell_command_with_sandbox(
                store,
                cmd,
                workdir,
                timeout,
                extra_env,
                &manifest.permissions.sandbox_mode,
                &ctx.cancel,
            )
            .await
            .map(|o| serde_json::to_string_pretty(&o).unwrap_or(o.output))
        }
        "git_status" => {
            let run_git = |a: &[&str]| {
                crate::proc::std_command("git")
                    .current_dir(workdir)
                    .args(["-c", "core.quotepath=false"])
                    .args(a)
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                    .unwrap_or_default()
            };
            let branch = run_git(&["rev-parse", "--abbrev-ref", "HEAD"]);
            let short = run_git(&["status", "--short"]);
            if branch.trim().is_empty() {
                Ok("Not a git repository.".into())
            } else {
                Ok(format!(
                    "Branch: {}\n{}",
                    branch.trim(),
                    if short.trim().is_empty() { "(working tree clean)" } else { short.trim_end() }
                ))
            }
        }
        "git_diff" => Ok(capture_workspace_git_diff(workdir, 32_768)),
        "web_fetch" => {
            let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
            let max_chars = args.get("max_chars").and_then(|v| v.as_u64()).unwrap_or(14_000).clamp(500, 40_000) as usize;
            if !url.starts_with("http://") && !url.starts_with("https://") {
                Err("web_fetch requires an http:// or https:// URL".into())
            } else {
                fetch_url_text(url, max_chars).await
            }
        }
        "todo_write" => {
            let todos = args
                .get("todos")
                .or_else(|| args.get("items"))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let lines: Vec<String> = todos
                .iter()
                .map(|t| {
                    let st = t["status"].as_str().unwrap_or("pending");
                    let icon = match st {
                        "done" | "completed" => "[x]",
                        "in_progress" => "[~]",
                        _ => "[ ]",
                    };
                    format!("{} {}", icon, t["content"].as_str().unwrap_or(""))
                })
                .collect();
            Ok(if lines.is_empty() {
                "Checklist cleared.".into()
            } else {
                lines.join("\n")
            })
        }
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
        "mcp_list_tools" => {
            let srv_filter = args.get("server").and_then(|v| v.as_str());
            let query = args.get("query").and_then(|v| v.as_str());
            let active = crate::mcp_client::active_mcp_servers(manifest);
            if active.is_empty() {
                Ok("No enabled Sweat Hub MCP servers are configured for Sweat Harness. Enable an MCP server in Settings -> Sweat Hub.".into())
            } else {
                let (tools, warnings) =
                    crate::mcp_client::list_active_mcp_tools(manifest, workdir, srv_filter, query).await;
                let mut lines = Vec::new();
                for t in &tools {
                    let req_keys: Vec<String> = t.input_schema["required"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                    let req_note = if req_keys.is_empty() {
                        String::new()
                    } else {
                        format!(" (required: {})", req_keys.join(", "))
                    };
                    lines.push(format!(
                        "- {}/{}{}: {}",
                        t.server_id,
                        t.name,
                        req_note,
                        t.description.chars().take(180).collect::<String>()
                    ));
                }
                if lines.is_empty() {
                    lines.push(format!(
                        "No MCP tools matched. Active servers: {}",
                        active.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(", ")
                    ));
                }
                if !warnings.is_empty() {
                    lines.push(format!("\nWarnings:\n- {}", warnings.join("\n- ")));
                }
                Ok(lines.join("\n"))
            }
        }
        "mcp_call_tool" => {
            let server_id = args.get("server").and_then(|v| v.as_str()).unwrap_or("").trim();
            let mcp_tool = args.get("tool").and_then(|v| v.as_str()).unwrap_or("").trim();
            let mcp_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if server_id.is_empty() || mcp_tool.is_empty() {
                Err("mcp_call_tool requires non-empty `server` and `tool`".into())
            } else if let Some(srv) = crate::mcp_client::active_mcp_servers(manifest)
                .into_iter()
                .find(|s| s.id.eq_ignore_ascii_case(server_id))
            {
                crate::mcp_client::call_server_tool(srv, workdir, mcp_tool, mcp_args).await
            } else {
                Err(format!(
                    "MCP server '{}' is not enabled or does not target Sweat Harness",
                    server_id
                ))
            }
        }
        "memory_read" => {
            let scope = args.get("scope").and_then(|v| v.as_str()).unwrap_or("project");
            crate::memory::memory_path_for_scope(workdir, scope).map(|p| {
                let text = crate::memory::read_memory_file(&p);
                if text.trim().is_empty() {
                    format!("(empty memory file at {})", p.display())
                } else {
                    text
                }
            })
        }
        "memory_save" => {
            let scope = args.get("scope").and_then(|v| v.as_str()).unwrap_or("project");
            let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("append");
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            crate::memory::save_memory_scope(workdir, scope, content, mode).map(|(p, bytes)| {
                format!("Saved {} bytes to {} memory ({})", bytes, scope, p.display())
            })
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
    let mut out = match result {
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
    // PostEdit / PostToolUse lifecycle hooks (success is silent; failure appends `<hook-feedback>`).
    if !manifest.hooks.is_empty() && !ctx.cancel.is_cancelled() {
        let hook_path = if is_path { resource } else { "" };
        let hook_payload = json!({ "tool": tool_name, "ok": out.ok, "path": hook_path });
        if out.ok && matches!(tool_name, "edit" | "multi_edit" | "write" | "delete_file") {
            let post_edit = crate::hooks::run_hooks(
                &manifest.hooks,
                "PostEdit",
                tool_name,
                hook_path,
                workdir,
                &hook_payload,
                &ctx.cancel,
            )
            .await;
            if !post_edit.feedback.is_empty() {
                out.output.push_str("\n\n");
                out.output.push_str(&post_edit.feedback);
            }
        }
        let post_tool = crate::hooks::run_hooks(
            &manifest.hooks,
            "PostToolUse",
            tool_name,
            hook_path,
            workdir,
            &hook_payload,
            &ctx.cancel,
        )
        .await;
        if !post_tool.feedback.is_empty() {
            out.output.push_str("\n\n");
            out.output.push_str(&post_tool.feedback);
        }
    }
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
        } else if res.tool.starts_with("mcp_") {
            "mcp".into()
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

/// True when a tool call is purely read-only and safe to execute in parallel with sibling reads.
pub fn is_read_only_tool(name: &str) -> bool {
    matches!(name, "read" | "list_dir" | "glob" | "grep" | "git_status" | "git_diff" | "todo_write" | "mcp_list_tools")
}

fn list_dir_recursive(dir: &Path, root: &Path, depth: usize, max_depth: usize, out: &mut Vec<String>) {
    if depth >= max_depth || out.len() >= 250 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if out.len() >= 250 {
            out.push("... [truncated]".into());
            return;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), ".git" | "target" | "node_modules" | ".blood" | ".sweat-tmp" | ".venv") {
            continue;
        }
        let p = entry.path();
        let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
        if p.is_dir() {
            out.push(format!("{}/", rel));
            list_dir_recursive(&p, root, depth + 1, max_depth, out);
        } else {
            let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push(format!("{} ({} B)", rel, sz));
        }
    }
}

async fn fetch_url_text(url: &str, max_chars: usize) -> Result<String, String> {
    let client = crate::providers::build_http_client()?;
    let resp = client
        .get(url)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("web_fetch failed: {}", e.without_url()))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("web_fetch HTTP {}", status.as_u16()));
    }
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw = resp.text().await.map_err(|e| format!("web_fetch read error: {}", e))?;
    let cleaned = if content_type.contains("html") {
        strip_html_tags(&raw)
    } else {
        raw
    };
    let clipped: String = cleaned.chars().take(max_chars).collect();
    if cleaned.chars().count() > max_chars {
        Ok(format!("{}\n\n... [truncated to {} chars]", clipped, max_chars))
    } else {
        Ok(clipped)
    }
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len().min(32_768));
    let mut in_tag = false;
    let mut skip_block = false;
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !in_tag && lower[i..].starts_with("<script") {
            skip_block = true;
            in_tag = true;
        } else if !in_tag && lower[i..].starts_with("<style") {
            skip_block = true;
            in_tag = true;
        } else if skip_block && (lower[i..].starts_with("</script>") || lower[i..].starts_with("</style>")) {
            skip_block = false;
            in_tag = true;
        }
        let ch = html[i..].chars().next().unwrap_or(' ');
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
            if !skip_block && !out.ends_with('\n') && !out.ends_with(' ') {
                out.push(' ');
            }
        } else if !in_tag && !skip_block {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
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
                sandbox_mode: "off".into(),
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

    #[tokio::test]
    async fn upgraded_tools_list_dir_multi_edit_delete_and_todo_work() {
        let dir = std::env::temp_dir().join(new_id("sweat_new_tools"));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
        fs::write(dir.join("sub/b.txt"), "hello").unwrap();
        let store = crate::store::HarnessStore::open(dir.join("store")).unwrap();
        let mut manifest = crate::config::HarnessManifest::default();
        manifest.permissions.default = "allow".into();
        let mut ctx = crate::run_ctx::RunCtx::detached(&store);
        ctx.turbo = true;

        // 1. list_dir
        let list = dispatch_tool(&ctx, &manifest, &dir, "c1", "list_dir", &json!({ "depth": 2 }), &[]).await;
        assert!(list.ok, "{}", list.output);
        assert!(list.output.contains("a.txt") && list.output.contains("sub/b.txt"), "{}", list.output);

        // 2. multi_edit atomic rollback on failed second edit
        let fail_edit = dispatch_tool(
            &ctx,
            &manifest,
            &dir,
            "c2",
            "multi_edit",
            &json!({
                "path": "a.txt",
                "edits": [
                    { "old_string": "alpha", "new_string": "ALPHA" },
                    { "old_string": "DOES_NOT_EXIST", "new_string": "X" }
                ]
            }),
            &[],
        )
        .await;
        assert!(!fail_edit.ok);
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "alpha\nbeta\ngamma\n");

        // 3. multi_edit succeeds atomically
        let ok_edit = dispatch_tool(
            &ctx,
            &manifest,
            &dir,
            "c3",
            "multi_edit",
            &json!({
                "path": "a.txt",
                "edits": [
                    { "old_string": "alpha", "new_string": "ALPHA" },
                    { "old_string": "gamma", "new_string": "GAMMA" }
                ]
            }),
            &[],
        )
        .await;
        assert!(ok_edit.ok, "{}", ok_edit.output);
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "ALPHA\nbeta\nGAMMA\n");

        // 4. delete_file refuses outside workspace, allows inside
        let esc = dispatch_tool(&ctx, &manifest, &dir, "c4", "delete_file", &json!({ "path": "../outside.txt" }), &[]).await;
        assert!(!esc.ok);
        let del = dispatch_tool(&ctx, &manifest, &dir, "c5", "delete_file", &json!({ "path": "sub/b.txt" }), &[]).await;
        assert!(del.ok, "{}", del.output);
        assert!(!dir.join("sub/b.txt").exists());

        // 5. todo_write formats checklist cleanly
        let todo = dispatch_tool(
            &ctx,
            &manifest,
            &dir,
            "c6",
            "todo_write",
            &json!({ "todos": [
                { "content": "Inspect code", "status": "done" },
                { "content": "Patch bug", "status": "in_progress" }
            ]}),
            &[],
        )
        .await;
        assert!(todo.ok && todo.output.contains("[x] Inspect code") && todo.output.contains("[~] Patch bug"), "{}", todo.output);

        // 6. strip_html_tags handles script/style + UTF-8 PT-BR accents without panicking
        let stripped = strip_html_tags("<html><style>body{color:red}</style><script>alert(1)</script><body><h1>Ação &amp; revisão</h1><p>Coração</p></body></html>");
        assert!(stripped.contains("Ação") && stripped.contains("Coração") && !stripped.contains("alert(1)") && !stripped.contains("color:red"));
        assert!(is_read_only_tool("list_dir") && is_read_only_tool("git_status") && !is_read_only_tool("multi_edit"));
        let _ = fs::remove_dir_all(dir);
    }
}
