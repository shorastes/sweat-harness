//! Process helpers shared by every module that launches a child process.
//!
//! On Windows the desktop app runs the sidecar without a console, so any child started without
//! `CREATE_NO_WINDOW` would flash a terminal window. Unix children get their own process group so a
//! cancelled run can take down the whole tree, not just the launcher.

use std::ffi::OsStr;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn std_command(program: impl AsRef<OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn tokio_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.kill_on_drop(true);
    cmd
}

/// Terminates `pid` and everything it started. CLIs are usually launchers (npm shims, Python
/// entry points), so killing only the direct child would leave the real agent running.
pub async fn kill_tree(pid: u32) {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = tokio_command("taskkill");
        c.args(["/PID", &pid.to_string(), "/T", "/F"]);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = tokio_command("kill");
        c.args(["-KILL", "--", &format!("-{}", pid)]);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), cmd.status()).await;
}

/// Truncates on a UTF-8 boundary (`String::truncate` panics in the middle of a character).
pub fn truncate_utf8(text: &mut String, max_bytes: usize) -> bool {
    if text.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// Writes through a sibling temp file so a crash never leaves a half-written file behind.
/// Retries the final rename briefly because Windows antivirus/indexers or concurrent readers
/// can momentarily hold the target path open (`ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION`).
pub fn atomic_write(path: &std::path::Path, body: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {}", parent.display(), e))?;
        }
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", crate::store::new_id("w")));
    let tmp = path.with_file_name(name);
    std::fs::write(&tmp, body).map_err(|e| format!("failed to write {}: {}", tmp.display(), e))?;
    let mut last_err = None;
    for attempt in 0..12u64 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let transient = matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AlreadyExists
                ) || matches!(e.raw_os_error(), Some(5 | 32 | 33));
                last_err = Some(e);
                if !transient || attempt == 11 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(15 * (attempt + 1)));
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(format!(
        "failed to replace {}: {}",
        path.display(),
        last_err.map(|e| e.to_string()).unwrap_or_else(|| "unknown error".into())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_respects_char_boundaries() {
        let mut s = "ação".to_string();
        assert!(truncate_utf8(&mut s, 2));
        assert_eq!(s, "a");
    }
}
