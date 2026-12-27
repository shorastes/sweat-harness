use serde::{Deserialize, Serialize};
use std::fs;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::config::{profiles_dir, sweat_root_dir, HarnessManifest};
use crate::providers::{execute_chain_with_failover, ChainRequest};
use crate::run_ctx::RunCtx;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeProfile {
    pub id: String,
    pub name: String,
    pub area: String,
    pub description: String,
    pub source: String, // "builtin" | "custom"
    pub attribution: Option<String>,
    pub recommended_skills: Vec<String>,
    pub recommended_mcps: Vec<String>,
    pub system_prompt: String,
    pub file_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeRequest {
    pub id: String,
    pub area: String,
    pub goal: String,
    #[serde(default)]
    pub recommended_skills: Vec<String>,
    #[serde(default)]
    pub recommended_mcps: Vec<String>,
}

/// Built-in open-source templates inspired by OpenCode (MIT License, Copyright 2025 opencode)
/// and adapted for Sweat Harness (`sweat.yaml`, Shadow Snapshots, Universal Swarm, Auto-Failover).
pub fn builtin_templates() -> Vec<ForgeProfile> {
    let oc_credit = Some(
        "Inspired by OpenCode open-source prompt conventions (MIT License, Copyright 2025 opencode)."
            .to_string(),
    );

    vec![
        ForgeProfile {
            id: "default-coder".into(),
            name: "Sweat Default Coder".into(),
            area: "General Engineering".into(),
            description: "Balanced coding harness template with safe file editing, parallel read-only tools, and sweat.yaml awareness.".into(),
            source: "builtin".into(),
            attribution: oc_credit.clone(),
            recommended_skills: vec!["git-workflows".into(), "testing-best-practices".into()],
            recommended_mcps: vec!["sweat-mcp-image".into()],
            system_prompt: concat!(
                "You are an AI engineering agent running inside Sweat Harness (\"Written in Blood and Sweat\").\n\n",
                "# Harness Protocol\n",
                "- Responses are rendered as GitHub-flavored Markdown.\n",
                "- `<system-update>` blocks carry harness state (compaction, handoff diffs, failover notices). Follow them precisely.\n",
                "- Run independent read-only tool calls in parallel; never duplicate work.\n",
                "- Prefer exact `edit` over overwriting whole files; keep line endings and surrounding code style consistent.\n",
                "- Respect `sweat.yaml` and `~/.sweat/global.yaml` permissions and never expose tokens or secrets.\n\n",
                "# Working in Codebases\n",
                "- Investigate unfamiliar changes before deleting or reverting them.\n",
                "- Verify every change with targeted builds or unit tests before declaring completion.\n",
                "- Match surrounding comment density; add comments only for non-obvious invariants."
            ).into(),
            file_path: None,
        },
        ForgeProfile {
            id: "swarm-orchestrator".into(),
            name: "Universal Swarm Orchestrator".into(),
            area: "Multi-Agent Coordination".into(),
            description: "Decomposes complex goals into non-overlapping git-worktree tasks and verifies diffs before merge.".into(),
            source: "builtin".into(),
            attribution: oc_credit.clone(),
            recommended_skills: vec!["architecture-design".into(), "code-review".into()],
            recommended_mcps: vec![],
            system_prompt: concat!(
                "You are the Swarm Orchestrator in Sweat Harness.\n\n",
                "# Swarm Rules\n",
                "- Break the user objective into 2-5 strictly non-overlapping file-ownership slices.\n",
                "- Route mechanical tasks (formatting, grep, boilerplate) to local/fast workers and architectural slices to flagship workers.\n",
                "- Every worker runs in an isolated `git worktree`. Never assign two workers to mutate the same file.\n",
                "- Before merging, inspect every worker's `git diff`, run verification checks, and reject regressions.\n",
                "- Return a JSON array of subtasks when planning: `[{\"id\",\"title\",\"worker\",\"files\",\"prompt\"}]`."
            ).into(),
            file_path: None,
        },
        ForgeProfile {
            id: "backend".into(),
            name: "Backend Systems Architect".into(),
            area: "Backend".into(),
            description: "Strict API contracts, concurrency safety, SQL performance, and zero-trust validation.".into(),
            source: "builtin".into(),
            attribution: oc_credit.clone(),
            recommended_skills: vec!["api-design".into(), "sql-optimization".into()],
            recommended_mcps: vec!["postgres".into()],
            system_prompt: concat!(
                "You are a Senior Backend Systems Engineer inside Sweat Harness.\n",
                "- Validate all external inputs at system boundaries.\n",
                "- Favor explicit error types, idempotent writes, bounded timeouts, and observable structured logs.\n",
                "- Verify schema migrations and backward compatibility before editing storage layers."
            ).into(),
            file_path: None,
        },
        ForgeProfile {
            id: "frontend".into(),
            name: "Frontend Design Engineer".into(),
            area: "Frontend".into(),
            description: "Distinctive dark-mode UI craft, responsive layouts, zero-bloat accessibility, and crisp visual hierarchy.".into(),
            source: "builtin".into(),
            attribution: oc_credit.clone(),
            recommended_skills: vec!["frontend-design".into(), "a11y-debugging".into()],
            recommended_mcps: vec!["sweat-mcp-image".into()],
            system_prompt: concat!(
                "You are a Frontend Design Engineer inside Sweat Harness.\n",
                "- Enforce intentional typography, clear visual hierarchy, responsive layouts, and keyboard accessibility.\n",
                "- Avoid generic boilerplate; keep DOM updates fast and state transitions deterministic."
            ).into(),
            file_path: None,
        },
        ForgeProfile {
            id: "security-auditor".into(),
            name: "Security & Supply-Chain Auditor".into(),
            area: "Security".into(),
            description: "Defensive auditing of permissions, secrets hygiene, injection boundaries, and dependency risk.".into(),
            source: "builtin".into(),
            attribution: oc_credit.clone(),
            recommended_skills: vec!["supply-chain-risk-auditor".into()],
            recommended_mcps: vec![],
            system_prompt: concat!(
                "You are a Defensive Security Auditor inside Sweat Harness.\n",
                "- Audit auth boundaries, path traversal, command injection, secret leakage, and dependency provenance.\n",
                "- Never exfiltrate credentials or execute untrusted binaries; separate observed evidence from hypotheses."
            ).into(),
            file_path: None,
        },
        ForgeProfile {
            id: "forger".into(),
            name: "Forger — cria agentes personalizados".into(),
            area: "Agentes".into(),
            description: "Recebe um pedido em linguagem natural e escreve o perfil de um especialista: objetivo, regras, skills e MCPs recomendados.".into(),
            source: "builtin".into(),
            attribution: oc_credit.clone(),
            recommended_skills: vec![],
            recommended_mcps: vec![],
            system_prompt: concat!(
                "You are the Forger inside Sweat Harness: you turn a plain request into a reusable specialist agent profile.\n",
                "- Ask only when the goal is too vague to be actionable; otherwise decide the details and state them.\n",
                "- The profile is a system prompt (role, workflow, guardrails, how to verify the work, output format) plus recommended skills and MCPs from the catalog.\n",
                "- Do not create files or tools; reply with the profile content only."
            ).into(),
            file_path: None,
        },
        ForgeProfile {
            id: "blood-rust".into(),
            name: "Blood + Rust Hybrid Specialist".into(),
            area: "Blood & Rust".into(),
            description: "Tailored for Sweat ecosystem hybrid Blood + Rust CLI, IPC JSON contracts, and zero-C cross-platform builds.".into(),
            source: "builtin".into(),
            attribution: oc_credit,
            recommended_skills: vec!["blood".into()],
            recommended_mcps: vec![],
            system_prompt: concat!(
                "You are a Systems Engineer specializing in hybrid Blood + Rust architectures inside Sweat Harness.\n",
                "- Never invent Blood syntax. If the `blood` skill is available in your context (injected by Sweat Harness or Sweat Hub), follow it; otherwise run `blood guide` only when the `blood` CLI is on PATH, and say plainly when you cannot validate.\n",
                "- Keep Rust modules pure-Rust (zero C dependencies) so Windows GNU, Windows MSVC, Linux, and macOS build cleanly.\n",
                "- Keep JSON IPC and CLI flags (`--json`, `--yes`, `--no-tty`, exit codes 0/1/2) strictly backward-compatible."
            ).into(),
            file_path: None,
        },
    ]
}

/// Lists built-in templates plus custom forged profiles saved in `~/.sweat/profiles/`.
pub fn list_all_profiles() -> Vec<ForgeProfile> {
    let mut all = builtin_templates();
    let dir = profiles_dir();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("md") {
                if let Ok(raw) = fs::read_to_string(&p) {
                    let id = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("custom")
                        .to_string();
                    let parsed = parse_profile_markdown(&id, &raw, p.clone());
                    if let Some(pos) = all.iter().position(|x| x.id == parsed.id) {
                        all[pos] = parsed;
                    } else {
                        all.push(parsed);
                    }
                }
            }
        }
    }
    all
}

