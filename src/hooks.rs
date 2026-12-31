//! Lifecycle Hooks (`PreToolUse`, `PostToolUse`, `PostEdit`, `Stop`) following the
//! "success is silent, failure is verbose" enforcement pattern.
//!
//! - Exit `0`: silent pass (zero tokens injected into the conversation).
//! - Exit `2`: hard block on `PreToolUse` (returns reason to the model) or mandatory feedback on `Stop`/`Post*`.
//! - Any other non-zero exit: verbose feedback injected into `<hook-feedback>` so the agent self-corrects.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

use crate::config::HookConfig;
use crate::permission::wildcard_match;
use crate::proc::{kill_tree, tokio_command};
use crate::run_ctx::CancelToken;
use crate::tools::shell::scrub_secret_env;

const DEFAULT_HOOK_TIMEOUT_MS: u64 = 30_000;
const MAX_HOOK_OUTPUT_CHARS: usize = 6_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookExecution {
    pub hook_id: String,
    pub event: String,
    pub exit_code: Option<i32>,
    pub blocked: bool,
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub output: String,
}

#[derive(Debug, Clone, Default)]
pub struct HookBatchOutcome {
    pub blocked: bool,
    pub block_reason: String,
    pub feedback: String,
    pub executions: Vec<HookExecution>,
}

pub fn hook_matches(hook: &HookConfig, event: &str, tool: &str, path: &str) -> bool {
    if !hook.enabled || !hook.event.eq_ignore_ascii_case(event) {
        return false;
    }
    let pat = hook.matcher.trim();
    if pat.is_empty() || pat == "*" {
        return true;
    }
    let ci = cfg!(windows);
    wildcard_match(tool, pat, ci)
        || (!path.is_empty() && wildcard_match(path, pat, ci))
        || (!path.is_empty()
            && Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| wildcard_match(name, pat, ci)))
}

/// Runs a single lifecycle hook command with JSON context on stdin and `SWEAT_HOOK_*` env vars.
pub async fn run_single_hook(
    hook: &HookConfig,
    event: &str,
    tool: &str,
    path: &str,
    workdir: &Path,
    payload: &Value,
    cancel: &CancelToken,
) -> HookExecution {
    let started = Instant::now();
    let timeout = Duration::from_millis(hook.timeout_ms.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS).clamp(1_000, 180_000));
    let mut cmd = if cfg!(windows) {
        let mut c = tokio_command("powershell");
        let script = format!(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; {}\nif ($null -ne $LASTEXITCODE) {{ exit $LASTEXITCODE }}",
            hook.command
        );
        c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        c
    } else {
        let mut c = tokio_command("sh");
        c.args(["-lc", &hook.command]);
        c
    };

    cmd.current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    scrub_secret_env(&mut cmd);
    cmd.env("SWEAT_HOOK_EVENT", event)
        .env("SWEAT_HOOK_TOOL", tool)
        .env("SWEAT_HOOK_PATH", path)
        .env("SWEAT_HOOK_WORKDIR", workdir.to_string_lossy().as_ref());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return HookExecution {
                hook_id: hook.id.clone(),
                event: event.to_string(),
                exit_code: None,
                blocked: false,
                timed_out: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                output: format!("failed to spawn hook '{}': {}", hook.id, e),
            };
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        let body = json!({
            "event": event,
            "tool": tool,
            "path": path,
            "workdir": workdir.to_string_lossy(),
            "payload": payload,
        })
        .to_string();
        let _ = stdin.write_all(body.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let pid = child.id();
    let waiting = child.wait_with_output();
    tokio::pin!(waiting);
    let waited = tokio::select! {
        r = &mut waiting => Some(r),
        _ = tokio::time::sleep(timeout) => None,
        _ = cancel.cancelled() => None,
    };
    if waited.is_none() {
        if let Some(pid) = pid {
            kill_tree(pid).await;
        }
    }
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match waited {
        Some(Ok(out)) => {
            let code = out.status.code();
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&err);
            }
            let clipped: String = text.trim().chars().take(MAX_HOOK_OUTPUT_CHARS).collect();
            HookExecution {
                hook_id: hook.id.clone(),
                event: event.to_string(),
                exit_code: code,
                blocked: code == Some(2),
                timed_out: false,
                elapsed_ms,
                output: clipped,
            }
        }
        Some(Err(e)) => HookExecution {
            hook_id: hook.id.clone(),
            event: event.to_string(),
            exit_code: None,
            blocked: false,
            timed_out: false,
            elapsed_ms,
            output: format!("hook '{}' error: {}", hook.id, e),
        },
        None => HookExecution {
            hook_id: hook.id.clone(),
            event: event.to_string(),
            exit_code: None,
            blocked: false,
            timed_out: true,
            elapsed_ms,
            output: format!("hook '{}' timed out after {} ms", hook.id, timeout.as_millis()),
        },
    }
}

