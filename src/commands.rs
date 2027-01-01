use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::sweat_root_dir;
use crate::store::SessionRecord;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomSlashCommand {
    pub name: String,
    pub command: String,
    pub description: String,
    pub scope: String,
    pub path: String,
    pub profile: Option<String>,
    pub worker: Option<String>,
    pub body: String,
}

pub fn project_commands_dir(workdir: &Path) -> PathBuf {
    workdir.join(".sweat").join("commands")
}

pub fn user_commands_dir() -> PathBuf {
    sweat_root_dir().join("commands")
}

pub fn sanitize_command_slug(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('/');
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch == '-' || ch == '_' || ch == ' ') && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn parse_command_markdown(raw: &str, fallback_name: &str) -> (String, Option<String>, Option<String>, String) {
    let normalized = raw.replace("\r\n", "\n");
    if let Some(rest) = normalized.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---") {
            let fm = &rest[..end];
            let body = rest[end + 4..].trim_start_matches('\n').to_string();
            let mut desc = String::new();
            let mut profile = None;
            let mut worker = None;
            for line in fm.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
                    if val.is_empty() {
                        continue;
                    }
                    match key.as_str() {
                        "description" => desc = val,
                        "profile" => profile = Some(val),
                        "worker" => worker = Some(val),
                        _ => {}
                    }
                }
            }
            if desc.is_empty() {
                desc = format!("Custom prompt command /{}", fallback_name);
            }
            return (desc, profile, worker, body);
        }
    }
    let first_line = normalized
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().trim_start_matches('#').trim().chars().take(90).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Custom prompt command /{}", fallback_name));
    (first_line, None, None, normalized.trim().to_string())
}

fn scan_commands_dir(dir: &Path, scope: &str, map: &mut BTreeMap<String, CustomSlashCommand>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !ext.eq_ignore_ascii_case("md") {
            continue;
        }
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let slug = sanitize_command_slug(stem);
        if slug.is_empty() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&p) else {
            continue;
        };
        let (description, profile, worker, body) = parse_command_markdown(&raw, &slug);
        map.insert(
            slug.clone(),
            CustomSlashCommand {
                name: slug.clone(),
                command: format!("/{}", slug),
                description,
                scope: scope.to_string(),
                path: p.to_string_lossy().to_string(),
                profile,
                worker,
                body,
            },
        );
    }
}

/// Discovers custom slash commands from `~/.sweat/commands/*.md` and `<workdir>/.sweat/commands/*.md`.
/// Project commands take precedence over user commands with the same name.
pub fn list_custom_commands(workdir: &Path) -> Vec<CustomSlashCommand> {
    let mut map = BTreeMap::new();
    scan_commands_dir(&user_commands_dir(), "user", &mut map);
    scan_commands_dir(&project_commands_dir(workdir), "project", &mut map);
    map.into_values().collect()
}

pub fn save_custom_command(
    workdir: &Path,
    scope: &str,
    raw_name: &str,
    description: &str,
    body: &str,
) -> Result<CustomSlashCommand, String> {
    let slug = sanitize_command_slug(raw_name);
    if slug.is_empty() {
        return Err("command name must contain at least one letter or digit".into());
    }
    if body.trim().is_empty() {
        return Err("command prompt template cannot be empty".into());
    }
    let (dir, scope_norm) = match scope.trim().to_ascii_lowercase().as_str() {
        "" | "project" => (project_commands_dir(workdir), "project"),
        "user" | "global" => (user_commands_dir(), "user"),
        other => return Err(format!("invalid command scope '{}' (expected 'project' or 'user')", other)),
    };
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create commands dir: {}", e))?;
    let path = dir.join(format!("{}.md", slug));
    let desc = if description.trim().is_empty() {
        format!("Custom prompt /{}", slug)
    } else {
        description.trim().to_string()
    };
    let doc = format!("---\ndescription: {}\n---\n\n{}\n", desc, body.trim());
    fs::write(&path, &doc).map_err(|e| format!("failed to save command: {}", e))?;
    Ok(CustomSlashCommand {
        name: slug.clone(),
        command: format!("/{}", slug),
        description: desc,
        scope: scope_norm.into(),
        path: path.to_string_lossy().to_string(),
        profile: None,
        worker: None,
        body: body.trim().to_string(),
    })
}

pub fn delete_custom_command(workdir: &Path, scope: &str, raw_name: &str) -> Result<bool, String> {
    let slug = sanitize_command_slug(raw_name);
    if slug.is_empty() {
        return Err("invalid command name".into());
    }
    let dir = match scope.trim().to_ascii_lowercase().as_str() {
        "" | "project" => project_commands_dir(workdir),
        "user" | "global" => user_commands_dir(),
        other => return Err(format!("invalid command scope '{}'", other)),
    };
    let path = dir.join(format!("{}.md", slug));
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("failed to delete command: {}", e))?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Expands a custom command template with `$ARGUMENTS` substitution.
pub fn expand_command_template(cmd: &CustomSlashCommand, args: &str) -> String {
    let trimmed = args.trim();
    if cmd.body.contains("$ARGUMENTS") {
        cmd.body.replace("$ARGUMENTS", trimmed)
    } else if trimmed.is_empty() {
        cmd.body.clone()
    } else {
        format!("{}\n\n{}", cmd.body.trim_end(), trimmed)
    }
}

