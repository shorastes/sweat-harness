use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{harness_data_dir, user_home_dir};
use crate::proc::{std_command, truncate_utf8};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub tree_id: String,
    pub workdir: String,
    pub shadow_git_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotDiff {
    pub from_tree: String,
    pub to_tree: String,
    pub changed_files: Vec<String>,
    pub unified_diff: String,
}

/// Refuses snapshotting broad/unsafe roots (filesystem root, $HOME, or Sweat's own data dir),
/// following the OpenCode Snapshot safety invariant.
pub fn check_snapshot_safe(workdir: &Path) -> Result<PathBuf, String> {
    let canonical = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    if canonical.parent().is_none() {
        return Err(format!(
            "snapshots disabled: {} is filesystem root",
            canonical.display()
        ));
    }
    let home = fs::canonicalize(user_home_dir()).unwrap_or_else(|_| user_home_dir());
    if canonical == home {
        return Err(format!(
            "snapshots disabled: {} is user home directory",
            canonical.display()
        ));
    }
    let data = fs::canonicalize(harness_data_dir()).unwrap_or_else(|_| harness_data_dir());
    if data.starts_with(&canonical) || canonical.starts_with(&data) {
        return Err(format!(
            "snapshots disabled: {} overlaps Sweat Harness data directory",
            canonical.display()
        ));
    }
    Ok(canonical)
}

fn shadow_git_dir_for(workdir: &Path) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(workdir.to_string_lossy().as_bytes());
    let digest = hex::encode(hasher.finalize());
    harness_data_dir().join("snapshots").join(&digest[..16])
}

