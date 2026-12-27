use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

use crate::store::{new_id, HarnessStore};

pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const MAX_TIMEOUT_MS: u64 = 600_000;
pub const MAX_INLINE_OUTPUT_BYTES: usize = 16_384;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellOutput {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub truncated: bool,
    pub full_output_path: Option<String>,
    pub wall_time_ms: u64,
    pub output: String,
}

/// Executes a shell command with combined stdout+stderr, bounded timeout, and automatic
/// truncation to `~/.sweat/harness/tool-outputs/` (inspired by OpenCode's ShellTool).
pub async fn run_shell_command(
    store: &HarnessStore,
    command: &str,
    workdir: &Path,
    timeout_ms: Option<u64>,
    extra_env: &[(String, String)],
) -> Result<ShellOutput, String> {
    let limit = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS);
    let started = Instant::now();

    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-lc", command]);
        c
    };

    cmd.current_dir(workdir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn shell command: {}", e))?;

    let waited = tokio::time::timeout(Duration::from_millis(limit), child.wait_with_output()).await;
    let wall_time_ms = started.elapsed().as_millis() as u64;

    match waited {
        Ok(Ok(out)) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
            let err_str = String::from_utf8_lossy(&out.stderr);
            if !err_str.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&err_str);
            }

            let (output, truncated, full_output_path) = if combined.len() > MAX_INLINE_OUTPUT_BYTES {
                let file_path = store
                    .root()
                    .join("tool-outputs")
                    .join(format!("{}.log", new_id("sh")));
                let _ = fs::write(&file_path, &combined);
                let head: String = combined.chars().take(MAX_INLINE_OUTPUT_BYTES / 2).collect();
                let tail: String = combined
                    .chars()
                    .rev()
                    .take(MAX_INLINE_OUTPUT_BYTES / 2)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let preview = format!(
                    "{}\n\n... [output truncated: {} total bytes, full log saved to {}] ...\n\n{}",
                    head,
                    combined.len(),
                    file_path.display(),
                    tail
                );
                (
                    preview,
                    true,
                    Some(file_path.to_string_lossy().to_string()),
                )
            } else {
                (combined, false, None)
            };

            Ok(ShellOutput {
                exit_code: out.status.code(),
                timed_out: false,
                truncated,
                full_output_path,
                wall_time_ms,
                output,
            })
        }
        Ok(Err(e)) => Err(format!("shell execution failed: {}", e)),
        Err(_) => Ok(ShellOutput {
            exit_code: None,
            timed_out: true,
            truncated: false,
            full_output_path: None,
            wall_time_ms,
            output: format!(
                "Command timed out after {} ms and was terminated.",
                limit
            ),
        }),
    }
}
