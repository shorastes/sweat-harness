//! OS-Aware Process Sandbox Helper (Linux/WSL Bubblewrap, macOS Seatbelt, Windows workspace guard).
//!
//! Modes:
//! - `"off"` (default): standard shell execution with Hardline Safety Floor + Secret Scrubbing.
//! - `"workspace"`: OS-level filesystem isolation (read-only host, read-write only in `workdir` + temp)
//!   when `bwrap` (Linux) or `sandbox-exec` (macOS) is installed; graceful workspace-guard fallback otherwise.
//! - `"strict"`: same as `"workspace"` plus network namespace isolation (`--unshare-net` / Seatbelt deny network*).

use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::proc::{std_command, tokio_command};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    pub os: String,
    pub backend: String,
    pub available: bool,
    pub supports_network_isolation: bool,
    pub detail: String,
}

fn binary_in_path(name: &str) -> bool {
    std_command(if cfg!(windows) { "where" } else { "which" })
        .arg(name)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Probes native OS sandbox primitives available on this host.
pub fn detect_sandbox_capabilities() -> SandboxCapabilities {
    let os = std::env::consts::OS.to_string();
    if cfg!(target_os = "linux") {
        if binary_in_path("bwrap") {
            return SandboxCapabilities {
                os,
                backend: "bubblewrap".into(),
                available: true,
                supports_network_isolation: true,
                detail: "Linux Bubblewrap (bwrap) detected: read-only host FS + writable workspace + optional --unshare-net.".into(),
            };
        }
        return SandboxCapabilities {
            os,
            backend: "workspace-guard".into(),
            available: false,
            supports_network_isolation: false,
            detail: "Install `bubblewrap` (`bwrap`) for kernel-enforced filesystem & network isolation; Hardline Safety Floor + Secret Scrubbing active.".into(),
        };
    }
    if cfg!(target_os = "macos") {
        if binary_in_path("sandbox-exec") {
            return SandboxCapabilities {
                os,
                backend: "seatbelt".into(),
                available: true,
                supports_network_isolation: true,
                detail: "macOS Seatbelt (sandbox-exec) detected: read-only host FS + writable workspace + optional network block.".into(),
            };
        }
    }
    SandboxCapabilities {
        os,
        backend: "workspace-guard".into(),
        available: false,
        supports_network_isolation: false,
        detail: "Workspace confinement + Hardline Safety Floor + Host Secret Scrubbing active.".into(),
    }
}

/// Generates a minimal macOS Seatbelt SBPL profile confining writes strictly to `workdir` and temp dirs.
pub fn build_seatbelt_profile(workdir: &Path, block_network: bool) -> String {
    let wd = workdir.to_string_lossy().replace('\\', "/").replace('"', "\\\"");
    let net_rule = if block_network {
        "(deny network*)"
    } else {
        "(allow network*)"
    };
    format!(
        "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write* (subpath \"{}\") (subpath \"/tmp\") (subpath \"/private/tmp\") (subpath \"/dev\"))\n{}\n",
        wd, net_rule
    )
}

/// Builds a `tokio::process::Command` wrapped in the native OS sandbox when `mode` is
/// `"workspace"` or `"strict"` and the host supports it.
pub fn build_shell_command(mode: &str, command: &str, workdir: &Path) -> tokio::process::Command {
    let normalized = mode.trim().to_ascii_lowercase();
    let strict = normalized == "strict";
    let sandbox_on = matches!(normalized.as_str(), "workspace" | "strict");

    if sandbox_on && cfg!(target_os = "linux") && binary_in_path("bwrap") {
        let wd = workdir.to_string_lossy().to_string();
        let mut c = tokio_command("bwrap");
        c.args([
            "--ro-bind", "/", "/",
            "--bind", &wd, &wd,
            "--bind", "/tmp", "/tmp",
            "--dev", "/dev",
            "--proc", "/proc",
            "--chdir", &wd,
            "--die-with-parent",
        ]);
        if strict {
            c.arg("--unshare-net");
        }
        c.args(["--", "sh", "-lc", command]);
        c.env("SWEAT_SANDBOX_MODE", &normalized);
        return c;
    }

    if sandbox_on && cfg!(target_os = "macos") && binary_in_path("sandbox-exec") {
        let profile = build_seatbelt_profile(workdir, strict);
        let mut c = tokio_command("sandbox-exec");
        c.args(["-p", &profile, "sh", "-lc", command]);
        c.env("SWEAT_SANDBOX_MODE", &normalized);
        return c;
    }

    let mut c = if cfg!(windows) {
        let mut ps = tokio_command("powershell");
        let script = format!(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; {}\nif ($null -ne $LASTEXITCODE) {{ exit $LASTEXITCODE }}",
            command
        );
        ps.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        ps
    } else {
        let mut sh = tokio_command("sh");
        sh.args(["-lc", command]);
        sh
    };
    if sandbox_on {
        c.env("SWEAT_SANDBOX_MODE", &normalized);
        c.env("SWEAT_WORKSPACE_ROOT", workdir.to_string_lossy().as_ref());
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seatbelt_profile_confines_writes_and_network_in_strict_mode() {
        let p = build_seatbelt_profile(Path::new("/Users/dev/project"), true);
        assert!(p.contains("(deny file-write*)"));
        assert!(p.contains("/Users/dev/project"));
        assert!(p.contains("(deny network*)"));

        let p2 = build_seatbelt_profile(Path::new("/Users/dev/project"), false);
        assert!(p2.contains("(allow network*)"));
    }

    #[test]
    fn detects_sandbox_capabilities_without_panicking() {
        let caps = detect_sandbox_capabilities();
        assert!(!caps.os.is_empty());
        assert!(!caps.backend.is_empty());
    }
}