fn run_shadow_git(git_dir: &Path, work_tree: &Path, args: &[&str]) -> Result<String, String> {
    let out = std_command("git")
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", work_tree.display()))
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {:?} failed: {}", args, stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Never worth snapshotting, and Swarm worktrees would be recorded as broken submodules.
fn write_shadow_excludes(git_dir: &Path) {
    let info = git_dir.join("info");
    let _ = fs::create_dir_all(&info);
    let _ = fs::write(
        info.join("exclude"),
        ".sweat-tmp/\nnode_modules/\ntarget/\n.venv/\n",
    );
}

fn ensure_shadow_repo(git_dir: &Path) -> Result<(), String> {
    if git_dir.join("HEAD").exists() {
        write_shadow_excludes(git_dir);
        return Ok(());
    }
    fs::create_dir_all(git_dir)
        .map_err(|e| format!("failed to create shadow snapshot dir: {}", e))?;
    let out = std_command("git")
        .arg("init")
        .arg("--bare")
        .arg(git_dir)
        .output()
        .map_err(|e| format!("failed to initialize shadow git repo: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "git init --bare failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    write_shadow_excludes(git_dir);
    // Preserve exact bytes on Windows/macOS/Linux (never rewrite LF <-> CRLF during rollback)
    let _ = std_command("git")
        .arg(format!("--git-dir={}", git_dir.display()))
        .args(["config", "core.autocrlf", "false"])
        .output();
    let _ = std_command("git")
        .arg(format!("--git-dir={}", git_dir.display()))
        .args(["config", "core.safecrlf", "false"])
        .output();
    Ok(())
}

/// Captures the current workspace state into a content-addressed shadow Git tree
/// without touching or polluting the project's own `.git` history.
pub fn capture_snapshot(workdir: &Path) -> Result<SnapshotInfo, String> {
    let safe_dir = check_snapshot_safe(workdir)?;
    let shadow_dir = shadow_git_dir_for(&safe_dir);
    ensure_shadow_repo(&shadow_dir)?;

    // Stage all non-ignored files into the shadow index only
    run_shadow_git(&shadow_dir, &safe_dir, &["add", "-A", "--", "."])?;
    let tree_id = run_shadow_git(&shadow_dir, &safe_dir, &["write-tree"])?;

    Ok(SnapshotInfo {
        tree_id,
        workdir: safe_dir.to_string_lossy().to_string(),
        shadow_git_dir: shadow_dir.to_string_lossy().to_string(),
    })
}

/// Computes changed file paths and unified diff between two captured snapshot trees.
pub fn diff_snapshots(workdir: &Path, from_tree: &str, to_tree: &str) -> Result<SnapshotDiff, String> {
    let safe_dir = check_snapshot_safe(workdir)?;
    let shadow_dir = shadow_git_dir_for(&safe_dir);
    let names_raw = run_shadow_git(
        &shadow_dir,
        &safe_dir,
        &["diff-tree", "-r", "--name-only", from_tree, to_tree],
    )?;
    let changed_files: Vec<String> = names_raw
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let unified_diff = run_shadow_git(
        &shadow_dir,
        &safe_dir,
        &["diff-tree", "-p", from_tree, to_tree],
    )
    .unwrap_or_default();

    Ok(SnapshotDiff {
        from_tree: from_tree.to_string(),
        to_tree: to_tree.to_string(),
        changed_files,
        unified_diff,
    })
}

/// Instant rollback of workspace (or selected relative paths) to a previously captured shadow tree.
pub fn rollback_snapshot(
    workdir: &Path,
    tree_id: &str,
    paths: &[String],
) -> Result<Vec<String>, String> {
    let safe_dir = check_snapshot_safe(workdir)?;
    let shadow_dir = shadow_git_dir_for(&safe_dir);

    let current = capture_snapshot(&safe_dir)?;
    let diff = diff_snapshots(&safe_dir, tree_id, &current.tree_id)?;

    run_shadow_git(&shadow_dir, &safe_dir, &["read-tree", tree_id])?;
    if paths.is_empty() {
        run_shadow_git(&shadow_dir, &safe_dir, &["checkout-index", "-a", "-f"])?;
        // Remove files that did not exist in `tree_id`
        let in_tree = run_shadow_git(&shadow_dir, &safe_dir, &["ls-tree", "-r", "--name-only", tree_id])?;
        let keep: std::collections::HashSet<&str> = in_tree.lines().collect();
        for changed in &diff.changed_files {
            if !keep.contains(changed.as_str()) {
                let target = safe_dir.join(changed);
                let _ = fs::remove_file(&target);
            }
        }
        Ok(diff.changed_files)
    } else {
        let mut restored = Vec::new();
        for rel in paths {
            let res = run_shadow_git(
                &shadow_dir,
                &safe_dir,
                &["checkout-index", "-f", "--", rel.as_str()],
            );
            if res.is_err() {
                let _ = fs::remove_file(safe_dir.join(rel));
            }
            restored.push(rel.clone());
        }
        Ok(restored)
    }
}

/// Workspace changes including new files, which plain `git diff` leaves out (used for Auto-Failover
/// handoff, review and the diff panel).
pub fn capture_workspace_git_diff(workdir: &Path, max_bytes: usize) -> String {
    let git = |args: &[&str]| {
        std_command("git")
            .current_dir(workdir)
            .args(["-c", "core.quotepath=false"])
            .args(args)
            .output()
            .ok()
            .map(|o| (o.status, String::from_utf8_lossy(&o.stdout).to_string()))
    };
    // Falls back to the index in a repository without commits.
    let mut text = match git(&["diff", "--no-color", "HEAD"]) {
        Some((s, t)) if s.success() => t,
        _ => match git(&["diff", "--no-color"]) {
            Some((s, t)) if s.success() => t,
            _ => return String::new(),
        },
    };
    if let Some((_, files)) = git(&["ls-files", "--others", "--exclude-standard"]) {
        for f in files.lines().take(60) {
            if text.len() > max_bytes {
                break;
            }
            let small = fs::metadata(workdir.join(f)).is_ok_and(|m| m.len() < 256 * 1024);
            if small {
                if let Some((_, d)) = git(&["diff", "--no-color", "--no-index", "--", "/dev/null", f]) {
                    text.push_str(&d);
                }
            }
        }
    }
    if truncate_utf8(&mut text, max_bytes) {
        text.push_str("\n... [diff truncated]");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::new_id;

    #[test]
    fn shadow_snapshot_capture_diff_and_rollback() {
        let _home = crate::config::test_home();
        let dir = std::env::temp_dir().join(new_id("sweat_snap_test"));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hello.txt");
        fs::write(&file, "v1\n").unwrap();

        let s1 = capture_snapshot(&dir).expect("capture s1");
        fs::write(&file, "v2\n").unwrap();
        let extra = dir.join("added.txt");
        fs::write(&extra, "temp\n").unwrap();

        let s2 = capture_snapshot(&dir).expect("capture s2");
        assert_ne!(s1.tree_id, s2.tree_id);

        let diff = diff_snapshots(&dir, &s1.tree_id, &s2.tree_id).expect("diff");
        assert!(diff.changed_files.iter().any(|f| f == "hello.txt"));
        assert!(diff.changed_files.iter().any(|f| f == "added.txt"));

        rollback_snapshot(&dir, &s1.tree_id, &[]).expect("rollback");
        assert_eq!(fs::read_to_string(&file).unwrap(), "v1\n");
        assert!(!extra.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_diff_includes_untracked_files() {
        let dir = std::env::temp_dir().join(new_id("sweat_diff_test"));
        fs::create_dir_all(&dir).unwrap();
        std_command("git").current_dir(&dir).args(["init", "-q"]).output().unwrap();
        fs::write(dir.join("novo.txt"), "conteúdo\n").unwrap();
        let diff = capture_workspace_git_diff(&dir, 4096);
        assert!(diff.contains("+conteúdo"), "{diff}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_home_directory_snapshot() {
        let _home = crate::config::test_home();
        let home = user_home_dir();
        assert!(check_snapshot_safe(&home).is_err());
    }
}
