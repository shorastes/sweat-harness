//! Finds the agent CLIs actually installed on this machine.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::cli_bridge::{preset, PRESETS};
use crate::proc::tokio_command;

#[derive(Debug, Clone, Serialize)]
pub struct DetectedCli {
    pub id: String,
    pub label: String,
    pub command: String,
    pub path: String,
    /// Other copies found later in the search order.
    pub alternatives: Vec<String>,
    pub version: Option<String>,
    /// "cli-bridge" | "local"
    pub kind: String,
    /// Output contract checked against a real install (false = best-effort preset).
    pub verified: bool,
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Real home directory. `SWEAT_HOME_OVERRIDE` relocates Sweat's data, not the installed CLIs.
pub fn real_home() -> Option<PathBuf> {
    env_path("USERPROFILE").or_else(|| env_path("HOME"))
}

/// Default install locations that are frequently missing from `PATH` (GUI launches in particular).
fn extra_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(local) = env_path("LOCALAPPDATA") {
        for sub in [
            r"Programs\OpenAI\Codex\bin",
            r"hermes\bin",
            r"agy\bin",
            r"Programs\Ollama",
            r"Programs\opencode",
            r"pnpm",
        ] {
            dirs.push(local.join(sub));
        }
    }
    if let Some(roaming) = env_path("APPDATA") {
        dirs.push(roaming.join("npm"));
    }
    if let Some(home) = real_home() {
        for sub in [
            ".local/bin",
            ".opencode/bin",
            ".bun/bin",
            ".cargo/bin",
            ".npm-global/bin",
            ".grok/bin",
            "bin",
        ] {
            dirs.push(home.join(sub));
        }
    }
    if cfg!(unix) {
        for d in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/snap/bin"] {
            dirs.push(PathBuf::from(d));
        }
    }
    dirs
}

fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(extra_dirs());
    dirs
}

fn executable_exts() -> Vec<String> {
    if !cfg!(windows) {
        return vec![String::new()];
    }
    // Only formats CreateProcess/cmd.exe can launch; PATHEXT also lists .JS, .VBS, .MSC...
    let supported = [".com", ".exe", ".bat", ".cmd"];
    let raw = std::env::var("PATHEXT").unwrap_or_default();
    let mut exts: Vec<String> = raw
        .split(';')
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| supported.contains(&e.as_str()))
        .collect();
    for e in [".exe", ".cmd", ".bat"] {
        if !exts.iter().any(|x| x == e) {
            exts.push(e.to_string());
        }
    }
    exts
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// On Windows npm drops an extensionless POSIX script next to `name.cmd`; it is not launchable, so
/// a bare name only ever matches through an executable extension.
fn with_exts(base: &Path, exts: &[String]) -> Option<PathBuf> {
    let has_known_ext = base
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .is_some_and(|e| exts.contains(&e));
    if (has_known_ext || cfg!(unix)) && is_executable(base) {
        return Some(base.to_path_buf());
    }
    exts.iter().filter(|e| !e.is_empty()).find_map(|ext| {
        let mut name = base.as_os_str().to_os_string();
        name.push(ext);
        let p = PathBuf::from(name);
        is_executable(&p).then_some(p)
    })
}

pub fn resolve_in(command: &str, dirs: &[PathBuf]) -> Vec<PathBuf> {
    let exts = executable_exts();
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some(p) = with_exts(&dir.join(command), &exts) {
            let same = |a: &PathBuf| {
                let plain = |x: &Path| x.to_string_lossy().replace('\\', "/").to_lowercase();
                plain(a) == plain(&p)
            };
            if !found.iter().any(same) {
                found.push(p);
            }
        }
    }
    found
}

/// Resolves a worker `command` (bare name, `~/path` or absolute path) to a launchable file.
pub fn resolve_command(command: &str) -> Option<PathBuf> {
    let command = command.trim().trim_matches('"');
    if command.is_empty() {
        return None;
    }
    if command.contains('/') || command.contains('\\') {
        let path = if let Some(rest) = command
            .strip_prefix("~/")
            .or_else(|| command.strip_prefix("~\\"))
        {
            real_home()?.join(rest)
        } else {
            PathBuf::from(command)
        };
        return with_exts(&path, &executable_exts());
    }
    resolve_in(command, &search_dirs()).into_iter().next()
}

/// File-system only scan; cheap enough to run while loading the manifest.
/// Like `resolve_command`, but skips a script placed in front of the original program. Such wrappers
/// often redirect a CLI to another model provider, where its own tools (image generation) are gone.
pub fn resolve_native(command: &str) -> Option<PathBuf> {
    let first = resolve_command(command)?;
    let is_script = |p: &Path| {
        p.extension().is_some_and(|e| ["cmd", "bat"].contains(&e.to_string_lossy().to_ascii_lowercase().as_str()))
    };
    if !is_script(&first) || command.contains(['/', '\\']) {
        return Some(first);
    }
    resolve_in(command, &search_dirs()).into_iter().find(|p| !is_script(p)).or(Some(first))
}