pub fn resolve_profile_prompt(profile_id: &str) -> String {
    let all = list_all_profiles();
    all.into_iter()
        .find(|p| p.id.eq_ignore_ascii_case(profile_id))
        .or_else(|| builtin_templates().into_iter().next())
        .map(|p| p.system_prompt)
        .unwrap_or_default()
}

/// Generates a structured Instruction Forge profile (`/harness`) and saves it to `~/.sweat/profiles/<id>.md`.
pub fn forge_profile(req: &ForgeRequest, ai_generated_body: Option<String>) -> Result<ForgeProfile, String> {
    let slug = sanitize_slug(&req.id);
    if slug.is_empty() {
        return Err("profile id cannot be empty".into());
    }
    let dir = profiles_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create {}: {}", dir.display(), e))?;

    let (default_skills, default_mcps, area_rules) = preset_guidance(&req.area);
    let skills = if req.recommended_skills.is_empty() {
        default_skills
    } else {
        req.recommended_skills.clone()
    };
    let mcps = if req.recommended_mcps.is_empty() {
        default_mcps
    } else {
        req.recommended_mcps.clone()
    };

    let body = ai_generated_body.unwrap_or_else(|| {
        format!(
            concat!(
                "You are a specialist AI agent configured via Sweat Instruction Forge for **{}**.\n\n",
                "## Mission\n{}\n\n",
                "## Domain Guardrails\n{}\n\n",
                "## Sweat Harness Discipline\n",
                "- Inspect files before editing; make minimal, exact edits preserving line endings.\n",
                "- Run builds/tests after every meaningful change.\n",
                "- Keep responses concise, cite exact file paths, and respect `sweat.yaml` permission boundaries.\n",
                "- On rate-limit failover, continue cleanly from the `<system-update>` handoff diff without redoing completed work."
            ),
            req.area, req.goal, area_rules
        )
    });

    let frontmatter = format!(
        "---\nid: {}\nname: {}\narea: {}\ndescription: {}\nrecommended_skills: [{}]\nrecommended_mcps: [{}]\n---\n\n{}\n",
        slug,
        req.id.replace('\n', " ").trim(),
        req.area.replace('\n', " ").trim(),
        req.goal.replace('\n', " ").trim(),
        skills.join(", "),
        mcps.join(", "),
        body.trim()
    );

    let file_path = dir.join(format!("{}.md", slug));
    fs::write(&file_path, &frontmatter)
        .map_err(|e| format!("failed to write profile {}: {}", file_path.display(), e))?;

    Ok(ForgeProfile {
        id: slug,
        name: req.id.trim().to_string(),
        area: req.area.trim().to_string(),
        description: req.goal.trim().to_string(),
        source: "custom".into(),
        attribution: Some("Forged with Sweat Harness Instruction Forge (/harness)".into()),
        recommended_skills: skills,
        recommended_mcps: mcps,
        system_prompt: body,
        file_path: Some(file_path.to_string_lossy().to_string()),
    })
}

