use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::config::{sweat_root_dir, HarnessManifest};
use crate::store::SessionMessage;

/// Reserve thresholds adapted from our OpenCode clean-room specification:
/// keep at least 15% of the model context window (and at least 16,000 tokens) free.
pub const RESERVE_SHARE: f64 = 0.15;
pub const RESERVE_MIN_TOKENS: u64 = 16_000;
pub const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;
pub const SHRINK_STEPS: &[f64] = &[0.85, 0.70, 0.50, 0.35];
pub const TRANSCRIPT_CLIP_CHARS: usize = 2_000;

/// Fast character-based token estimate (~4 chars/token, floor 1 for non-empty text).
pub fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    ((text.len() as u64) + 3) / 4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBucket {
    pub id: String,
    pub label: String,
    pub tokens: u64,
    pub chars: usize,
    pub count: usize,
    pub items: Vec<ContextItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextItem {
    pub id: String,
    pub label: String,
    pub tokens: u64,
    pub chars: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextUsageReport {
    pub context_window: u64,
    pub reserve_tokens: u64,
    pub total_tokens: u64,
    pub utilization_pct: f64,
    pub needs_compaction: bool,
    pub buckets: Vec<ContextBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectedContext {
    pub system_appendix: String,
    pub selected_skills: Vec<ContextItem>,
    pub selected_instructions: Vec<ContextItem>,
    pub selected_mcps: Vec<String>,
    pub total_tokens: u64,
}

/// Computes OpenCode-inspired X-Ray token attribution across System, Instructions, Skills, Tools, Files, and Messages.
pub fn analyze_context_usage(
    system_prompt: &str,
    injected: &InjectedContext,
    tool_schemas_chars: usize,
    messages: &[SessionMessage],
    context_window: u64,
) -> ContextUsageReport {
    let window = if context_window == 0 {
        DEFAULT_CONTEXT_WINDOW
    } else {
        context_window
    };
    let reserve = ((window as f64 * RESERVE_SHARE) as u64).max(RESERVE_MIN_TOKENS);

    let sys_tokens = estimate_tokens(system_prompt);
    let instr_tokens: u64 = injected.selected_instructions.iter().map(|i| i.tokens).sum();
    let instr_chars: usize = injected.selected_instructions.iter().map(|i| i.chars).sum();
    let skill_tokens: u64 = injected.selected_skills.iter().map(|i| i.tokens).sum();
    let skill_chars: usize = injected.selected_skills.iter().map(|i| i.chars).sum();
    let tools_tokens = ((tool_schemas_chars as u64) + 3) / 4;

    let mut msg_tokens = 0u64;
    let mut msg_chars = 0usize;
    let mut tool_out_tokens = 0u64;
    let mut tool_out_chars = 0usize;
    let mut msg_items = Vec::new();
    let mut tool_items = Vec::new();

    for m in messages {
        let tok = if m.tokens_est > 0 {
            m.tokens_est
        } else {
            estimate_tokens(&m.content)
        };
        if m.role == "tool" {
            tool_out_tokens += tok;
            tool_out_chars += m.content.len();
            tool_items.push(ContextItem {
                id: m.id.clone(),
                label: m.tool_name.clone().unwrap_or_else(|| "tool".into()),
                tokens: tok,
                chars: m.content.len(),
            });
        } else {
            msg_tokens += tok;
            msg_chars += m.content.len();
            msg_items.push(ContextItem {
                id: m.id.clone(),
                label: format!("{}: {}", m.role, snip(&m.content, 48)),
                tokens: tok,
                chars: m.content.len(),
            });
        }
    }

    let buckets = vec![
        ContextBucket {
            id: "system".into(),
            label: "System Prompt".into(),
            tokens: sys_tokens,
            chars: system_prompt.len(),
            count: 1,
            items: vec![ContextItem {
                id: "system".into(),
                label: "Active Harness System Prompt".into(),
                tokens: sys_tokens,
                chars: system_prompt.len(),
            }],
        },
        ContextBucket {
            id: "instructions".into(),
            label: "Instructions".into(),
            tokens: instr_tokens,
            chars: instr_chars,
            count: injected.selected_instructions.len(),
            items: injected.selected_instructions.clone(),
        },
        ContextBucket {
            id: "skills".into(),
            label: "Skills (Dynamic)".into(),
            tokens: skill_tokens,
            chars: skill_chars,
            count: injected.selected_skills.len(),
            items: injected.selected_skills.clone(),
        },
        ContextBucket {
            id: "tools".into(),
            label: "Tools & MCP Outputs".into(),
            tokens: tools_tokens + tool_out_tokens,
            chars: tool_schemas_chars + tool_out_chars,
            count: tool_items.len() + injected.selected_mcps.len(),
            items: tool_items,
        },
        ContextBucket {
            id: "messages".into(),
            label: "Conversation".into(),
            tokens: msg_tokens,
            chars: msg_chars,
            count: msg_items.len(),
            items: msg_items,
        },
    ];

    let total_tokens: u64 = buckets.iter().map(|b| b.tokens).sum();
    let utilization_pct = ((total_tokens as f64 / window as f64) * 100.0).min(100.0);
    let threshold = window.saturating_sub(reserve);

    ContextUsageReport {
        context_window: window,
        reserve_tokens: reserve,
        total_tokens,
        utilization_pct,
        needs_compaction: total_tokens >= threshold,
        buckets,
    }
}

/// Returns true when a Sweat Hub item's `targets` list applies to Sweat Harness
/// (empty `targets` means global / all agents).
pub fn targets_harness(targets: &[String]) -> bool {
    targets.is_empty()
        || targets.iter().any(|t| {
            let l = t.trim().to_ascii_lowercase();
            l == "harness" || l == "sweat-harness" || l == "sweat_harness" || l == "all"
        })
}

/// Builds a compact, high-signal `<environment>` block for API-key and local LLM workers so they
/// always know the OS/shell syntax, workspace layout, Git branch/status, and repo AGENTS.md/CLAUDE.md
/// without wasting initial tool calls discovering basic facts.
pub fn build_workspace_environment_context(workdir: &Path) -> String {
    let os_line = if cfg!(windows) {
        "OS: Windows | Shell: PowerShell 5.1 (use `;` instead of `&&`, use PowerShell cmdlets instead of POSIX flags)"
    } else if cfg!(target_os = "macos") {
        "OS: macOS | Shell: sh"
    } else {
        "OS: Linux | Shell: sh"
    };

    let mut top_entries: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(workdir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if matches!(
                name.as_str(),
                ".git" | "target" | "node_modules" | ".sweat-tmp" | ".venv" | ".blood"
            ) {
                continue;
            }
            let suffix = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                "/"
            } else {
                ""
            };
            top_entries.push(format!("{}{}", name, suffix));
        }
    }
    top_entries.sort();
    let total_entries = top_entries.len();
    top_entries.truncate(40);

    let git_line = crate::proc::std_command("git")
        .current_dir(workdir)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            let branch = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let dirty = crate::proc::std_command("git")
                .current_dir(workdir)
                .args(["status", "--porcelain"])
                .output()
                .ok()
                .filter(|s| s.status.success())
                .map(|s| String::from_utf8_lossy(&s.stdout).lines().count())
                .unwrap_or(0);
            format!("Git: branch `{}` ({} modified/untracked file(s))", branch, dirty)
        })
        .unwrap_or_else(|| "Git: not a git repository".into());

    let mut out = format!(
        "<environment>\n{}\nWorkspace: {}\n{}\nTop-level files ({}): {}\n\nTool tips:\n- Use `list_dir`, `glob`, `grep`, `read`, `git_status`, and `git_diff` for fast read-only exploration (parallelized automatically).\n- Use `edit` or `multi_edit` for surgical edits, `write` for new files, `delete_file` to remove files, `todo_write` to track multi-step plans, and `web_fetch` to read documentation URLs.\n- Always verify code changes with build/test commands via `shell` before finishing.\n</environment>",
        os_line,
        workdir.display(),
        git_line,
        total_entries,
        if top_entries.is_empty() {
            "(empty)".into()
        } else {
            top_entries.join(", ")
        }
    );

    // Auto-inject project-level AGENTS.md or CLAUDE.md if present in the repo root (capped safely).
    for fname in ["AGENTS.md", "CLAUDE.md"] {
        let p = workdir.join(fname);
        if let Ok(raw) = fs::read_to_string(&p) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let capped: String = trimmed.chars().take(6000).collect();
                out.push_str(&format!(
                    "\n\n<project-instructions file=\"{}\">\n{}\n</project-instructions>",
                    fname, capped
                ));
                break;
            }
        }
    }

    out
}

