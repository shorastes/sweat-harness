use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::cli_detect::{scan_installed, worker_for, DetectedCli};

pub type Extra = BTreeMap<String, serde_yaml::Value>;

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

    /// Lifecycle hooks (`PreToolUse`, `PostToolUse`, `PostEdit`, `Stop`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<HookConfig>,

    /// Interop with Sweat Hub items in the same sweat.yaml
    #[serde(default)]
    pub skills: Vec<HubItemRef>,
    #[serde(default)]
    pub instructions: Vec<HubItemRef>,
    #[serde(default)]
    pub mcp_servers: Vec<HubMcpRef>,
    /// Keys written by other Sweat tools; kept verbatim when the file is saved.
    #[serde(flatten)]
    pub extra: Extra,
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
    /// Keys written by other Sweat tools; kept verbatim when the file is saved.
    #[serde(flatten)]
    pub extra: Extra,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerConfig {
    /// "api" | "local" | "cli-bridge"
    #[serde(rename = "type", default = "default_worker_type")]
    pub worker_type: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// "code" | "architect" | "general" | "mechanical" | "reviewer"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,

    // ---- api / local ----
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Name of a key in the vault (or environment variable). Never the key itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// "openai" | "anthropic"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,

    // ---- cli-bridge ----
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Preset id from `cli_bridge::PRESETS`, or "custom". Inferred from `command` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Empty = use the preset. Placeholders: {prompt} {workdir} {model} {provider}.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// "stdin" | "arg"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parser: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turbo_args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readonly_args: Option<Vec<String>>,
    /// Inference provider forwarded to CLIs that accept one (Hermes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// "auto" | "read-only" | "workspace-write" | "danger-full-access"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// Values may reference the vault with {secret:NAME}.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Points the CLI at the local /v1 proxy. Off by default so subscriptions keep their own login.
    #[serde(default, skip_serializing_if = "is_false")]
    pub use_local_proxy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,

    #[serde(flatten)]
    pub extra: Extra,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn default_worker_type() -> String {
    "api".to_string()
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            worker_type: default_worker_type(),
            enabled: true,
            role: None,
            model: None,
            context_window: None,
            router: None,
            base_url: None,
            api_key_env: None,
            protocol: None,
            command: None,
            preset: None,
            args: Vec::new(),
            prompt_mode: None,
            parser: None,
            model_args: None,
            ask_args: None,
            turbo_args: None,
            readonly_args: None,
            provider: None,
            sandbox: None,
            env: BTreeMap::new(),
            use_local_proxy: false,
            timeout_secs: None,
            extra: Extra::new(),
        }
    }
}