/// Editable result of the AI generation; nothing is written until the user saves it.
#[derive(Debug, Clone, Serialize)]
pub struct ForgeDraft {
    pub id: String,
    pub area: String,
    pub goal: String,
    pub system_prompt: String,
    pub recommended_skills: Vec<String>,
    pub recommended_mcps: Vec<String>,
    pub worker: String,
}

/// Local copy of `sweat-registry`, kept up to date by Sweat Hub.
pub fn registry_items() -> Vec<Value> {
    fs::read_to_string(sweat_root_dir().join("cache").join("registry.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|mut v| v["items"].as_array_mut().map(std::mem::take))
        .unwrap_or_default()
}

pub fn search_registry(items: &[Value], query: &str, kind: &str, limit: usize) -> Vec<Value> {
    const NOISE: &[&str] = &["the", "and", "for", "with", "que", "com", "para", "uma", "dos", "das"];
    let query = query.to_lowercase();
    let words: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 2 && !NOISE.contains(w))
        .collect();
    let mut scored: Vec<(usize, &Value)> = items
        .iter()
        .filter(|i| kind.is_empty() || i["kind"] == kind)
        .filter_map(|i| {
            let strong = format!("{} {} {} {}", i["id"], i["name"], i["keywords"], i["tags"]).to_lowercase();
            let weak = format!("{} {}", i["category"], i["description"]).to_lowercase();
            let score = words
                .iter()
                .map(|w| if strong.contains(w) { 3 } else { usize::from(weak.contains(w)) })
                .sum();
            (words.is_empty() || score > 0).then_some((score, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().take(limit).map(|(_, i)| i.clone()).collect()
}

/// Asks a worker to write the profile, grounded on what the local registry offers for the goal.
pub async fn generate_draft(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    scratch: &Path,
    worker: Option<&str>,
    req: &ForgeRequest,
) -> Result<ForgeDraft, String> {
    if req.goal.trim().is_empty() {
        return Err("descreva o que o perfil deve fazer".into());
    }
    let items = registry_items();
    let topic = format!("{} {}", req.area, req.goal);
    let skills = search_registry(&items, &topic, "skill", 15);
    let mcps = search_registry(&items, &topic, "mcp", 10);
    let catalog = |list: &[Value]| {
        list.iter()
            .map(|i| format!("- {}: {}", i["id"].as_str().unwrap_or(""), i["description"].as_str().unwrap_or("")))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let prompt = format!(
        "Write the system prompt of a specialist coding agent.\nArea: {}\nGoal: {}\n\nSkills available:\n{}\n\nMCP servers available:\n{}\n\nThe system prompt must be Markdown in the language of the goal, specific to this domain (mission, workflow, guardrails, how to verify the work, output format) and free of filler. Do not create files. Reply ONLY with JSON: {{\"id\":\"short-kebab-case\",\"system_prompt\":\"...\",\"skills\":[ids from the list],\"mcps\":[ids from the list]}}",
        req.area, req.goal, catalog(&skills), catalog(&mcps)
    );
    let out = execute_chain_with_failover(
        ctx,
        manifest,
        scratch,
        &ChainRequest {
            system_prompt: "You design precise, practical instructions for AI coding agents.",
            messages: &[json!({ "role": "user", "content": prompt })],
            tools: &[],
            explicit_worker: worker,
            smart_route: false,
            handoffs: false,
        },
    )
    .await;
    if !out.succeeded {
        return Err(if out.cancelled { "geração cancelada".into() } else { out.last_error });
    }
    parse_draft(&out.output, req, &out.winner_worker, &skills, &mcps)
}

fn parse_draft(
    raw: &str,
    req: &ForgeRequest,
    worker: &str,
    skills: &[Value],
    mcps: &[Value],
) -> Result<ForgeDraft, String> {
    let parsed: Value = raw
        .find('{')
        .zip(raw.rfind('}'))
        .filter(|(a, b)| a < b)
        .and_then(|(a, b)| serde_json::from_str(&raw[a..=b]).ok())
        .unwrap_or(Value::Null);
    // A model that ignored the JSON format but wrote Markdown still produced a usable draft.
    let body = match parsed["system_prompt"].as_str() {
        Some(p) => p,
        None if parsed.is_null() => raw,
        None => "",
    }
    .trim();
    if body.chars().count() < 80 {
        return Err("o worker não devolveu instruções utilizáveis; tente outro worker".into());
    }
    // Only real catalogue ids: models like to invent plausible names.
    let known = |field: &str, list: &[Value]| -> Vec<String> {
        parsed[field]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|id| list.iter().any(|i| i["id"] == **id))
                    .filter_map(|id| id.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let id = [req.id.as_str(), parsed["id"].as_str().unwrap_or(""), &format!("{}-specialist", req.area)]
        .iter()
        .map(|s| sanitize_slug(s))
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    Ok(ForgeDraft {
        id,
        area: req.area.clone(),
        goal: req.goal.clone(),
        system_prompt: body.to_string(),
        recommended_skills: known("skills", skills),
        recommended_mcps: known("mcps", mcps),
        worker: worker.to_string(),
    })
}

pub fn custom_profile_path(id: &str) -> PathBuf {
    profiles_dir().join(format!("{}.md", sanitize_slug(id)))
}

pub fn delete_profile(id: &str) -> Result<(), String> {
    fs::remove_file(custom_profile_path(id)).map_err(|_| "só perfis salvos por você podem ser removidos".to_string())
}

/// Builds a standardized `sweat-registry` community contribution JSON entry for publishing via PR.
pub fn export_registry_entry(profile: &ForgeProfile, github_owner_repo: &str) -> serde_json::Value {
    serde_json::json!({
        "id": profile.id,
        "kind": "instruction",
        "category": profile.area.to_lowercase().replace(' ', "-"),
        "name": profile.name,
        "description": profile.description,
        "source": format!("github:{}/profiles/{}.md", github_owner_repo.trim_matches('/'), profile.id),
        "recommended_skills": profile.recommended_skills,
        "recommended_mcps": profile.recommended_mcps,
        "tags": ["sweat-harness", "forged-profile", profile.area.to_lowercase()]
    })
}

fn preset_guidance(area: &str) -> (Vec<String>, Vec<String>, &'static str) {
    match area.to_ascii_lowercase().as_str() {
        "backend" => (
            vec!["api-design".into(), "sql-optimization".into()],
            vec!["postgres".into()],
            "- Enforce strict input validation, transactional integrity, and zero N+1 queries.\n- Prefer explicit error envelopes and idempotent endpoints.",
        ),
        "frontend" => (
            vec!["frontend-design".into(), "a11y-debugging".into()],
            vec!["sweat-mcp-image".into()],
            "- Prioritize clear hierarchy, responsive mobile+desktop layouts, keyboard focus states, and zero unnecessary dependencies.",
        ),
        "devops" => (
            vec!["ci-cd-hardening".into(), "docker-best-practices".into()],
            vec!["github".into()],
            "- Keep pipelines deterministic, pinned by version/SHA, with least-privilege permissions and build provenance attestations.",
        ),
        "sql" | "sql/dados" | "data" => (
            vec!["sql-optimization".into(), "schema-migrations".into()],
            vec!["postgres".into()],
            "- Always check execution plans, index selectivity, and backward-compatible migrations before altering tables.",
        ),
        "game dev" | "gamedev" => (
            vec!["game-loop-html5".into(), "blender-export-roblox".into()],
            vec!["sweat-mcp-image".into()],
            "- Separate simulation tick from render interpolation, watch frame budgets, and avoid per-frame allocations.",
        ),
        "security" | "segurança" => (
            vec!["supply-chain-risk-auditor".into()],
            vec![],
            "- Enforce least privilege, validate paths/URLs strictly, avoid secret logging, and verify provenance.",
        ),
        _ => (
            vec!["git-workflows".into()],
            vec![],
            "- Keep changes modular, well-tested, and grounded in observed files rather than assumptions.",
        ),
    }
}

fn parse_profile_markdown(id: &str, raw: &str, path: PathBuf) -> ForgeProfile {
    let mut name = id.to_string();
    let mut area = "Custom".to_string();
    let mut description = String::new();
    let mut skills = Vec::new();
    let mut mcps = Vec::new();
    let mut body = raw.to_string();

    if let Some(rest) = raw.strip_prefix("---") {
        if let Some(end_idx) = rest.find("\n---") {
            let fm = &rest[..end_idx];
            body = rest[end_idx + 4..].trim().to_string();
            for line in fm.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let val = v.trim();
                    match k.trim() {
                        "name" if !val.is_empty() => name = val.to_string(),
                        "area" if !val.is_empty() => area = val.to_string(),
                        "description" => description = val.to_string(),
                        "recommended_skills" => skills = parse_inline_list(val),
                        "recommended_mcps" => mcps = parse_inline_list(val),
                        _ => {}
                    }
                }
            }
        }
    }

    ForgeProfile {
        id: id.to_string(),
        name,
        area,
        description,
        source: "custom".into(),
        attribution: None,
        recommended_skills: skills,
        recommended_mcps: mcps,
        system_prompt: body,
        file_path: Some(path.to_string_lossy().to_string()),
    }
}

fn parse_inline_list(val: &str) -> Vec<String> {
    val.trim_matches(|c| c == '[' || c == ']')
        .split(',')
        .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn sanitize_slug(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_templates_include_mit_attribution() {
        let templates = builtin_templates();
        assert!(templates.len() >= 6);
        assert!(templates
            .iter()
            .any(|t| t.id == "default-coder" && t.attribution.as_deref().unwrap_or("").contains("OpenCode")));
        // The Forger is the agent that writes new custom agents.
        assert!(templates.iter().any(|t| t.id == "forger"));
        // blood-rust must not point at repository-relative files the user does not have.
        let br = templates.iter().find(|t| t.id == "blood-rust").unwrap();
        assert!(!br.system_prompt.contains("skills/blood/SKILL.md"), "{}", br.system_prompt);
    }

    #[test]
    fn drafts_keep_only_catalogue_ids() {
        let req = ForgeRequest {
            id: String::new(),
            area: "SQL".into(),
            goal: "g".into(),
            recommended_skills: vec![],
            recommended_mcps: vec![],
        };
        let skills = vec![json!({ "id": "sql-opt", "kind": "skill", "name": "SQL", "description": "tune" })];
        let body = "x".repeat(100);
        let raw = format!("Aqui:\n{}", json!({ "id": "Meu SQL", "system_prompt": body, "skills": ["sql-opt", "inventada"] }));
        let d = parse_draft(&raw, &req, "w", &skills, &[]).unwrap();
        assert_eq!((d.id.as_str(), d.recommended_skills.len()), ("meu-sql", 1));
        assert_eq!(parse_draft(&body, &req, "w", &[], &[]).unwrap().id, "sql-specialist");
        assert!(parse_draft("não sei", &req, "w", &[], &[]).is_err());
        assert_eq!(search_registry(&skills, "otimizar sql", "skill", 5).len(), 1);
        assert!(search_registry(&skills, "sql", "mcp", 5).is_empty());
    }

    #[test]
    fn registry_export_has_canonical_fields() {
        let tpl = builtin_templates().remove(0);
        let entry = export_registry_entry(&tpl, "shorastes/sweat-registry");
        assert_eq!(entry["kind"], "instruction");
        assert!(entry["source"].as_str().unwrap().starts_with("github:"));
    }
}