/// Dynamic Context Loading (Part 2.5):
/// Scores Sweat Hub skills/instructions installed in `sweat.yaml` / `~/.sweat/packages/`
/// against the active prompt keywords so only relevant items are injected (saving tokens).
pub fn load_dynamic_context(
    manifest: &HarnessManifest,
    prompt: &str,
    max_skills: usize,
) -> InjectedContext {
    let prompt_tokens = tokenize_keywords(prompt);
    let packages_root = sweat_root_dir().join("packages");

    let mut scored_skills: Vec<(usize, ContextItem, String)> = Vec::new();
    for sk in &manifest.skills {
        if !sk.enabled || !targets_harness(&sk.targets) {
            continue;
        }
        let score = score_relevance(&prompt_tokens, &sk.id, sk.description.as_deref(), &sk.tags);
        if score == 0 && !prompt_tokens.is_empty() {
            continue;
        }
        let body = read_item_markdown_from_root(&packages_root, sk);
        let chars = body.len();
        let tokens = estimate_tokens(&body);
        scored_skills.push((
            score,
            ContextItem {
                id: sk.id.clone(),
                label: sk.id.clone(),
                tokens,
                chars,
            },
            body,
        ));
    }
    scored_skills.sort_by(|a, b| b.0.cmp(&a.0));
    scored_skills.truncate(max_skills);

    let mut selected_instructions = Vec::new();
    let mut appendix = String::new();

    for ins in &manifest.instructions {
        if !ins.enabled || !targets_harness(&ins.targets) {
            continue;
        }
        let body = read_item_markdown_from_root(&packages_root, ins);
        if body.is_empty() {
            continue;
        }
        let tokens = estimate_tokens(&body);
        selected_instructions.push(ContextItem {
            id: ins.id.clone(),
            label: ins.id.clone(),
            tokens,
            chars: body.len(),
        });
        appendix.push_str(&format!("\n\n<instruction id=\"{}\">\n{}\n</instruction>", ins.id, body));
    }

    let mut selected_skills = Vec::new();
    for (_, item, body) in scored_skills {
        if !body.is_empty() {
            appendix.push_str(&format!("\n\n<skill id=\"{}\">\n{}\n</skill>", item.id, body));
        }
        selected_skills.push(item);
    }

    let selected_mcps: Vec<String> = manifest
        .mcp_servers
        .iter()
        .filter(|m| m.enabled && targets_harness(&m.targets))
        .map(|m| m.id.clone())
        .collect();

    if !selected_mcps.is_empty() {
        appendix.push_str(&format!(
            "\n\n<mcp-servers available=\"{}\" />",
            selected_mcps.join(", ")
        ));
    }

    let total_tokens = estimate_tokens(&appendix);
    InjectedContext {
        system_appendix: appendix,
        selected_skills,
        selected_instructions,
        selected_mcps,
        total_tokens,
    }
}