pub fn scan_installed() -> Vec<DetectedCli> {
    let dirs = search_dirs();
    let mut out: Vec<DetectedCli> = PRESETS
        .iter()
        .filter_map(|p| {
            let mut paths = resolve_in(p.command, &dirs).into_iter();
            let first = paths.next()?;
            Some(DetectedCli {
                id: p.id.into(),
                label: p.label.into(),
                command: p.command.into(),
                path: first.to_string_lossy().into(),
                alternatives: paths.map(|x| x.to_string_lossy().into()).collect(),
                version: None,
                kind: "cli-bridge".into(),
                verified: p.verified,
            })
        })
        .collect();
    let mut ollama = resolve_in("ollama", &dirs).into_iter();
    if let Some(p) = ollama.next() {
        out.push(DetectedCli {
            id: "ollama".into(),
            label: "Ollama (modelos locais)".into(),
            command: "ollama".into(),
            path: p.to_string_lossy().into(),
            alternatives: ollama.map(|x| x.to_string_lossy().into()).collect(),
            version: None,
            kind: "local".into(),
            verified: true,
        });
    }
    out
}

async fn read_version(path: String) -> Option<String> {
    let program = crate::cli_bridge::Launcher::new(Path::new(&path));
    let mut cmd = tokio_command(&program.program);
    cmd.args(&program.prefix)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .ok()?
        .ok()?;
    let text = if !out.stdout.is_empty() {
        out.stdout
    } else if out.status.success() {
        out.stderr
    } else {
        return None;
    };
    String::from_utf8_lossy(&text)
        .lines()
        .map(str::trim)
        .find(|l| {
            !l.is_empty()
                && !l.starts_with("node:internal")
                && !l.starts_with("Error:")
                && !l.starts_with("Traceback")
        })
        .map(|l| l.chars().take(120).collect())
}

/// Full scan with versions, probed in parallel.
pub async fn detect_all() -> Vec<DetectedCli> {
    let mut found = tokio::task::spawn_blocking(scan_installed)
        .await
        .unwrap_or_default();
    let handles: Vec<_> = found
        .iter()
        .map(|c| tokio::spawn(read_version(c.path.clone())))
        .collect();
    for (cli, h) in found.iter_mut().zip(handles) {
        cli.version = h.await.ok().flatten();
    }
    found
}

pub fn known_ids() -> Vec<(&'static str, &'static str)> {
    let mut v: Vec<_> = PRESETS.iter().map(|p| (p.id, p.label)).collect();
    v.push(("ollama", "Ollama (modelos locais)"));
    v
}

/// Worker configuration used by the one-click "activate" button.
pub fn worker_for(cli_id: &str) -> Option<(String, crate::config::WorkerConfig)> {
    use crate::config::WorkerConfig;
    if cli_id == "ollama" {
        return Some((
            "ollama-local".into(),
            WorkerConfig {
                worker_type: "local".into(),
                router: Some("ollama-local".into()),
                role: Some("mechanical".into()),
                context_window: Some(32_768),
                ..Default::default()
            },
        ));
    }
    let p = preset(cli_id)?;
    Some((
        p.worker_id.to_string(),
        WorkerConfig {
            worker_type: "cli-bridge".into(),
            command: Some(p.command.into()),
            preset: Some(p.id.into()),
            role: Some(p.role.into()),
            context_window: Some(p.context_window),
            ..Default::default()
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_only_launchable_files() {
        let dir = std::env::temp_dir().join(crate::store::new_id("sweat_cli"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fakecli"), "#!/bin/sh\necho hi\n").unwrap();
        let dirs = vec![dir.clone()];
        if cfg!(windows) {
            // The extensionless npm shim must be ignored on Windows.
            assert!(resolve_in("fakecli", &dirs).is_empty());
            std::fs::write(dir.join("fakecli.cmd"), "@echo hi\r\n").unwrap();
            let hit = resolve_in("fakecli", &dirs);
            assert_eq!(hit.len(), 1);
            assert!(hit[0].to_string_lossy().ends_with("fakecli.cmd"));
            let abs = dir.join("fakecli").to_string_lossy().to_string();
            assert!(resolve_command(&abs).is_some());
        } else {
            assert!(resolve_in("fakecli", &dirs).is_empty(), "not executable");
        }
        assert!(resolve_command("definitely-not-a-real-cli-xyz").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_preset_can_be_activated() {
        for (id, _) in known_ids() {
            assert!(worker_for(id).is_some(), "{id}");
        }
    }
}
