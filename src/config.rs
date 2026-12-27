use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Root unified configuration compatible with Sweat Hub `sweat.yaml` & `~/.sweat/global.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HarnessManifest {
    #[serde(default)]
    pub project: String,
    #[serde(default = "default_version")]
    pub version: String,

    #[serde(default)]
    pub routers: BTreeMap<String, RouterConfig>,

    #[serde(default)]
    pub workers: BTreeMap<String, WorkerConfig>,

    #[serde(default)]
    pub swarm: SwarmConfig,

    #[serde(default)]
    pub routing: RoutingConfig,

    #[serde(default)]
    pub permissions: PermissionConfig,

    #[serde(default)]
    pub mcp_gateway: McpGatewayConfig,

    #[serde(default)]
    pub image_workers: ImageWorkersSection,

    /// Interop with Sweat Hub items in the same sweat.yaml
    #[serde(default)]
    pub skills: Vec<HubItemRef>,
    #[serde(default)]
    pub instructions: Vec<HubItemRef>,
    #[serde(default)]
    pub mcp_servers: Vec<HubMcpRef>,
}

fn default_version() -> String {
    "0.1".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RouterConfig {
    pub base_url: String,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default = "default_true")]
    pub auto_discover_models: bool,
    #[serde(default)]
    pub manual_models: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerConfig {
    /// "api" | "local" | "cli-bridge"
    #[serde(rename = "type", default = "default_worker_type")]
    pub worker_type: String,
    #[serde(default)]
    pub router: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// "openai" | "anthropic" | "ollama"
    #[serde(default)]
    pub protocol: Option<String>,
    /// For cli-bridge workers (claude, codex, opencode, antigravity, hermes, grok, gemini, zcode)
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// "architect" | "general" | "mechanical"
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_worker_type() -> String {
    "api".to_string()
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            worker_type: default_worker_type(),
            router: None,
            base_url: None,
            api_key_env: None,
            model: None,
            protocol: None,
            command: None,
            args: Vec::new(),
            role: None,
            context_window: None,
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmConfig {
    #[serde(default)]
    pub orchestrator: String,
    /// "git-worktree" | "subdir"
    #[serde(default = "default_isolation")]
    pub isolation: String,
    #[serde(default)]
    pub workers: Vec<String>,
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
}

fn default_isolation() -> String {
    "git-worktree".to_string()
}

fn default_max_parallel() -> usize {
    4
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            orchestrator: String::new(),
            isolation: default_isolation(),
            workers: Vec::new(),
            max_parallel: default_max_parallel(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingConfig {
    #[serde(default = "default_true")]
    pub smart_routing: bool,
    #[serde(default)]
    pub mechanical_worker: Option<String>,
    #[serde(default)]
    pub default_chain: Vec<String>,
    #[serde(default)]
    pub failover: FailoverConfig,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            smart_routing: true,
            mechanical_worker: None,
            default_chain: Vec::new(),
            failover: FailoverConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailoverConfig {
    #[serde(default = "default_true")]
    pub include_git_diff: bool,
    #[serde(default = "default_retries")]
    pub max_retries: u32,
}

fn default_retries() -> u32 {
    1
}

impl Default for FailoverConfig {
    fn default() -> Self {
        Self {
            include_git_diff: true,
            max_retries: default_retries(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionConfig {
    #[serde(default = "default_perm_effect")]
    pub default: String,
    #[serde(default)]
    pub rules: Vec<PermissionRuleConfig>,
}

fn default_perm_effect() -> String {
    "ask".to_string()
}

impl Default for PermissionConfig {
    fn default() -> Self {
        Self {
            default: default_perm_effect(),
            rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionRuleConfig {
    pub action: String,
    pub resource: String,
    pub effect: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpGatewayConfig {
    #[serde(default = "default_backend")]
    pub backend: String,
    #[serde(default = "default_mount_dir")]
    pub mount_dir: String,
    #[serde(default = "default_true")]
    pub enable_image_tool: bool,
}

fn default_backend() -> String {
    "native".to_string()
}

fn default_mount_dir() -> String {
    "~/.sweat/mnt/mcp".to_string()
}

impl Default for McpGatewayConfig {
    fn default() -> Self {
        Self {
            backend: default_backend(),
            mount_dir: default_mount_dir(),
            enable_image_tool: true,
        }
    }
}

/// Supports the Part 2.9 YAML structure where `default` sits alongside named image worker keys.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ImageWorkersSection {
    #[serde(default)]
    pub default: Option<String>,
    #[serde(flatten)]
    pub workers: BTreeMap<String, ImageWorkerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ImageWorkerConfig {
    #[serde(rename = "type", default = "default_worker_type")]
    pub worker_type: String,
    /// "gemini" | "openai" | "fal-ai" | "local" | "cli-bridge"
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_image_output_dir")]
    pub output_dir: String,
}

fn default_image_output_dir() -> String {
    "./assets/images".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HubItemRef {
    pub id: String,
    #[serde(default)]
    pub source: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HubMcpRef {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

pub fn user_home_dir() -> PathBuf {
    if let Ok(p) = std::env::var("SWEAT_HOME_OVERRIDE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = std::env::var("USERPROFILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = std::env::var("HOME") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn sweat_root_dir() -> PathBuf {
    user_home_dir().join(".sweat")
}

pub fn harness_data_dir() -> PathBuf {
    sweat_root_dir().join("harness")
}

pub fn profiles_dir() -> PathBuf {
    sweat_root_dir().join("profiles")
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        user_home_dir().join(rest)
    } else if raw == "~" {
        user_home_dir()
    } else {
        PathBuf::from(raw)
    }
}

/// Loads `sweat.yaml` from `manifest_path`, merging defaults from `~/.sweat/global.yaml` when present.
pub fn load_manifest(manifest_path: Option<&Path>) -> Result<(HarnessManifest, PathBuf), String> {
    let target = match manifest_path {
        Some(p) => expand_tilde(&p.to_string_lossy()),
        None => {
            let local = PathBuf::from("sweat.yaml");
            if local.exists() {
                local
            } else {
                sweat_root_dir().join("global.yaml")
            }
        }
    };

    let mut manifest = if target.exists() {
        let raw = fs::read_to_string(&target)
            .map_err(|e| format!("failed to read {}: {}", target.display(), e))?;
        serde_yaml::from_str::<HarnessManifest>(&raw)
            .map_err(|e| format!("invalid YAML in {}: {}", target.display(), e))?
    } else {
        default_starter_manifest()
    };

    // Merge global workers/routers/skills if loading a project sweat.yaml
    let global_path = sweat_root_dir().join("global.yaml");
    if target != global_path && global_path.exists() {
        if let Ok(raw) = fs::read_to_string(&global_path) {
            if let Ok(global) = serde_yaml::from_str::<HarnessManifest>(&raw) {
                for (k, v) in global.routers {
                    manifest.routers.entry(k).or_insert(v);
                }
                for (k, v) in global.workers {
                    manifest.workers.entry(k).or_insert(v);
                }
                for skill in global.skills {
                    if !manifest.skills.iter().any(|s| s.id == skill.id) {
                        manifest.skills.push(skill);
                    }
                }
                for instr in global.instructions {
                    if !manifest.instructions.iter().any(|s| s.id == instr.id) {
                        manifest.instructions.push(instr);
                    }
                }
                for mcp in global.mcp_servers {
                    if !manifest.mcp_servers.iter().any(|m| m.id == mcp.id) {
                        manifest.mcp_servers.push(mcp);
                    }
                }
                for (k, v) in global.image_workers.workers {
                    manifest.image_workers.workers.entry(k).or_insert(v);
                }
                if manifest.image_workers.default.is_none() {
                    manifest.image_workers.default = global.image_workers.default;
                }
            }
        }
    }

    Ok((manifest, target))
}

pub fn save_manifest(manifest: &HarnessManifest, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {}", parent.display(), e))?;
        }
    }
    let yaml = serde_yaml::to_string(manifest)
        .map_err(|e| format!("failed to serialize sweat.yaml: {}", e))?;
    fs::write(path, yaml).map_err(|e| format!("failed to write {}: {}", path.display(), e))
}

pub fn default_starter_manifest() -> HarnessManifest {
    let mut routers = BTreeMap::new();
    routers.insert(
        "ollama-local".to_string(),
        RouterConfig {
            base_url: "http://localhost:11434/v1".to_string(),
            api_key_env: String::new(),
            auto_discover_models: true,
            manual_models: vec!["qwen2.5-coder:14b".to_string()],
        },
    );

    let mut workers = BTreeMap::new();
    workers.insert(
        "local-fast".to_string(),
        WorkerConfig {
            worker_type: "local".to_string(),
            router: Some("ollama-local".to_string()),
            base_url: Some("http://localhost:11434/v1".to_string()),
            api_key_env: None,
            model: Some("qwen2.5-coder:14b".to_string()),
            protocol: Some("openai".to_string()),
            command: None,
            args: Vec::new(),
            role: Some("mechanical".to_string()),
            context_window: Some(32_768),
            enabled: true,
        },
    );
    workers.insert(
        "claude-sub".to_string(),
        WorkerConfig {
            worker_type: "cli-bridge".to_string(),
            command: Some("claude".to_string()),
            args: vec![
                "-p".to_string(),
                "{prompt}".to_string(),
                "--output-format".to_string(),
                "json".to_string(),
            ],
            role: Some("architect".to_string()),
            context_window: Some(200_000),
            enabled: true,
            ..Default::default()
        },
    );
    workers.insert(
        "codex-sub".to_string(),
        WorkerConfig {
            worker_type: "cli-bridge".to_string(),
            command: Some("codex".to_string()),
            args: vec!["exec".to_string(), "{prompt}".to_string()],
            role: Some("general".to_string()),
            context_window: Some(200_000),
            enabled: true,
            ..Default::default()
        },
    );
    workers.insert(
        "opencode-sub".to_string(),
        WorkerConfig {
            worker_type: "cli-bridge".to_string(),
            command: Some("opencode".to_string()),
            args: vec!["run".to_string(), "{prompt}".to_string()],
            role: Some("general".to_string()),
            context_window: Some(200_000),
            enabled: true,
            ..Default::default()
        },
    );

    let mut image_workers = BTreeMap::new();
    image_workers.insert(
        "gemini-imagen".to_string(),
        ImageWorkerConfig {
            worker_type: "api".to_string(),
            provider: "gemini".to_string(),
            model: "imagen-3.0-generate-002".to_string(),
            api_key_env: "GEMINI_API_KEY".to_string(),
            base_url: None,
            command: None,
            args: Vec::new(),
            output_dir: "./assets/images".to_string(),
        },
    );
    image_workers.insert(
        "dall-e".to_string(),
        ImageWorkerConfig {
            worker_type: "api".to_string(),
            provider: "openai".to_string(),
            model: "dall-e-3".to_string(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            base_url: None,
            command: None,
            args: Vec::new(),
            output_dir: "./assets/images".to_string(),
        },
    );
    image_workers.insert(
        "fal-flux".to_string(),
        ImageWorkerConfig {
            worker_type: "api".to_string(),
            provider: "fal-ai".to_string(),
            model: "fal-ai/flux/schnell".to_string(),
            api_key_env: "FAL_KEY".to_string(),
            base_url: None,
            command: None,
            args: Vec::new(),
            output_dir: "./assets/images".to_string(),
        },
    );

    HarnessManifest {
        project: "sweat-harness".to_string(),
        version: "0.1".to_string(),
        routers,
        workers,
        swarm: SwarmConfig {
            orchestrator: "claude-sub".to_string(),
            isolation: "git-worktree".to_string(),
            workers: vec![
                "codex-sub".to_string(),
                "opencode-sub".to_string(),
                "local-fast".to_string(),
            ],
            max_parallel: 3,
        },
        routing: RoutingConfig {
            smart_routing: true,
            mechanical_worker: Some("local-fast".to_string()),
            default_chain: vec![
                "claude-sub".to_string(),
                "codex-sub".to_string(),
                "opencode-sub".to_string(),
                "local-fast".to_string(),
            ],
            failover: FailoverConfig {
                include_git_diff: true,
                max_retries: 1,
            },
        },
        permissions: PermissionConfig {
            default: "ask".to_string(),
            rules: vec![
                PermissionRuleConfig {
                    action: "read".into(),
                    resource: "*".into(),
                    effect: "allow".into(),
                },
                PermissionRuleConfig {
                    action: "glob".into(),
                    resource: "*".into(),
                    effect: "allow".into(),
                },
                PermissionRuleConfig {
                    action: "grep".into(),
                    resource: "*".into(),
                    effect: "allow".into(),
                },
                PermissionRuleConfig {
                    action: "git_diff".into(),
                    resource: "*".into(),
                    effect: "allow".into(),
                },
                PermissionRuleConfig {
                    action: "shell".into(),
                    resource: "rm -rf *".into(),
                    effect: "deny".into(),
                },
            ],
        },
        mcp_gateway: McpGatewayConfig::default(),
        image_workers: ImageWorkersSection {
            default: Some("gemini-imagen".to_string()),
            workers: image_workers,
        },
        skills: Vec::new(),
        instructions: Vec::new(),
        mcp_servers: Vec::new(),
    }
}

/// Resolves effective base_url & api_key_env for a worker (checking router indirection).
pub fn resolve_worker_endpoint(
    manifest: &HarnessManifest,
    worker: &WorkerConfig,
) -> (Option<String>, Option<String>) {
    let mut base_url = worker.base_url.clone();
    let mut api_key_env = worker.api_key_env.clone();

    if let Some(router_id) = &worker.router {
        if let Some(router) = manifest.routers.get(router_id) {
            if base_url.is_none() && !router.base_url.is_empty() {
                base_url = Some(router.base_url.clone());
            }
            if api_key_env.is_none() && !router.api_key_env.is_empty() {
                api_key_env = Some(router.api_key_env.clone());
            }
        }
    }

    (base_url, api_key_env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_part29_unified_yaml() {
        let yaml = include_str!("../examples/sweat.yaml");
        let parsed: HarnessManifest = serde_yaml::from_str(yaml).expect("valid sweat.yaml");
        assert_eq!(parsed.routers.len(), 2);
        assert!(parsed.workers.contains_key("claude-sub"));
        assert!(parsed.workers.contains_key("local-fast"));
        assert_eq!(parsed.swarm.isolation, "git-worktree");
        assert_eq!(parsed.routing.default_chain.len(), 4);
        assert_eq!(
            parsed.image_workers.default.as_deref(),
            Some("gemini-imagen")
        );
        assert!(parsed.image_workers.workers.contains_key("fal-flux"));
    }
}