fn read_markdown_in_dir(dir: &Path, entrypoint: Option<&str>) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    if let Some(ep) = entrypoint.filter(|s| !s.trim().is_empty()) {
        if let Ok(text) = fs::read_to_string(dir.join(ep)) {
            if !text.trim().is_empty() {
                return Some(text);
            }
        }
    }
    for name in ["SKILL.md", "AGENTS.md", "CLAUDE.md", "README.md"] {
        if let Ok(text) = fs::read_to_string(dir.join(name)) {
            if !text.trim().is_empty() {
                return Some(text);
            }
        }
    }
    if let Ok(entries) = fs::read_dir(dir) {
        let mut md_files: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("md")))
            .collect();
        md_files.sort();
        for f in md_files {
            if let Ok(text) = fs::read_to_string(f) {
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
        }
    }
    None
}

pub fn read_hub_item_markdown(item: &crate::config::HubItemRef) -> String {
    let packages_root = sweat_root_dir().join("packages");
    read_item_markdown_from_root(&packages_root, item)
}

fn read_item_markdown_from_root(packages_root: &Path, item: &crate::config::HubItemRef) -> String {
    if let Some(p) = item.path.as_deref().filter(|s| !s.trim().is_empty()) {
        if let Ok(text) = fs::read_to_string(p) {
            if !text.trim().is_empty() {
                return text;
            }
        }
    }
    let id = &item.id;
    let ep = item.entrypoint.as_deref();
    let pkg_base = packages_root.join(id);

    // 1. Sweat Hub ref-scoped cache: ~/.sweat/packages/<id>/<git_ref>/SKILL.md
    if let Some(git_ref) = item.git_ref.as_deref().filter(|s| !s.trim().is_empty()) {
        if let Some(text) = read_markdown_in_dir(&pkg_base.join(git_ref), ep) {
            return text;
        }
    }
    // 2. Flat materialized file: ~/.sweat/packages/<id>/SKILL.md
    if let Some(text) = read_markdown_in_dir(&pkg_base, ep) {
        return text;
    }
    // 3. Any ref subfolder under ~/.sweat/packages/<id>/*/SKILL.md
    if let Ok(entries) = fs::read_dir(&pkg_base) {
        let mut subdirs: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();
        for sub in subdirs {
            if let Some(text) = read_markdown_in_dir(&sub, ep) {
                return text;
            }
        }
    }
    // 4. Standalone file ~/.sweat/packages/<id>.md
    if let Ok(text) = fs::read_to_string(packages_root.join(format!("{}.md", id))) {
        return text;
    }
    String::new()
}

