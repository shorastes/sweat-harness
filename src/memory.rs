use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::sweat_root_dir;

const MAX_INJECTED_LINES: usize = 200;
const MAX_INJECTED_BYTES: usize = 16_384;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySnapshot {
    pub project_path: String,
    pub project_content: String,
    pub user_path: String,
    pub user_content: String,
}

pub fn project_memory_path(workdir: &Path) -> PathBuf {
    workdir.join(".sweat").join("MEMORY.md")
}

pub fn user_memory_path() -> PathBuf {
    sweat_root_dir().join("memory").join("user.md")
}

pub fn memory_path_for_scope(workdir: &Path, scope: &str) -> Result<PathBuf, String> {
    match scope.trim().to_ascii_lowercase().as_str() {
        "" | "project" => Ok(project_memory_path(workdir)),
        "user" | "global" => Ok(user_memory_path()),
        other => Err(format!(
            "invalid memory scope '{}' (expected 'project' or 'user')",
            other
        )),
    }
}

pub fn read_memory_file(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

pub fn load_memory_snapshot(workdir: &Path) -> MemorySnapshot {
    let p_path = project_memory_path(workdir);
    let u_path = user_memory_path();
    MemorySnapshot {
        project_path: p_path.to_string_lossy().to_string(),
        project_content: read_memory_file(&p_path),
        user_path: u_path.to_string_lossy().to_string(),
        user_content: read_memory_file(&u_path),
    }
}

pub fn save_memory_scope(
    workdir: &Path,
    scope: &str,
    content: &str,
    mode: &str,
) -> Result<(PathBuf, usize), String> {
    let path = memory_path_for_scope(workdir, scope)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create memory dir: {}", e))?;
    }
    let next = match mode.trim().to_ascii_lowercase().as_str() {
        "append" => {
            let existing = read_memory_file(&path);
            let trimmed_add = content.trim();
            if trimmed_add.is_empty() {
                return Err("memory content cannot be empty when appending".into());
            }
            if existing.trim().is_empty() {
                format!("{}\n", trimmed_add)
            } else {
                format!("{}\n\n{}\n", existing.trim_end(), trimmed_add)
            }
        }
        "" | "replace" => {
            if content.trim().is_empty() {
                String::new()
            } else {
                format!("{}\n", content.trim_end())
            }
        }
        other => {
            return Err(format!(
                "invalid memory write mode '{}' (expected 'append' or 'replace')",
                other
            ))
        }
    };
    fs::write(&path, &next).map_err(|e| format!("failed to write {}: {}", path.display(), e))?;
    Ok((path, next.len()))
}

fn truncate_memory_excerpt(raw: &str, max_lines: usize, max_bytes: usize) -> String {
    let mut out = String::new();
    let mut truncated = false;
    for (idx, line) in raw.lines().enumerate() {
        if idx >= max_lines || out.len() + line.len() + 1 > max_bytes {
            truncated = true;
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    if truncated {
        out.push_str("\n... [memory truncated; call memory_read/memory_save to curate]");
    }
    out
}

/// Builds the `<persistent-memory>` system prompt appendix injected automatically on every turn.
pub fn build_memory_system_appendix(workdir: &Path) -> String {
    let snap = load_memory_snapshot(workdir);
    let has_proj = !snap.project_content.trim().is_empty();
    let has_user = !snap.user_content.trim().is_empty();
    let mut out = String::from(
        "\n\n<persistent-memory>\nYou have persistent cross-session memory via `memory_read` and `memory_save` (scopes: `project` -> `.sweat/MEMORY.md`, `user` -> `~/.sweat/memory/user.md`). Save durable project conventions, build/test commands, architecture decisions, and user preferences when learned.",
    );
    if has_user {
        let excerpt = truncate_memory_excerpt(&snap.user_content, MAX_INJECTED_LINES / 2, MAX_INJECTED_BYTES / 2);
        out.push_str("\n\n### User Memory (~/.sweat/memory/user.md)\n");
        out.push_str(&excerpt);
    }
    if has_proj {
        let excerpt = truncate_memory_excerpt(&snap.project_content, MAX_INJECTED_LINES, MAX_INJECTED_BYTES);
        out.push_str("\n\n### Project Memory (.sweat/MEMORY.md)\n");
        out.push_str(&excerpt);
    }
    out.push_str("\n</persistent-memory>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_save_append_replace_and_prompt_injection() {
        let tmp = std::env::temp_dir().join(format!("sweat-mem-test-{}", crate::store::new_id("t")));
        fs::create_dir_all(&tmp).unwrap();
        let (p, _) = save_memory_scope(&tmp, "project", "- Always run cargo test", "append").unwrap();
        assert!(p.exists());
        save_memory_scope(&tmp, "project", "- Never enable tokio io-std on Windows GNU", "append").unwrap();
        let snap = load_memory_snapshot(&tmp);
        assert!(snap.project_content.contains("Always run cargo test"));
        assert!(snap.project_content.contains("tokio io-std"));

        let appendix = build_memory_system_appendix(&tmp);
        assert!(appendix.contains("<persistent-memory>"));
        assert!(appendix.contains("Always run cargo test"));

        save_memory_scope(&tmp, "project", "# Curated\n- Clean", "replace").unwrap();
        assert_eq!(load_memory_snapshot(&tmp).project_content.trim(), "# Curated\n- Clean");
        let _ = fs::remove_dir_all(&tmp);
    }
}