impl WorkerConfig {
    pub fn is_cli(&self) -> bool {
        self.worker_type.eq_ignore_ascii_case("cli-bridge")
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
    /// Have `routing.reviewer_worker` check every lane diff before it can be merged.
    #[serde(default = "default_true")]
    pub review_diffs: bool,
    /// Optional shell command run inside each lane before `git merge` touches `main` (e.g. `cargo test --quiet`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_gate_command: Option<String>,
    /// Starting base port assigned to Swarm worktree lanes (`PORT` / `SWEAT_LANE_PORT = base + 1 + idx`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_base_port: Option<u16>,
    /// Keys written by other Sweat tools; kept verbatim when the file is saved.
    #[serde(flatten)]
    pub extra: Extra,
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
            review_diffs: true,
            merge_gate_command: None,
            lane_base_port: None,
            extra: Extra::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingConfig {
    /// The agent that talks to the user. It receives every request and hands the work of the roles
    /// below over to their workers. Empty = each task goes straight to the worker of its role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_worker: Option<String>,
    #[serde(default = "default_true")]
    pub smart_routing: bool,
    #[serde(default)]
    pub mechanical_worker: Option<String>,
    /// Everyday coding tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_worker: Option<String>,
    /// Architecture, debugging and other hard reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architect_worker: Option<String>,
    /// Diff review (`/review` and Swarm lanes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_worker: Option<String>,
    #[serde(default)]
    pub default_chain: Vec<String>,
    #[serde(default)]
    pub failover: FailoverConfig,
    /// Set on the first save from the Studio. Until then an empty config is filled with the CLIs
    /// detected on this machine.
    #[serde(default, skip_serializing_if = "is_false")]
    pub configured: bool,
    /// Instruction profile every new conversation starts with (chosen in the Setup).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// "plan" | "ask" | "turbo": the composer mode the app opens with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<String>,
    /// Optional per-session USD spend guardrail for API-key workers (None or <= 0 = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_session_usd: Option<f64>,
    /// Keys written by other Sweat tools; kept verbatim when the file is saved.
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            lead_worker: None,
            smart_routing: true,
            mechanical_worker: None,
            code_worker: None,
            architect_worker: None,
            reviewer_worker: None,
            default_chain: Vec::new(),
            failover: FailoverConfig::default(),
            configured: false,
            default_profile: None,
            default_mode: None,
            max_session_usd: None,
            extra: Extra::new(),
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
    /// "off" | "workspace" | "strict" — OS-level shell sandboxing (bwrap on Linux, Seatbelt on macOS, workspace-guard on Windows).
    #[serde(default = "default_sandbox_mode")]
    pub sandbox_mode: String,
    #[serde(default)]
    pub rules: Vec<PermissionRuleConfig>,
}

fn default_perm_effect() -> String {
    "ask".to_string()
}

fn default_sandbox_mode() -> String {
    "off".to_string()
}

impl Default for PermissionConfig {
    fn default() -> Self {
        Self {
            default: default_perm_effect(),
            sandbox_mode: default_sandbox_mode(),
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageWorkerConfig {
    #[serde(rename = "type", default = "default_worker_type")]
    pub worker_type: String,
    /// "gemini" | "openai" | "fal-ai" | "automatic1111" | "comfyui" | "cli-bridge" | "agent"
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
    /// Provider "agent": id of the CLI worker that draws with its own image tool (e.g. "agy-sub").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// ComfyUI workflow exported in API format; {prompt}, {width}, {height}, {seed} are replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_path: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_image_output_dir")]
    pub output_dir: String,
    /// Keys written by other Sweat tools; kept verbatim when the file is saved.
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for ImageWorkerConfig {
    fn default() -> Self {
        Self {
            worker_type: default_worker_type(),
            provider: String::new(),
            model: String::new(),
            api_key_env: String::new(),
            base_url: None,
            command: None,
            args: Vec::new(),
            agent: None,
            workflow_path: None,
            enabled: true,
            output_dir: default_image_output_dir(),
            extra: Extra::new(),
        }
    }
}

fn default_image_output_dir() -> String {
    "./assets/images".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookConfig {
    pub id: String,
    /// "PreToolUse" | "PostToolUse" | "PostEdit" | "Stop"
    pub event: String,
    /// Wildcard matcher against tool name or file path (e.g. "*", "shell", "*.rs", "*.ts*").
    #[serde(default = "default_hook_matcher")]
    pub matcher: String,
    pub command: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

fn default_hook_matcher() -> String {
    "*".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HubItemRef {
    pub id: String,
    #[serde(default)]
    pub source: String,
    #[serde(default, rename = "ref", alias = "git_ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    /// Keys written by other Sweat tools; kept verbatim when the file is saved.
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HubMcpRef {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    /// Keys written by other Sweat tools; kept verbatim when the file is saved.
    #[serde(flatten)]
    pub extra: Extra,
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

static MANIFEST_LOCK: Mutex<()> = Mutex::new(());

pub fn global_manifest_path() -> PathBuf {
    sweat_root_dir().join("global.yaml")
}

/// Manifest in effect for `workdir`: explicit path, then the project's `sweat.yaml`, then the
/// global one.
pub fn resolve_manifest_path(explicit: Option<&Path>, workdir: &Path) -> PathBuf {
    if let Some(p) = explicit {
        return expand_tilde(&p.to_string_lossy());
    }
    let local = workdir.join("sweat.yaml");
    if local.is_file() {
        local
    } else {
        global_manifest_path()
    }
}

fn is_global(path: &Path) -> bool {
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(path) == canon(&global_manifest_path())
}

fn parse_file(path: &Path) -> Result<Option<HarnessManifest>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed to read {}: {}", path.display(), e)),
    };
    if raw.trim().is_empty() {
        return Ok(Some(HarnessManifest::default()));
    }
    let mut m: HarnessManifest = serde_yaml::from_str(&raw)
        .map_err(|e| format!("invalid YAML in {}: {}", path.display(), e))?;
    for w in m.workers.values_mut() {
        upgrade_worker(w);
    }
    Ok(Some(m))
}

/// v0.2 wrote literal default arguments that never worked on real installs (no
/// `--skip-git-repo-check`, prompt as argument, no streaming). Those exact lists are replaced by the
/// preset; anything the user customised is left alone.
fn upgrade_worker(w: &mut WorkerConfig) {
    if !w.is_cli() || w.preset.is_some() {
        return;
    }
    let Some(p) = w.command.as_deref().and_then(crate::cli_bridge::preset_for_command) else {
        return;
    };
    let args: Vec<&str> = w.args.iter().map(String::as_str).collect();
    let legacy: &[&str] = match p.id {
        "claude" => &["-p", "{prompt}", "--output-format", "json"],
        "codex" => &["exec", "{prompt}"],
        "opencode" => &["run", "{prompt}"],
        _ => &["{prompt}"],
    };
    if args.is_empty() || args == legacy {
        w.args.clear();
        w.preset = Some(p.id.to_string());
    }
}

fn is_unconfigured(m: &HarnessManifest) -> bool {
    !m.routing.configured && m.workers.is_empty() && m.routing.default_chain.is_empty()
}

/// The file as the user wrote it, without the global layer. Only the global manifest (or the lack
/// of any manifest) is filled in from detected CLIs; a project file inherits instead.
fn load_own(path: &Path) -> Result<HarnessManifest, String> {
    let global = is_global(path);
    let mut m = parse_file(path)?.unwrap_or_default();
    if m.version.is_empty() {
        m.version = default_version();
    }
    if global && is_unconfigured(&m) {
        fill_from_detection(&mut m, &scan_installed());
    }
    Ok(m)
}

fn merge_global(m: &mut HarnessManifest, global: HarnessManifest) {
    fn inherit<T, K: PartialEq>(own: &mut Vec<T>, from: Vec<T>, id: impl Fn(&T) -> K) {
        for item in from {
            if !own.iter().any(|x| id(x) == id(&item)) {
                own.push(item);
            }
        }
    }
    for (k, v) in global.routers {
        m.routers.entry(k).or_insert(v);
    }
    for (k, v) in global.workers {
        m.workers.entry(k).or_insert(v);
    }
    for (k, v) in global.image_workers.workers {
        m.image_workers.workers.entry(k).or_insert(v);
    }
    inherit(&mut m.skills, global.skills, |s| s.id.clone());
    inherit(&mut m.instructions, global.instructions, |s| s.id.clone());
    inherit(&mut m.mcp_servers, global.mcp_servers, |s| s.id.clone());
    inherit(&mut m.hooks, global.hooks, |h| h.id.clone());
    if m.routing.max_session_usd.is_none() {
        m.routing.max_session_usd = global.routing.max_session_usd;
    }
    if m.image_workers.default.is_none() {
        m.image_workers.default = global.image_workers.default;
    }
    if m.routing.default_chain.is_empty() && !m.routing.configured {
        m.routing.default_chain = global.routing.default_chain;
    }
    let r = &mut m.routing;
    r.lead_worker = r.lead_worker.take().or(global.routing.lead_worker);
    r.mechanical_worker = r.mechanical_worker.take().or(global.routing.mechanical_worker);
    r.code_worker = r.code_worker.take().or(global.routing.code_worker);
    r.architect_worker = r.architect_worker.take().or(global.routing.architect_worker);
    r.reviewer_worker = r.reviewer_worker.take().or(global.routing.reviewer_worker);
    if m.swarm.orchestrator.is_empty() {
        m.swarm.orchestrator = global.swarm.orchestrator;
    }
    if m.swarm.workers.is_empty() {
        m.swarm.workers = global.swarm.workers;
    }
}

/// Loads a manifest merged with `~/.sweat/global.yaml`. An explicit file that does not exist is an
/// error rather than a silent fallback.
pub fn load_manifest(path: &Path) -> Result<HarnessManifest, String> {
    if !path.exists() && !is_global(path) {
        return Err(format!("manifest not found: {}", path.display()));
    }
    let mut m = load_own(path)?;
    if !is_global(path) {
        merge_global(&mut m, load_own(&global_manifest_path())?);
    }
    Ok(m)
}

/// Whether `path` itself (not what it inherits) satisfies `test`.
pub fn manifest_defines(path: &Path, test: impl Fn(&HarnessManifest) -> bool) -> bool {
    (path.exists() || is_global(path)) && load_own(path).is_ok_and(|m| test(&m))
}

/// Read-modify-write of one manifest file. `edit` receives the file's own content plus the merged
/// view, so inherited global entries are never copied into the project by accident. Returns the new
/// merged manifest.
pub fn edit_manifest<T>(
    path: &Path,
    edit: impl FnOnce(&mut HarnessManifest, &HarnessManifest) -> Result<T, String>,
) -> Result<(HarnessManifest, T), String> {
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let merged = if path.exists() || is_global(path) {
        load_manifest(path)?
    } else {
        HarnessManifest::default()
    };
    let mut own = load_own(path)?;
    let out = edit(&mut own, &merged)?;
    if is_global(path) {
        own.routing.configured = true;
    }
    if path.exists() {
        let mut bak = path.file_name().unwrap_or_default().to_os_string();
        bak.push(".bak");
        let _ = fs::copy(path, path.with_file_name(bak));
    }
    save_manifest(&own, path)?;
    Ok((load_manifest(path)?, out))
}

/// Overwrites the backup too, for edits whose whole point is removing a secret from disk.
pub fn scrub_backup(path: &Path) {
    let mut bak = path.file_name().unwrap_or_default().to_os_string();
    bak.push(".bak");
    let bak = path.with_file_name(bak);
    if bak.exists() {
        let _ = fs::copy(path, bak);
    }
}

pub fn save_manifest(manifest: &HarnessManifest, path: &Path) -> Result<(), String> {
    let yaml = serde_yaml::to_string(manifest)
        .map_err(|e| format!("failed to serialize sweat.yaml: {}", e))?;
    crate::proc::atomic_write(path, yaml.as_bytes())
}

/// Drops every reference to a removed worker, or points it at the new id after a rename.
pub fn replace_worker_refs(m: &mut HarnessManifest, old: &str, new: Option<&str>) {
    let fix_list = |list: &mut Vec<String>| match new {
        Some(n) => list.iter_mut().filter(|w| *w == old).for_each(|w| *w = n.into()),
        None => list.retain(|w| w != old),
    };
    fix_list(&mut m.routing.default_chain);
    fix_list(&mut m.swarm.workers);
    let r = &mut m.routing;
    for slot in [
        &mut r.lead_worker,
        &mut r.mechanical_worker,
        &mut r.code_worker,
        &mut r.architect_worker,
        &mut r.reviewer_worker,
    ] {
        if slot.as_deref() == Some(old) {
            *slot = new.map(str::to_string);
        }
    }
    if let Some(new) = new {
        for w in m.image_workers.workers.values_mut().filter(|w| w.agent.as_deref() == Some(old)) {
            w.agent = Some(new.into());
        }
    }
    if m.swarm.orchestrator == old {
        m.swarm.orchestrator = new.unwrap_or("").into();
    }
}

pub fn default_image_workers() -> ImageWorkersSection {
    let api = |provider: &str, model: &str, key: &str| ImageWorkerConfig {
        provider: provider.into(),
        model: model.into(),
        api_key_env: key.into(),
        ..Default::default()
    };
    ImageWorkersSection {
        default: Some("gemini-image".into()),
        workers: BTreeMap::from([
            ("gemini-image".into(), api("gemini", "gemini-2.5-flash-image", "GEMINI_API_KEY")),
            ("openai-image".into(), api("openai", "gpt-image-1", "OPENAI_API_KEY")),
            ("fal-flux".into(), api("fal-ai", "fal-ai/flux/schnell", "FAL_KEY")),
        ]),
    }
}

/// Builds workers, failover chain and roles from the CLIs that really exist on this machine.
pub fn fill_from_detection(m: &mut HarnessManifest, found: &[DetectedCli]) {
    for cli in found {
        let Some((id, worker)) = worker_for(&cli.id) else {
            continue;
        };
        if cli.id == "ollama" {
            ensure_ollama_router(m);
            // Without a model name it only becomes usable once the user picks one.
        }
        m.workers.entry(id.clone()).or_insert(worker);
        if !m.routing.default_chain.contains(&id) {
            m.routing.default_chain.push(id);
        }
    }
    let chain = m.routing.default_chain.clone();
    let has = |id: &str| chain.iter().any(|w| w == id).then(|| id.to_string());
    let r = &mut m.routing;
    r.code_worker = r.code_worker.take().or_else(|| has("codex-sub"));
    r.architect_worker = r.architect_worker.take().or_else(|| has("claude-sub"));
    r.mechanical_worker = r.mechanical_worker.take().or_else(|| has("ollama-local"));
    if m.swarm.orchestrator.is_empty() {
        m.swarm.orchestrator = has("claude-sub")
            .or_else(|| chain.first().cloned())
            .unwrap_or_default();
    }
    if m.swarm.workers.is_empty() {
        m.swarm.workers = chain.iter().take(3).cloned().collect();
    }
    if m.image_workers.workers.is_empty() {
        m.image_workers = default_image_workers();
        if chain.iter().any(|w| w == "agy-sub") {
            // Works with the login the CLI already has, unlike the API providers, which need a key.
            m.image_workers.workers.insert(
                "agy-image".into(),
                ImageWorkerConfig { provider: "agent".into(), agent: Some("agy-sub".into()), ..Default::default() },
            );
            m.image_workers.default = Some("agy-image".into());
        }
    }
    if m.permissions.rules.is_empty() {
        m.permissions = default_permissions();
    }
}

pub fn ensure_ollama_router(m: &mut HarnessManifest) {
    m.routers
        .entry("ollama-local".into())
        .or_insert_with(|| RouterConfig {
            base_url: "http://localhost:11434/v1".into(),
            auto_discover_models: true,
            ..Default::default()
        });
}

fn default_permissions() -> PermissionConfig {
    let rule = |action: &str, resource: &str, effect: &str| PermissionRuleConfig {
        action: action.into(),
        resource: resource.into(),
        effect: effect.into(),
    };
    PermissionConfig {
        default: "ask".into(),
        sandbox_mode: "off".into(),
        rules: vec![
            rule("read", "*", "allow"),
            rule("glob", "*", "allow"),
            rule("grep", "*", "allow"),
            rule("git_diff", "*", "allow"),
            rule("shell", "rm -rf *", "deny"),
        ],
    }
}

pub fn default_starter_manifest() -> HarnessManifest {
    let mut m = HarnessManifest {
        project: "sweat-harness".into(),
        version: default_version(),
        ..Default::default()
    };
    fill_from_detection(&mut m, &scan_installed());
    m.routing.configured = true;
    m
}

/// Temporary Sweat home shared by every test that touches `~/.sweat`.
///
/// Each test starts from an empty `.sweat/` (vault, manifests, sessions) so one test never
/// leaks keys or state into the next one, and tests that run in the same process stay isolated.
#[cfg(test)]
pub fn test_home() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = std::env::temp_dir().join(format!("sweat_home_{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    std::env::set_var("SWEAT_HOME_OVERRIDE", &dir);
    let _ = fs::remove_dir_all(dir.join(".sweat"));
    let _ = fs::create_dir_all(dir.join(".sweat"));
    guard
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

    fn cli(id: &str) -> DetectedCli {
        DetectedCli {
            id: id.into(),
            label: id.into(),
            command: id.into(),
            path: format!("/bin/{id}"),
            alternatives: vec![],
            version: None,
            kind: "cli-bridge".into(),
            verified: true,
        }
    }

    #[test]
    fn chain_only_contains_detected_clis() {
        let mut m = HarnessManifest::default();
        fill_from_detection(&mut m, &[cli("codex"), cli("hermes")]);
        assert_eq!(m.routing.default_chain, ["codex-sub", "hermes-sub"]);
        assert!(!m.workers.contains_key("claude-sub"));
        assert_eq!(m.swarm.orchestrator, "codex-sub");
        assert_eq!(m.routing.architect_worker, None);
    }

    #[test]
    fn upgrades_broken_v02_defaults_only() {
        let mk = |args: &[&str]| WorkerConfig {
            worker_type: "cli-bridge".into(),
            command: Some("codex".into()),
            args: args.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let mut old = mk(&["exec", "{prompt}"]);
        upgrade_worker(&mut old);
        assert!(old.args.is_empty() && old.preset.as_deref() == Some("codex"));
        let mut mine = mk(&["exec", "--oss", "{prompt}"]);
        upgrade_worker(&mut mine);
        assert_eq!(mine.args.len(), 3);
    }

    #[test]
    fn project_edits_do_not_copy_global_items_and_keep_unknown_keys() {
        let _home = test_home();
        let global = global_manifest_path();
        fs::create_dir_all(global.parent().unwrap()).unwrap();
        fs::write(&global, "project: ''\nhub_only: 7\nworkers:\n  g: {type: api, base_url: 'http://x'}\nrouting: {default_chain: [g], future_key: 1}\nskills:\n- {id: sk, source: s, custom_field: keep}\n").unwrap();
        let dir = std::env::temp_dir().join(crate::store::new_id("sweat_cfg"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sweat.yaml");
        fs::write(&path, "project: p\n").unwrap();

        let (merged, ()) = edit_manifest(&path, |own, view| {
            assert_eq!(view.routing.default_chain, ["g"]);
            own.workers.insert("mine".into(), WorkerConfig::default());
            own.routing.default_chain = vec!["mine".into(), "g".into()];
            Ok(())
        })
        .unwrap();
        assert!(merged.workers.contains_key("g") && merged.skills.len() == 1);
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("id: sk") && !text.contains("http://x"));

        edit_manifest(&global, |own, _| {
            replace_worker_refs(own, "g", Some("renamed"));
            Ok(())
        })
        .unwrap();
        let text = fs::read_to_string(&global).unwrap();
        for keep in ["hub_only: 7", "future_key: 1", "custom_field: keep", "- renamed"] {
            assert!(text.contains(keep), "missing {keep} in:\n{text}");
        }
        assert!(global.with_file_name("global.yaml.bak").exists());
        let _ = fs::remove_dir_all(dir);
    }
}