fn tokenize_keywords(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| s.len() >= 3)
        .collect()
}

fn score_relevance(
    prompt_words: &HashSet<String>,
    id: &str,
    description: Option<&str>,
    tags: &[String],
) -> usize {
    let mut score = 0usize;
    for part in tokenize_keywords(id) {
        if prompt_words.contains(&part) {
            score += 4;
        }
    }
    for tag in tags {
        if prompt_words.contains(&tag.to_ascii_lowercase()) {
            score += 3;
        }
    }
    if let Some(desc) = description {
        for word in tokenize_keywords(desc) {
            if prompt_words.contains(&word) {
                score += 1;
            }
        }
    }
    score
}

/// Tool outputs larger than this are offloaded to `~/.sweat/harness/tool-outputs/<session>/`
/// so giant logs or file dumps never cause context rot.
pub const TOOL_OFFLOAD_BYTES: usize = 8_192;

/// Offloads bulky tool outputs to a session scratch file and returns a head+tail preview
/// pointing to the full output on disk (so the agent can call `read` with `start_line`/`end_line`).
pub fn offload_large_tool_output(
    store_root: &Path,
    session_id: &str,
    call_id: &str,
    tool_name: &str,
    output: &str,
) -> String {
    if output.len() <= TOOL_OFFLOAD_BYTES {
        return output.to_string();
    }
    let safe = |raw: &str, fallback: &str| -> String {
        let cleaned: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .take(64)
            .collect();
        if cleaned.is_empty() { fallback.to_string() } else { cleaned }
    };
    let dir = store_root.join("tool-outputs").join(safe(session_id, "session"));
    let file = dir.join(format!("{}_{}.txt", safe(tool_name, "tool"), safe(call_id, "out")));
    let saved = fs::create_dir_all(&dir)
        .and_then(|_| fs::write(&file, output.as_bytes()))
        .is_ok();
    let lines = output.lines().count();
    let head: String = output.chars().take(1_800).collect();
    let tail: String = output
        .chars()
        .rev()
        .take(1_200)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let notice = if saved {
        format!(
            "... [output offloaded: {} lines, {} bytes from '{}' -> {} — use `read` with start_line/end_line if you need the full output] ...",
            lines,
            output.len(),
            tool_name,
            file.display()
        )
    } else {
        format!(
            "... [output truncated: {} lines, {} bytes from '{}'] ...",
            lines,
            output.len(),
            tool_name
        )
    };
    format!("{}\n\n{}\n\n{}", head.trim_end(), notice, tail.trim_start())
}

