pub mod edit;
pub mod shell;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::config::HarnessManifest;
use crate::image_bridge::{generate_image_from_manifest, ImageGenerateRequest};
use crate::permission::{wildcard_match, Effect, Policy};
use crate::snapshot::{capture_workspace_git_diff, rollback_snapshot};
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

pub async fn dispatch_tool(
    store: &HarnessStore,
    manifest: &HarnessManifest,
    policy: &Policy,
    workdir: &Path,
    session_id: Option<&str>,
    tool_name: &str,
    args: &Value,
    auto_approve: bool,
    extra_env: &[(String, String)],
) -> ToolCallResult {
    let started = Instant::now();
    let resource = args
        .get("path")
        .or_else(|| args.get("command"))
        .or_else(|| args.get("output_path"))
        .or_else(|| args.get("tree_id"))
        .or_else(|| args.get("pattern"))
        .or_else(|| args.get("query"))
        .and_then(|v| v.as_str())
        .unwrap_or("*");

    let resolved_res = resolve_workspace_path(workdir, resource);
    let resolved_str = resolved_res.to_string_lossy();
    let effect = if matches!(tool_name, "read" | "edit" | "write") {
        policy.evaluate_all(tool_name, &[resource, resolved_str.as_ref()])
    } else {
        policy.evaluate(tool_name, resource)
    };
    if effect == Effect::Deny {
        let res = ToolCallResult {
            tool: tool_name.into(),
            ok: false,
            denied: true,
            needs_approval: false,
            output: format!("Permission denied by policy for {} ({})", tool_name, resource),
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
        log_tool(store, session_id, &res, resource);
        return res;
    }
    if effect == Effect::Ask && !auto_approve {
        let res = ToolCallResult {
            tool: tool_name.into(),
            ok: false,
            denied: false,
            needs_approval: true,
            output: format!(
                "Approval required for {} ({}). Re-run with --yes or approve in Sweat Harness UI.",
                tool_name, resource
            ),
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
        log_tool(store, session_id, &res, resource);
        return res;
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
            shell::run_shell_command(store, cmd, workdir, timeout, extra_env)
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
            generate_image_from_manifest(store, manifest, workdir, &req)
                .await
                .map(|rec| serde_json::to_string_pretty(&rec).unwrap_or(rec.output_path))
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