/// Renders a clean, shareable Markdown transcript of a Sweat Harness session.
pub fn export_session_markdown(session: &SessionRecord) -> String {
    let mut md = String::new();
    md.push_str(&format!("# {}\n\n", if session.title.trim().is_empty() { "Sweat Harness Session" } else { session.title.trim() }));
    md.push_str(&format!("- **Session ID:** `{}`\n", session.id));
    md.push_str(&format!("- **Workspace:** `{}`\n", session.workdir));
    md.push_str(&format!("- **Profile:** `{}`\n", session.profile));
    md.push_str(&format!(
        "- **Tokens:** {} prompt / {} completion ({} cache read)\n",
        session.total_prompt_tokens, session.total_completion_tokens, session.total_cache_read_tokens
    ));
    if session.total_cost_usd > 0.0 || session.total_cache_saved_usd > 0.0 {
        md.push_str(&format!(
            "- **Estimated Cost:** ${:.4} (saved ${:.4} via prompt caching)\n",
            session.total_cost_usd, session.total_cache_saved_usd
        ));
    }
    md.push_str("\n---\n\n");

    for msg in &session.messages {
        let heading = match msg.role.as_str() {
            "user" => "## User".to_string(),
            "assistant" => {
                let mut h = String::from("## Assistant");
                if let Some(ref w) = msg.worker {
                    h.push_str(&format!(" (`{}`)", w));
                }
                h
            }
            "tool" => format!("### Tool Result (`{}`)", msg.tool_name.as_deref().unwrap_or("tool")),
            other => format!("## {}", other),
        };
        md.push_str(&heading);
        md.push_str("\n\n");
        if msg.role == "tool" {
            let preview: String = msg.content.chars().take(2000).collect();
            md.push_str("```text\n");
            md.push_str(&preview);
            if msg.content.chars().count() > 2000 {
                md.push_str("\n... [truncated]");
            }
            md.push_str("\n```\n\n");
        } else {
            md.push_str(msg.content.trim());
            md.push_str("\n\n");
        }
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_commands_save_list_expand_and_delete() {
        let tmp = std::env::temp_dir().join(format!("sweat-cmd-test-{}", crate::store::new_id("t")));
        fs::create_dir_all(&tmp).unwrap();
        let saved = save_custom_command(
            &tmp,
            "project",
            "PR Review!",
            "Audit PR diff for bugs",
            "Inspect $ARGUMENTS and list any security or logic bugs.",
        )
        .unwrap();
        assert_eq!(saved.name, "pr-review");
        assert_eq!(saved.command, "/pr-review");
        assert_eq!(
            expand_command_template(&saved, "src/auth.rs"),
            "Inspect src/auth.rs and list any security or logic bugs."
        );
        let listed = list_custom_commands(&tmp);
        assert!(listed.iter().any(|c| c.name == "pr-review" && c.scope == "project"));
        assert!(delete_custom_command(&tmp, "project", "pr-review").unwrap());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn export_session_markdown_formats_transcript() {
        let sess = SessionRecord {
            id: "sess_demo".into(),
            title: "Fix Auth".into(),
            workdir: "/repo".into(),
            profile: "default-coder".into(),
            status: "completed".into(),
            created_at_ms: 0,
            updated_at_ms: 0,
            messages: vec![
                crate::store::SessionMessage {
                    id: "m1".into(),
                    role: "user".into(),
                    content: "Check token expiry".into(),
                    ..Default::default()
                },
                crate::store::SessionMessage {
                    id: "m2".into(),
                    role: "assistant".into(),
                    content: "Fixed off-by-one in JWT exp check.".into(),
                    worker: Some("claude".into()),
                    ..Default::default()
                },
            ],
            inbox: vec![],
            attempts: vec![],
            failover_timeline: String::new(),
            snapshots: vec![],
            total_prompt_tokens: 1200,
            total_completion_tokens: 300,
            total_cache_read_tokens: 800,
            total_cache_saved_usd: 0.0024,
            total_cost_usd: 0.0051,
            pinned: false,
        };
        let md = export_session_markdown(&sess);
        assert!(md.contains("# Fix Auth"));
        assert!(md.contains("Check token expiry"));
        assert!(md.contains("Fixed off-by-one in JWT exp check."));
        assert!(md.contains("saved $0.0024"));
    }
}