/// Fast Stage-2.5 Tool-Result Clearing (Claude Code / OpenDev ACC style):
/// Replaces bulky older `"tool"` outputs beyond the recent tail with compact tombstones while
/// preserving `tool_call_id` and all assistant/user messages intact (no API alternation breakage).
pub fn prune_old_tool_results(messages: &[SessionMessage], keep_recent: usize) -> (Vec<SessionMessage>, usize) {
    if messages.len() <= keep_recent {
        return (messages.to_vec(), 0);
    }
    let cutoff = messages.len().saturating_sub(keep_recent);
    let mut out = Vec::with_capacity(messages.len());
    let mut pruned = 0usize;
    for (idx, m) in messages.iter().enumerate() {
        if idx < cutoff && m.role == "tool" && m.content.len() > 600 {
            let mut copy = m.clone();
            let tname = copy.tool_name.as_deref().unwrap_or("tool");
            let orig_len = copy.content.len();
            copy.content = format!(
                "[cleared earlier '{}' output ({} chars) to keep context sharp; re-run tool if needed]",
                tname, orig_len
            );
            copy.tokens_est = estimate_tokens(&copy.content);
            out.push(copy);
            pruned += 1;
        } else {
            out.push(m.clone());
        }
    }
    (out, pruned)
}

/// Progressive Transcript Compaction (clean-room OpenCode-inspired degradation):
/// Level 0: whole; Level 1: clip tool outputs; Level 2: drop tool outputs; Level 3: user-only clipped.
pub fn compact_messages(messages: &[SessionMessage], target_tokens: u64) -> Vec<SessionMessage> {
    let current: u64 = messages.iter().map(|m| estimate_tokens(&m.content)).sum();
    if current <= target_tokens || messages.len() <= 2 {
        return messages.to_vec();
    }

    // Keep last 4 messages verbatim, compact older history progressively using SHRINK_STEPS
    let split = messages.len().saturating_sub(4);
    let (older, tail) = messages.split_at(split);

    for (idx, &ratio) in SHRINK_STEPS.iter().enumerate() {
        let level = idx + 1;
        let step_budget = ((target_tokens as f64) * ratio) as u64;
        let mut compacted_older = Vec::new();
        for m in older {
            match level {
                1 => {
                    let mut clone = m.clone();
                    if clone.role == "tool" && clone.content.len() > TRANSCRIPT_CLIP_CHARS {
                        clone.content = clip_middle(&clone.content, TRANSCRIPT_CLIP_CHARS);
                        clone.tokens_est = estimate_tokens(&clone.content);
                    }
                    compacted_older.push(clone);
                }
                2 => {
                    if m.role == "tool" {
                        continue;
                    }
                    let mut clone = m.clone();
                    if clone.content.len() > TRANSCRIPT_CLIP_CHARS {
                        clone.content = clip_middle(&clone.content, TRANSCRIPT_CLIP_CHARS);
                        clone.tokens_est = estimate_tokens(&clone.content);
                    }
                    compacted_older.push(clone);
                }
                _ => {
                    if m.role != "user" {
                        continue;
                    }
                    let mut clone = m.clone();
                    clone.content = clip_middle(&clone.content, 600);
                    clone.tokens_est = estimate_tokens(&clone.content);
                    compacted_older.push(clone);
                }
            }
        }

        let summary_text = build_compaction_summary(&compacted_older);
        let summary_msg = SessionMessage {
            id: format!("compact_lvl{}", level),
            role: "system".into(),
            content: summary_text,
            created_at_ms: older.last().map(|m| m.created_at_ms).unwrap_or(0),
            ..Default::default()
        };
        let mut out = vec![summary_msg];
        out.extend_from_slice(tail);

        let est: u64 = out.iter().map(|m| estimate_tokens(&m.content)).sum();
        if est <= step_budget || est <= target_tokens || level == SHRINK_STEPS.len() {
            return out;
        }
    }

    messages.to_vec()
}

fn build_compaction_summary(older: &[SessionMessage]) -> String {
    let mut s = String::from(
        "<system-update kind=\"compaction\">\n## Compacted Session Summary\n### Objective & Recent Turns\n",
    );
    for m in older.iter().take(12) {
        s.push_str(&format!("- [{}] {}\n", m.role, snip(&m.content, 160)));
    }
    s.push_str("</system-update>");
    s
}