/// Executes all matching enabled hooks for an event.
/// Success (exit 0) stays silent; exit 2 blocks; any non-zero failure produces `<hook-feedback>`.
pub async fn run_hooks(
    hooks: &[HookConfig],
    event: &str,
    tool: &str,
    path: &str,
    workdir: &Path,
    payload: &Value,
    cancel: &CancelToken,
) -> HookBatchOutcome {
    let mut batch = HookBatchOutcome::default();
    let mut notes = Vec::new();
    for hook in hooks {
        if !hook_matches(hook, event, tool, path) {
            continue;
        }
        let ex = run_single_hook(hook, event, tool, path, workdir, payload, cancel).await;
        if ex.blocked {
            batch.blocked = true;
            let reason = if ex.output.is_empty() {
                format!("Blocked by {} hook '{}'", event, hook.id)
            } else {
                format!("Blocked by {} hook '{}': {}", event, hook.id, ex.output)
            };
            batch.block_reason = reason.clone();
            notes.push(format!(
                "<hook-feedback event=\"{}\" hook=\"{}\" status=\"blocked\">\n{}\n</hook-feedback>",
                event, hook.id, reason
            ));
            batch.executions.push(ex);
            if event.eq_ignore_ascii_case("PreToolUse") {
                break;
            }
        } else if ex.exit_code != Some(0) {
            let detail = if ex.output.is_empty() {
                format!("exited with {:?}", ex.exit_code)
            } else {
                ex.output.clone()
            };
            notes.push(format!(
                "<hook-feedback event=\"{}\" hook=\"{}\" exit=\"{}\">\n{}\n</hook-feedback>",
                event,
                hook.id,
                ex.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "err".into()),
                detail
            ));
            batch.executions.push(ex);
        } else {
            // Exit 0: silent success (zero token cost)
            batch.executions.push(ex);
        }
    }
    batch.feedback = notes.join("\n");
    batch
}

pub fn hook_presets() -> Vec<Value> {
    vec![
        json!({
            "id": "rust-check-on-edit",
            "event": "PostEdit",
            "matcher": "*.rs",
            "command": "cargo check --quiet",
            "description": "Run `cargo check` silently after editing Rust files; inject compiler errors back to the agent."
        }),
        json!({
            "id": "ts-typecheck-on-edit",
            "event": "PostEdit",
            "matcher": "*.ts*",
            "command": "npx tsc --noEmit",
            "description": "Run TypeScript typecheck after editing .ts/.tsx files."
        }),
        json!({
            "id": "py-ruff-on-edit",
            "event": "PostEdit",
            "matcher": "*.py",
            "command": "ruff check .",
            "description": "Lint Python files with Ruff after edits."
        }),
        json!({
            "id": "git-guard-pre-shell",
            "event": "PreToolUse",
            "matcher": "shell",
            "command": if cfg!(windows) {
                "$j = [Console]::In.ReadToEnd(); if ($j -match 'git push.*--force') { Write-Error 'Force push blocked by hook'; exit 2 }"
            } else {
                "grep -qi 'git push.*--force' && { echo 'Force push blocked by hook' >&2; exit 2; } || exit 0"
            },
            "description": "Block force-push commands before shell execution (exit 2)."
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_matcher_handles_tools_and_file_extensions() {
        let h = HookConfig {
            id: "rs".into(),
            event: "PostEdit".into(),
            matcher: "*.rs".into(),
            command: "echo ok".into(),
            enabled: true,
            timeout_ms: None,
        };
        assert!(hook_matches(&h, "PostEdit", "edit", "src/main.rs"));
        assert!(!hook_matches(&h, "PostEdit", "edit", "ui/app.js"));
        assert!(!hook_matches(&h, "PreToolUse", "edit", "src/main.rs"));
    }

    #[test]
    fn pre_tool_use_exit_2_blocks_and_exit_0_is_silent() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let wd = std::env::temp_dir();
            let cancel = CancelToken::new();
            let ok_hook = HookConfig {
                id: "pass".into(),
                event: "PostEdit".into(),
                matcher: "*".into(),
                command: if cfg!(windows) { "Write-Output 'quiet'; exit 0".into() } else { "echo quiet; exit 0".into() },
                enabled: true,
                timeout_ms: Some(10_000),
            };
            let pass = run_hooks(&[ok_hook], "PostEdit", "edit", "a.rs", &wd, &json!({}), &cancel).await;
            assert!(!pass.blocked);
            assert!(pass.feedback.is_empty(), "exit 0 must be silent");

            let block_hook = HookConfig {
                id: "blocker".into(),
                event: "PreToolUse".into(),
                matcher: "shell".into(),
                command: if cfg!(windows) { "Write-Error 'nope'; exit 2".into() } else { "echo nope >&2; exit 2".into() },
                enabled: true,
                timeout_ms: Some(10_000),
            };
            let res = run_hooks(&[block_hook], "PreToolUse", "shell", "rm -rf build", &wd, &json!({}), &cancel).await;
            assert!(res.blocked);
            assert!(res.block_reason.contains("nope"));
        });
    }
}