fn clip_middle(s: &str, max_chars: usize) -> String {
    if s.len() <= max_chars {
        return s.to_string();
    }
    let half = max_chars / 2;
    let start: String = s.chars().take(half).collect();
    let end: String = s.chars().rev().take(half).collect::<String>().chars().rev().collect();
    format!("{}\n... [compacted {} chars] ...\n{}", start, s.len().saturating_sub(max_chars), end)
}

fn snip(s: &str, max: usize) -> String {
    let cleaned: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.len() <= max {
        cleaned
    } else {
        format!("{}...", cleaned.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_shrinks_large_history() {
        let mut msgs = Vec::new();
        for i in 0..10 {
            msgs.push(SessionMessage {
                id: format!("m{}", i),
                role: if i % 2 == 0 { "user".into() } else { "tool".into() },
                content: "x".repeat(4000),
                tool_name: Some("shell".into()),
                tokens_est: 1000,
                created_at_ms: i as u64,
                ..Default::default()
            });
        }
        let compacted = compact_messages(&msgs, 5000);
        assert!(compacted.len() < msgs.len());
        assert!(compacted[0].content.contains("Compacted Session Summary"));
    }

    #[test]
    fn resolves_ref_scoped_hub_packages_and_respects_targets() {
        let root = std::env::temp_dir().join(format!("sweat_ctx_hub_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ref_dir = root.join("blood-skill").join("main");
        fs::create_dir_all(&ref_dir).unwrap();
        fs::write(ref_dir.join("SKILL.md"), "# Blood Skill\nUse Blood syntax.").unwrap();

        let item = crate::config::HubItemRef {
            id: "blood-skill".into(),
            git_ref: Some("main".into()),
            enabled: true,
            ..Default::default()
        };
        assert!(read_item_markdown_from_root(&root, &item).contains("Use Blood syntax."));
        assert!(targets_harness(&[]));
        assert!(targets_harness(&["claude".into(), "harness".into()]));
        assert!(!targets_harness(&["claude".into(), "cursor".into()]));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_environment_context_lists_files_and_loads_agents_md() {
        let root = std::env::temp_dir().join(format!("sweat_env_ctx_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(root.join("AGENTS.md"), "# Project Rules\nAlways run cargo test.\n").unwrap();

        let env_ctx = build_workspace_environment_context(&root);
        assert!(env_ctx.contains("<environment>"), "{}", env_ctx);
        assert!(env_ctx.contains("Cargo.toml"), "{}", env_ctx);
        assert!(env_ctx.contains("src/"), "{}", env_ctx);
        assert!(env_ctx.contains("<project-instructions file=\"AGENTS.md\">"), "{}", env_ctx);
        assert!(env_ctx.contains("Always run cargo test."), "{}", env_ctx);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn offloads_large_tool_outputs_and_prunes_old_tool_results() {
        let root = std::env::temp_dir().join(format!("sweat_offload_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let big = (0..400).map(|i| format!("log line {:04}: payload payload payload", i)).collect::<Vec<_>>().join("\n");
        assert!(big.len() > TOOL_OFFLOAD_BYTES);
        let preview = offload_large_tool_output(&root, "sess_1", "call_9", "shell", &big);
        assert!(preview.len() < big.len());
        assert!(preview.contains("output offloaded"));
        let saved = root.join("tool-outputs").join("sess_1").join("shell_call_9.txt");
        assert_eq!(fs::read_to_string(&saved).unwrap(), big);
        let _ = fs::remove_dir_all(&root);

        let msgs = vec![
            SessionMessage { id: "1".into(), role: "user".into(), content: "hi".into(), ..Default::default() },
            SessionMessage { id: "2".into(), role: "tool".into(), tool_name: Some("grep".into()), tool_call_id: Some("c1".into()), content: "a".repeat(2000), ..Default::default() },
            SessionMessage { id: "3".into(), role: "assistant".into(), content: "ok".into(), ..Default::default() },
            SessionMessage { id: "4".into(), role: "tool".into(), tool_name: Some("read".into()), tool_call_id: Some("c2".into()), content: "b".repeat(2000), ..Default::default() },
        ];
        let (pruned, count) = prune_old_tool_results(&msgs, 2);
        assert_eq!(count, 1);
        assert!(pruned[1].content.contains("cleared earlier 'grep' output"));
        assert_eq!(pruned[1].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(pruned[3].content.len(), 2000);
    }
}
