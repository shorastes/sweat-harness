//! Headless bridge to installed agent CLIs (Codex, Hermes, Claude Code, OpenCode, ...).
//!
//! The CLI keeps its own login: unless `use_local_proxy` is set, no `*_BASE_URL` is injected, so
//! subscriptions keep working. Prompts go through stdin whenever the CLI supports it, because
//! Windows caps command lines at 32k characters and `.cmd` shims cannot carry line breaks.

use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::cli_detect::resolve_command;
use crate::config::{harness_data_dir, WorkerConfig};
use crate::proc::{kill_tree, tokio_command};
use crate::providers::{is_rate_limit_text, WorkerCallResult};
use crate::run_ctx::RunCtx;
use crate::store::new_id;

const DEFAULT_TIMEOUT_SECS: u64 = 1800;
/// Longest prompt passed as an argument before spilling into a file.
const MAX_ARG_PROMPT: usize = 20_000;
const MAX_CAPTURE: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct CliPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub command: &'static str,
    pub worker_id: &'static str,
    pub role: &'static str,
    pub context_window: u64,
    pub args: &'static [&'static str],
    /// "stdin" | "arg"
    pub prompt_mode: &'static str,
    pub parser: &'static str,
    pub model_args: &'static [&'static str],
    pub provider_args: &'static [&'static str],
    /// Mode "Ask" (after the user approved the launch) or sandbox "workspace-write".
    pub ask_args: &'static [&'static str],
    /// Mode "Turbo".
    pub turbo_args: &'static [&'static str],
    pub readonly_args: &'static [&'static str],
    /// Sandbox "danger-full-access"; only ever used when chosen explicitly.
    pub danger_args: &'static [&'static str],
    pub verified: bool,
    pub note: &'static str,
}

/// Detection order is also the default failover order.
pub const PRESETS: &[CliPreset] = &[
    CliPreset {
        id: "codex",
        label: "Codex CLI",
        command: "codex",
        worker_id: "codex-sub",
        role: "code",
        context_window: 200_000,
        args: &["exec", "--skip-git-repo-check", "--json", "-C", "{workdir}"],
        prompt_mode: "stdin",
        parser: "codex-jsonl",
        model_args: &["-m", "{model}"],
        provider_args: &[],
        ask_args: &["--sandbox", "workspace-write"],
        turbo_args: &["--approve-for-me"],
        readonly_args: &["--sandbox", "read-only"],
        danger_args: &["--dangerously-bypass-approvals-and-sandbox"],
        verified: true,
        note: "Usa a assinatura do ChatGPT já autenticada no Codex.",
    },
    CliPreset {
        id: "hermes",
        label: "Hermes Agent",
        command: "hermes",
        worker_id: "hermes-sub",
        role: "general",
        context_window: 128_000,
        args: &["-z", "{prompt}", "--in", "{workdir}", "--usage-file", "{usage_file}"],
        prompt_mode: "arg",
        parser: "text",
        model_args: &["-m", "{model}"],
        provider_args: &["--provider", "{provider}"],
        ask_args: &[],
        turbo_args: &["--yolo"],
        readonly_args: &[],
        danger_args: &["--yolo"],
        verified: true,
        note: "No modo -z o Hermes aprova as próprias ferramentas e só imprime a resposta final.",
    },
    CliPreset {
        id: "claude",
        label: "Claude Code",
        command: "claude",
        worker_id: "claude-sub",
        role: "architect",
        context_window: 200_000,
        args: &[
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ],
        prompt_mode: "stdin",
        parser: "claude-stream-json",
        model_args: &["--model", "{model}"],
        provider_args: &[],
        ask_args: &["--permission-mode", "acceptEdits"],
        turbo_args: &["--permission-mode", "auto"],
        readonly_args: &["--permission-mode", "plan"],
        danger_args: &["--permission-mode", "bypassPermissions"],
        verified: true,
        note: "Usa o login já feito no Claude Code.",
    },
    CliPreset {
        id: "opencode",
        label: "OpenCode",
        command: "opencode",
        worker_id: "opencode-sub",
        role: "general",
        context_window: 200_000,
        args: &["run", "--format", "json"],
        prompt_mode: "stdin",
        parser: "opencode-json",
        model_args: &["-m", "{model}"],
        provider_args: &[],
        ask_args: &[],
        turbo_args: &[],
        readonly_args: &["--agent", "plan"],
        danger_args: &[],
        verified: false,
        note: "Modelo no formato provedor/modelo. Permissões vêm do opencode.json.",
    },
    CliPreset {
        id: "agy",
        label: "Antigravity CLI",
        command: "agy",
        worker_id: "agy-sub",
        role: "general",
        context_window: 200_000,
        args: &["-p", "{prompt}", "--output-format", "stream-json"],
        prompt_mode: "arg",
        parser: "agy-stream-json",
        model_args: &["--model", "{model}"],
        provider_args: &[],
        ask_args: &["--mode", "accept-edits"],
        turbo_args: &["--mode", "auto"],
        readonly_args: &["--mode", "plan"],
        danger_args: &["--dangerously-skip-permissions"],
        verified: true,
        note: "",
    },
    CliPreset {
        id: "gemini",
        label: "Gemini CLI",
        command: "gemini",
        worker_id: "gemini-sub",
        role: "general",
        context_window: 1_000_000,
        args: &["--output-format", "stream-json"],
        prompt_mode: "stdin",
        parser: "gemini-stream-json",
        model_args: &["-m", "{model}"],
        provider_args: &[],
        ask_args: &["--approval-mode", "auto_edit"],
        turbo_args: &["--approval-mode", "yolo"],
        readonly_args: &["--approval-mode", "plan"],
        danger_args: &["--approval-mode", "yolo"],
        verified: false,
        note: "",
    },
    CliPreset {
        id: "grok",
        label: "Grok CLI",
        command: "grok",
        worker_id: "grok-sub",
        role: "general",
        context_window: 256_000,
        args: &["-p", "{prompt}"],
        prompt_mode: "arg",
        parser: "text",
        model_args: &["-m", "{model}"],
        provider_args: &[],
        ask_args: &[],
        turbo_args: &[],
        readonly_args: &[],
        danger_args: &[],
        verified: false,
        note: "Preset genérico: ajuste os argumentos à sua versão e use Testar.",
    },
    CliPreset {
        id: "cursor",
        label: "Cursor Agent",
        command: "cursor-agent",
        worker_id: "cursor-sub",
        role: "code",
        context_window: 200_000,
        args: &["-p", "{prompt}", "--output-format", "text"],
        prompt_mode: "arg",
        parser: "text",
        model_args: &["--model", "{model}"],
        provider_args: &[],
        ask_args: &[],
        turbo_args: &["--force"],
        readonly_args: &[],
        danger_args: &["--force"],
        verified: false,
        note: "Usa a sessão autenticada do Cursor Agent CLI.",
    },
    CliPreset {
        id: "qwen",
        label: "Qwen Code",
        command: "qwen",
        worker_id: "qwen-sub",
        role: "code",
        context_window: 256_000,
        args: &["-p", "{prompt}"],
        prompt_mode: "arg",
        parser: "text",
        model_args: &["-m", "{model}"],
        provider_args: &[],
        ask_args: &[],
        turbo_args: &["--yolo"],
        readonly_args: &[],
        danger_args: &["--yolo"],
        verified: false,
        note: "Inclui ferramenta nativa image_gen quando configurado com rota de imagem.",
    },
    CliPreset {
        id: "zcode",
        label: "ZCode",
        command: "zcode",
        worker_id: "zcode-sub",
        role: "general",
        context_window: 128_000,
        args: &["-p", "{prompt}"],
        prompt_mode: "arg",
        parser: "text",
        model_args: &["--model", "{model}"],
        provider_args: &[],
        ask_args: &[],
        turbo_args: &[],
        readonly_args: &[],
        danger_args: &[],
        verified: false,
        note: "Preset genérico: ajuste os argumentos à sua versão e use Testar.",
    },
];

pub fn preset(id: &str) -> Option<&'static CliPreset> {
    PRESETS.iter().find(|p| p.id.eq_ignore_ascii_case(id))
}

/// Matches a `command` such as `C:\...\codex.exe` or `codex` to its preset.
pub fn preset_for_command(command: &str) -> Option<&'static CliPreset> {
    let file = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
    PRESETS
        .iter()
        .find(|p| p.command.eq_ignore_ascii_case(stem))
}

pub fn preset_of(worker: &WorkerConfig) -> Option<&'static CliPreset> {
    match worker.preset.as_deref() {
        Some("custom") => None,
        Some(id) => preset(id),
        None => worker.command.as_deref().and_then(preset_for_command),
    }
}

/// True when the CLI cannot change files with this configuration, so launching it needs no prompt.
pub fn is_read_only(worker: &WorkerConfig, ctx_read_only: bool) -> bool {
    let has_mode = worker
        .readonly_args
        .as_ref()
        .map(|a| !a.is_empty())
        .or_else(|| preset_of(worker).map(|p| !p.readonly_args.is_empty()))
        .unwrap_or(false);
    has_mode && (ctx_read_only || worker.sandbox.as_deref() == Some("read-only"))
}

/// How to start a resolved file: directly, or through `node` when it is an npm `.cmd` shim.
#[derive(Debug)]
pub struct Launcher {
    pub program: PathBuf,
    pub prefix: Vec<String>,
    is_batch: bool,
}

impl Launcher {
    pub fn new(path: &Path) -> Self {
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(ext.as_str(), "cmd" | "bat") {
            if let Some((node, script)) = unwrap_node_shim(path) {
                return Self {
                    program: node,
                    prefix: vec![script],
                    is_batch: false,
                };
            }
            return Self {
                program: path.to_path_buf(),
                prefix: vec![],
                is_batch: true,
            };
        }
        Self {
            program: path.to_path_buf(),
            prefix: vec![],
            is_batch: false,
        }
    }
}

/// npm shims only forward to `node script.js %*`. Calling node directly avoids cmd.exe's 8k limit
/// and its refusal to pass line breaks. Shims that do anything else are launched untouched.
fn unwrap_node_shim(path: &Path) -> Option<(PathBuf, String)> {
    let raw = std::fs::read_to_string(path).ok()?;
    if raw.len() > 8192 {
        return None;
    }
    for line in raw.lines() {
        let l = line.trim().trim_start_matches('@').to_ascii_lowercase();
        if let Some(rest) = l.strip_prefix("set ") {
            let var = rest.trim_start_matches('"');
            if !["_prog=", "dp0=", "pathext="]
                .iter()
                .any(|p| var.starts_with(p))
            {
                return None;
            }
        }
    }
    let line = raw
        .lines()
        .rev()
        .find(|l| l.contains("%*") && l.to_ascii_lowercase().contains("js\""))?;
    if !line.to_ascii_lowercase().contains("node") && !line.contains("%_prog%") {
        return None;
    }
    let script = line.split('"').find(|part| {
        let p = part.to_ascii_lowercase();
        p.ends_with(".js") || p.ends_with(".mjs") || p.ends_with(".cjs")
    })?;
    let dir = path.parent()?;
    let dir_s = format!("{}\\", dir.to_string_lossy());
    let mut full = script
        .replace("%~dp0\\", &dir_s)
        .replace("%~dp0", &dir_s)
        .replace("%dp0%\\", &dir_s)
        .replace("%dp0%", &dir_s);
    while let Some(start) = full.find('%') {
        let end = full[start + 1..].find('%')? + start + 1;
        let value = std::env::var(&full[start + 1..end]).ok()?;
        full.replace_range(start..=end, &value);
    }
    if !Path::new(&full).is_file() {
        return None;
    }
    let local = dir.join("node.exe");
    let node = if local.is_file() {
        local
    } else {
        resolve_command("node")?
    };
    Some((node, full))
}

#[derive(Debug)]
pub struct Invocation {
    pub args: Vec<String>,
    pub stdin: Option<String>,
    pub parser: String,
    temp_files: Vec<PathBuf>,
    usage_file: Option<PathBuf>,
}

fn to_vec(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// Builds the final argument vector. Worker fields override the preset one by one, so a user can
/// change a single flag without redefining the whole command.
pub fn build_invocation(
    worker: &WorkerConfig,
    prompt: &str,
    workdir: &Path,
    turbo: bool,
    read_only: bool,
) -> Result<Invocation, String> {
    let p = preset_of(worker);
    let mut template = if worker.args.is_empty() {
        p.map(|p| to_vec(p.args)).unwrap_or_default()
    } else {
        worker.args.clone()
    };
    let mode = worker
        .prompt_mode
        .clone()
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| {
            if worker.args.is_empty() {
                p.map(|p| p.prompt_mode).unwrap_or("stdin").to_string()
            } else if worker.args.iter().any(|a| a.contains("{prompt}")) {
                "arg".into()
            } else {
                "stdin".into()
            }
        });

    let pick = |own: &Option<Vec<String>>, def: fn(&CliPreset) -> &'static [&'static str]| {
        own.clone()
            .unwrap_or_else(|| p.map(|p| to_vec(def(p))).unwrap_or_default())
    };
    let sandbox = worker.sandbox.as_deref().unwrap_or("auto");
    let mode_args = if read_only || sandbox == "read-only" {
        pick(&worker.readonly_args, |p| p.readonly_args)
    } else if sandbox == "danger-full-access" {
        p.map(|p| to_vec(p.danger_args)).unwrap_or_default()
    } else if turbo && sandbox != "workspace-write" {
        pick(&worker.turbo_args, |p| p.turbo_args)
    } else {
        pick(&worker.ask_args, |p| p.ask_args)
    };
    // A flag already written by hand in `args` wins over the automatic one.
    let mut extend = |extra: Vec<String>| {
        if extra.first().is_some_and(|f| !template.contains(f)) {
            template.extend(extra);
        }
    };
    extend(mode_args);
    let model = worker.model.as_deref().map(str::trim).unwrap_or("");
    if !model.is_empty() && !worker.args.iter().any(|a| a.contains("{model}")) {
        extend(pick(&worker.model_args, |p| p.model_args));
    }
    let provider = worker.provider.as_deref().map(str::trim).unwrap_or("");
    if !provider.is_empty() {
        extend(p.map(|p| to_vec(p.provider_args)).unwrap_or_default());
    }

    let mut temp_files = Vec::new();
    let mut prompt_arg = prompt.to_string();
    if mode == "arg" {
        if !template.iter().any(|a| a.contains("{prompt}")) {
            template.push("{prompt}".into());
        }
        if prompt.len() > MAX_ARG_PROMPT {
            let dir = harness_data_dir().join("prompts");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let file = dir.join(format!("{}.md", new_id("prompt")));
            std::fs::write(&file, prompt)
                .map_err(|e| format!("cannot spill long prompt: {}", e))?;
            prompt_arg = format!(
                "Read the file {} completely and carry out the instructions in it. It is your full prompt.",
                file.display()
            );
            temp_files.push(file);
        }
    } else {
        template.retain(|a| a != "{prompt}");
    }
    let mut usage_file = None;
    if template.iter().any(|a| a.contains("{usage_file}")) {
        let dir = harness_data_dir().join("prompts");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let f = dir.join(format!("{}.usage.json", new_id("usage")));
        temp_files.push(f.clone());
        usage_file = Some(f);
    }
    let usage_s = usage_file
        .as_ref()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_default();
    let workdir_s = workdir.to_string_lossy();
    let args = template
        .iter()
        .map(|a| {
            // `{prompt}` last: placeholders inside the prompt text must stay literal.
            a.replace("{workdir}", &workdir_s)
                .replace("{model}", model)
                .replace("{provider}", provider)
                .replace("{usage_file}", &usage_s)
                .replace("{prompt}", &prompt_arg)
        })
        .collect();
    let parser = worker
        .parser
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| p.map(|p| p.parser).unwrap_or("text").to_string());
    Ok(Invocation {
        args,
        stdin: (mode != "arg").then(|| prompt.to_string()),
        parser,
        temp_files,
        usage_file,
    })
}

// ---------------------------------------------------------------------------------------------
// Output parsers
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Delta(String),
    ToolStarted {
        id: String,
        name: String,
        detail: String,
    },
    ToolFinished {
        id: String,
        ok: bool,
        output: String,
    },
}

/// Turns one CLI's stdout into [`StreamEvent`]s while accumulating the final answer.
#[derive(Default)]
pub struct OutputParser {
    kind: String,
    pub text: String,
    pub error: Option<String>,
    /// The CLI itself reported the turn as failed, whatever its exit code says.
    pub failed: bool,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    seen_text: HashMap<String, usize>,
    open_tools: HashSet<String>,
    saw_partial: bool,
    raw: String,
}

fn str_at<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or("")
}

fn num_at(v: &Value, path: &str) -> u64 {
    v.pointer(path).and_then(Value::as_u64).unwrap_or(0)
}

fn compact(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(o) => {
            for k in ["command", "file_path", "path", "pattern", "query", "url"] {
                if let Some(s) = o.get(k).and_then(Value::as_str) {
                    return s.to_string();
                }
            }
            v.to_string()
        }
        _ => v.to_string(),
    }
}

fn error_text(v: &Value) -> String {
    for p in ["/error/message", "/error/data/message", "/message", "/error"] {
        let s = str_at(v, p);
        if !s.is_empty() {
            // Codex nests the API error as a JSON string.
            if let Ok(inner) = serde_json::from_str::<Value>(s) {
                let m = str_at(&inner, "/error/message");
                if !m.is_empty() {
                    return m.to_string();
                }
            }
            return s.to_string();
        }
    }
    v.to_string().chars().take(400).collect()
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            if c != '\r' {
                out.push(c);
            }
            continue;
        }
        match it.next() {
            Some('[') => {
                for n in it.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(n) = it.next() {
                    if n == '\u{7}' {
                        break;
                    }
                    if n == '\u{1b}' {
                        it.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

impl OutputParser {
    pub fn new(kind: &str) -> Self {
        Self {
            kind: kind.to_string(),
            ..Default::default()
        }
    }

    fn push(&mut self, out: &mut Vec<StreamEvent>, text: &str) {
        if !text.is_empty() {
            self.text.push_str(text);
            out.push(StreamEvent::Delta(text.to_string()));
        }
    }

    /// Emits only the unseen suffix of a message that is re-sent as it grows.
    fn push_snapshot(&mut self, out: &mut Vec<StreamEvent>, id: &str, full: &str) {
        let seen = self.seen_text.get(id).copied().unwrap_or(0);
        if full.len() <= seen || !full.is_char_boundary(seen) {
            return;
        }
        if seen == 0 && !self.text.is_empty() && !self.text.ends_with("\n\n") {
            self.push(out, "\n\n");
        }
        self.push(out, &full[seen..]);
        self.seen_text.insert(id.to_string(), full.len());
    }

    fn start_tool(&mut self, out: &mut Vec<StreamEvent>, id: &str, name: &str, detail: String) {
        if self.open_tools.insert(id.to_string()) {
            out.push(StreamEvent::ToolStarted {
                id: id.into(),
                name: name.into(),
                detail,
            });
        }
    }

    pub fn feed(&mut self, line: &str) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if self.kind == "text" || self.kind == "json-result" {
            let clean = strip_ansi(line);
            if self.kind == "text" {
                self.push(&mut out, &clean);
            } else if self.raw.len() < MAX_CAPTURE {
                self.raw.push_str(&clean);
            }
            return out;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return out;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            // Banners and warnings mixed into a JSONL stream; kept only for diagnostics.
            if self.raw.len() < 16_384 {
                self.raw.push_str(line);
            }
            return out;
        };
        match self.kind.as_str() {
            "codex-jsonl" => self.codex(&v, &mut out),
            "claude-stream-json" => self.claude(&v, &mut out),
            "opencode-json" => self.opencode(&v, &mut out),
            "agy-stream-json" => self.agy(&v, &mut out),
            "gemini-stream-json" => self.gemini(&v, &mut out),
            _ => self.push(&mut out, line),
        }
        out
    }

    fn codex(&mut self, v: &Value, out: &mut Vec<StreamEvent>) {
        let kind = str_at(v, "/type");
        match kind {
            "item.started" | "item.updated" | "item.completed" => {
                let item = &v["item"];
                let id = str_at(item, "/id").to_string();
                let done = kind == "item.completed";
                let (name, detail, output) = match str_at(item, "/type") {
                    "agent_message" => {
                        let text = str_at(item, "/text").to_string();
                        self.push_snapshot(out, &id, &text);
                        return;
                    }
                    "command_execution" => (
                        "shell".to_string(),
                        str_at(item, "/command").to_string(),
                        str_at(item, "/aggregated_output").to_string(),
                    ),
                    "file_change" => {
                        let files = item["changes"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .map(|c| {
                                        format!("{} {}", str_at(c, "/kind"), str_at(c, "/path"))
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default();
                        ("edit".to_string(), files, String::new())
                    }
                    "mcp_tool_call" => (
                        format!("{}.{}", str_at(item, "/server"), str_at(item, "/tool")),
                        compact(&item["arguments"]),
                        compact(&item["result"]),
                    ),
                    "web_search" => (
                        "web_search".to_string(),
                        str_at(item, "/query").to_string(),
                        String::new(),
                    ),
                    _ => return,
                };
                self.start_tool(out, &id, &name, detail);
                if done {
                    let status = str_at(item, "/status");
                    let exit = item["exit_code"].as_i64().unwrap_or(0);
                    out.push(StreamEvent::ToolFinished {
                        id,
                        ok: !matches!(status, "failed" | "declined") && exit == 0,
                        output,
                    });
                }
            }
            "turn.completed" => {
                self.failed = false;
                self.prompt_tokens += num_at(v, "/usage/input_tokens");
                self.completion_tokens += num_at(v, "/usage/output_tokens");
            }
            "turn.failed" => {
                self.failed = true;
                self.error = Some(error_text(v));
            }
            // Also used for "Reconnecting... 1/5" notices, so it is not fatal on its own.
            "error" => self.error = Some(error_text(v)),
            _ => {}
        }
    }

    fn claude(&mut self, v: &Value, out: &mut Vec<StreamEvent>) {
        let main_agent = v["parent_tool_use_id"].is_null();
        match str_at(v, "/type") {
            "stream_event" if main_agent => {
                match str_at(v, "/event/type") {
                    "content_block_start"
                        if str_at(v, "/event/content_block/type") == "text"
                            && !self.text.is_empty()
                            && !self.text.ends_with('\n') =>
                    {
                        self.push(out, "\n\n")
                    }
                    "content_block_delta" if str_at(v, "/event/delta/type") == "text_delta" => {
                        self.saw_partial = true;
                        let t = str_at(v, "/event/delta/text").to_string();
                        self.push(out, &t);
                    }
                    _ => {}
                }
            }
            "assistant" => {
                let id = str_at(v, "/message/id").to_string();
                for (i, b) in v["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    match str_at(b, "/type") {
                        "text" if main_agent && !self.saw_partial => {
                            let t = str_at(b, "/text").to_string();
                            self.push_snapshot(out, &format!("{}:{}:{}", id, i, t.len()), &t);
                        }
                        "tool_use" => {
                            let tid = str_at(b, "/id").to_string();
                            let name = str_at(b, "/name").to_string();
                            self.start_tool(out, &tid, &name, compact(&b["input"]));
                        }
                        _ => {}
                    }
                }
            }
            "user" => {
                for b in v["message"]["content"].as_array().into_iter().flatten() {
                    if str_at(b, "/type") == "tool_result" {
                        let output = match &b["content"] {
                            Value::Array(parts) => parts
                                .iter()
                                .filter_map(|p| p["text"].as_str())
                                .collect::<Vec<_>>()
                                .join("\n"),
                            other => compact(other),
                        };
                        out.push(StreamEvent::ToolFinished {
                            id: str_at(b, "/tool_use_id").into(),
                            ok: b["is_error"].as_bool() != Some(true),
                            output,
                        });
                    }
                }
            }
            "result" => {
                self.prompt_tokens = num_at(v, "/usage/input_tokens")
                    + num_at(v, "/usage/cache_creation_input_tokens")
                    + num_at(v, "/usage/cache_read_input_tokens");
                self.completion_tokens = num_at(v, "/usage/output_tokens");
                let result = str_at(v, "/result").to_string();
                if v["is_error"].as_bool() == Some(true) {
                    self.failed = true;
                    self.error = Some(if result.is_empty() {
                        str_at(v, "/subtype").to_string()
                    } else {
                        result
                    });
                } else if self.text.trim().is_empty() {
                    self.push(out, &result);
                }
            }
            _ => {}
        }
    }

    fn opencode(&mut self, v: &Value, out: &mut Vec<StreamEvent>) {
        let part = &v["part"];
        match str_at(v, "/type") {
            "text" => {
                let id = str_at(part, "/id").to_string();
                let t = str_at(part, "/text").to_string();
                self.push_snapshot(out, &id, &t);
            }
            "tool_use" | "tool" => {
                let id = [str_at(part, "/callID"), str_at(part, "/id")]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .unwrap_or("tool")
                    .to_string();
                let name = str_at(part, "/tool").to_string();
                self.start_tool(out, &id, &name, compact(&part["state"]["input"]));
                let status = str_at(part, "/state/status");
                if matches!(status, "completed" | "error") {
                    let output = if status == "error" {
                        compact(&part["state"]["error"])
                    } else {
                        compact(&part["state"]["output"])
                    };
                    out.push(StreamEvent::ToolFinished {
                        id,
                        ok: status == "completed",
                        output,
                    });
                }
            }
            "step_finish" => {
                self.prompt_tokens +=
                    num_at(part, "/tokens/input") + num_at(part, "/tokens/cache/read");
                self.completion_tokens += num_at(part, "/tokens/output");
            }
            "error" => {
                self.failed = true;
                self.error = Some(error_text(v));
            }
            _ => {}
        }
    }

    fn agy(&mut self, v: &Value, out: &mut Vec<StreamEvent>) {
        match str_at(v, "/event") {
            "step_update" => {
                let s = &v["step_update"];
                let kind = str_at(s, "/step_type");
                if kind == "agent_response" {
                    let t = str_at(s, "/text_delta").to_string();
                    self.push(out, &t);
                } else if !matches!(kind, "" | "user_input") {
                    let id = format!("step-{}", num_at(s, "/step_index"));
                    let state = str_at(s, "/state");
                    self.start_tool(out, &id, kind, compact(&s["tool_input"]));
                    if matches!(state, "DONE" | "ERROR") {
                        out.push(StreamEvent::ToolFinished {
                            id,
                            ok: state == "DONE",
                            output: compact(&s["tool_output"]),
                        });
                    }
                }
            }
            "result" => {
                let r = &v["result"];
                self.prompt_tokens = num_at(r, "/usage/input_tokens");
                self.completion_tokens = num_at(r, "/usage/output_tokens");
                let status = str_at(r, "/status");
                if !matches!(status, "SUCCESS" | "") {
                    self.failed = true;
                    self.error = Some(error_text(r));
                } else if self.text.trim().is_empty() {
                    let t = str_at(r, "/response").to_string();
                    self.push(out, &t);
                }
            }
            "error" => {
                self.failed = true;
                self.error = Some(error_text(v));
            }
            _ => {}
        }
    }

    fn gemini(&mut self, v: &Value, out: &mut Vec<StreamEvent>) {
        match str_at(v, "/type") {
            "message" if str_at(v, "/role") == "assistant" => {
                let t = str_at(v, "/content").to_string();
                self.push(out, &t);
            }
            "tool_use" => {
                let id = str_at(v, "/tool_id").to_string();
                let name = str_at(v, "/tool_name").to_string();
                self.start_tool(out, &id, &name, compact(&v["parameters"]));
            }
            "tool_result" => out.push(StreamEvent::ToolFinished {
                id: str_at(v, "/tool_id").into(),
                ok: str_at(v, "/status") != "error",
                output: compact(&v["output"]),
            }),
            "result" => {
                self.prompt_tokens = num_at(v, "/stats/input_tokens");
                self.completion_tokens = num_at(v, "/stats/output_tokens");
                if str_at(v, "/status") == "error" {
                    self.failed = true;
                    self.error = Some(error_text(v));
                }
            }
            "error" => self.error = Some(error_text(v)),
            _ => {}
        }
    }

    /// Handles formats that only make sense once stdout is complete.
    pub fn finish(&mut self) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if self.kind == "json-result" {
            let raw = std::mem::take(&mut self.raw);
            let text = serde_json::from_str::<Value>(raw.trim())
                .ok()
                .and_then(|v| {
                    ["result", "response", "output", "text", "content"]
                        .iter()
                        .find_map(|k| v[*k].as_str().map(str::to_string))
                })
                .unwrap_or(raw);
            self.push(&mut out, &text);
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------------------------

fn failure(msg: String, exit_code: i32, started: Instant) -> WorkerCallResult {
    WorkerCallResult {
        exit_code,
        error_message: msg,
        elapsed_ms: started.elapsed().as_millis() as u64,
        ..Default::default()
    }
}

struct TempFiles(Vec<PathBuf>);
impl Drop for TempFiles {
    fn drop(&mut self) {
        for f in &self.0 {
            let _ = std::fs::remove_file(f);
        }
    }
}

pub async fn run_cli_worker(
    ctx: &RunCtx,
    worker_id: &str,
    worker: &WorkerConfig,
    workdir: &Path,
    prompt: &str,
) -> WorkerCallResult {
    let started = Instant::now();
    let Some(command) = worker.command.as_deref().filter(|c| !c.trim().is_empty()) else {
        return failure(format!("worker '{}' sem comando configurado", worker_id), 1, started);
    };
    let Some(path) = resolve_command(command) else {
        return failure(
            format!(
                "CLI '{}' não encontrado no PATH nem nas pastas padrão. Instale-o ou informe o caminho completo no worker.",
                command
            ),
            127,
            started,
        );
    };
    let mut inv = match build_invocation(worker, prompt, workdir, ctx.turbo, ctx.read_only) {
        Ok(i) => i,
        Err(e) => return failure(e, 1, started),
    };
    if ctx.delegated && preset_of(worker).is_some_and(|p| p.id == "codex") && crate::image_bridge::is_installed("codex") {
        // Codex does not pass our environment on to its MCP servers, so the loop guard below would
        // not reach them; the harness server is switched off for this run instead.
        inv.args.extend(["-c".into(), format!("mcp_servers.{}.enabled=false", crate::image_bridge::MCP_NAME)]);
    }
    let _cleanup = TempFiles(inv.temp_files.clone());
    let launcher = Launcher::new(&path);
    if launcher.is_batch && inv.args.iter().any(|a| a.contains(['\n', '\r'])) {
        return failure(
            format!(
                "{} é um script .cmd e não aceita quebras de linha em argumentos; mude o modo do prompt para stdin",
                path.display()
            ),
            1,
            started,
        );
    }

    let mut cmd = tokio_command(&launcher.program);
    cmd.args(&launcher.prefix)
        .args(&inv.args)
        .current_dir(workdir)
        .env("NO_COLOR", "1")
        // Python CLIs fall back to the ANSI code page on Windows pipes and mangle accents.
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(if inv.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if ctx.delegated {
        cmd.env(crate::image_bridge::DELEGATED_ENV, "1");
    }
    if let Some(swm) = ctx.swarm_id.as_deref() {
        cmd.env("SWEAT_SWARM_ID", swm);
    }
    if let Some(lane) = ctx.lane.as_deref() {
        cmd.env("SWEAT_SWARM_LANE", lane);
    }
    if let Some(board) = ctx.swarm_board_path.as_deref() {
        cmd.env("SWEAT_SWARM_BOARD", board);
    }
    if let Some(px) = ctx.proxy_url.as_deref() {
        // Lets MCP servers started by this CLI (sweat-image) reach the Studio to ask approvals.
        cmd.env("SWEAT_HARNESS_URL", px.trim_end_matches('/'));
    }
    if worker.use_local_proxy {
        match ctx.proxy_url.as_deref() {
            Some(px) => {
                let base = px.trim_end_matches('/');
                cmd.env("OPENAI_BASE_URL", format!("{}/v1", base))
                    .env("ANTHROPIC_BASE_URL", base);
            }
            None => {
                return failure(
                    "use_local_proxy exige o servidor do Sweat Harness em execução".into(),
                    1,
                    started,
                )
            }
        }
    }
    for (k, v) in &worker.env {
        match crate::secrets::expand_refs(v) {
            Ok(value) => {
                cmd.env(k, value);
            }
            Err(e) => return failure(format!("variável {}: {}", k, e), 1, started),
        }
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return failure(format!("falha ao iniciar {}: {}", path.display(), e), 126, started),
    };
    let pid = child.id();
    if let (Some(text), Some(mut stdin)) = (inv.stdin, child.stdin.take()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(text.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(256);
    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        if tx.send(line).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    let stderr = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let mut tail: Vec<u8> = Vec::new();
        if let Some(mut s) = stderr {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = s.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > 64 * 1024 {
                    tail.drain(..tail.len() - 32 * 1024);
                }
            }
        }
        strip_ansi(&String::from_utf8_lossy(&tail))
    });

    let mut parser = OutputParser::new(&inv.parser);
    let forward = |events: Vec<StreamEvent>| {
        for ev in events {
            match ev {
                StreamEvent::Delta(t) => ctx.delta(&t),
                StreamEvent::ToolStarted { id, name, detail } => {
                    ctx.tool_started(&id, &name, &detail)
                }
                StreamEvent::ToolFinished { id, ok, output } => ctx.tool_finished(&id, ok, &output),
            }
        }
    };
    let limit = Duration::from_secs(worker.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS).max(5));
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    let mut exit: Option<std::io::Result<std::process::ExitStatus>> = None;
    let mut stopped: Option<String> = None;
    loop {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => { stopped = Some("cancelado pelo usuário".into()); break; }
            line = rx.recv() => match line {
                Some(l) => forward(parser.feed(&l)),
                None => break,
            },
            _ = &mut deadline => {
                // After exit this is only the grace period for a background grandchild that
                // inherited stdout; the CLI itself finished normally.
                if exit.is_none() {
                    stopped = Some(format!("tempo limite de {}s atingido", limit.as_secs()));
                }
                break;
            }
            status = child.wait(), if exit.is_none() => {
                exit = Some(status);
                deadline.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(3));
            }
        }
    }
    if let Some(reason) = stopped {
        if let Some(pid) = pid {
            kill_tree(pid).await;
        }
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        forward(parser.finish());
        return WorkerCallResult {
            cancelled: ctx.cancel.is_cancelled(),
            output: parser.text,
            ..failure(reason, -1, started)
        };
    }
    forward(parser.finish());
    let status = match exit {
        Some(s) => s,
        None => match tokio::time::timeout(Duration::from_secs(15), child.wait()).await {
            Ok(s) => s,
            Err(_) => {
                if let Some(pid) = pid {
                    kill_tree(pid).await;
                }
                child.wait().await
            }
        },
    };
    let stderr_text = tokio::time::timeout(Duration::from_secs(2), stderr_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let exit_code = status.as_ref().ok().and_then(|s| s.code()).unwrap_or(-1);
    let success = status.map(|s| s.success()).unwrap_or(false);

    if let Some(usage) = inv
        .usage_file
        .as_ref()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    {
        parser.prompt_tokens = num_at(&usage, "/input_tokens");
        parser.completion_tokens = num_at(&usage, "/output_tokens");
        if usage["failed"].as_bool() == Some(true) {
            parser.failed = true;
        }
    }
    if parser.prompt_tokens == 0 {
        parser.prompt_tokens = crate::context::estimate_tokens(prompt);
        parser.completion_tokens = crate::context::estimate_tokens(&parser.text);
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let has_text = !parser.text.trim().is_empty();
    if success && !parser.failed && has_text {
        return WorkerCallResult {
            succeeded: true,
            http_status: 200,
            output: parser.text,
            prompt_tokens: parser.prompt_tokens,
            completion_tokens: parser.completion_tokens,
            elapsed_ms,
            ..Default::default()
        };
    }
    let last_lines = |s: &str| {
        let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(8)..].join("\n")
    };
    let error_message = parser
        .error
        .clone()
        .filter(|e| !e.trim().is_empty())
        .or_else(|| Some(last_lines(&stderr_text)).filter(|s| !s.is_empty()))
        .or_else(|| Some(last_lines(&parser.raw)).filter(|s| !s.is_empty()))
        .or_else(|| (!success).then(|| last_lines(&parser.text)).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| {
            if success {
                format!("{} terminou sem produzir resposta", command)
            } else {
                format!("{} saiu com código {}", command, exit_code)
            }
        });
    let rate_limited = is_rate_limit_text(&error_message)
        || (!success && is_rate_limit_text(&last_lines(&parser.text)));
    WorkerCallResult {
        rate_limited,
        http_status: if rate_limited { 429 } else { 0 },
        exit_code: if exit_code == 0 { 1 } else { exit_code },
        output: parser.text,
        error_message,
        prompt_tokens: parser.prompt_tokens,
        completion_tokens: parser.completion_tokens,
        elapsed_ms,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cli(id: &str) -> WorkerConfig {
        crate::cli_detect::worker_for(id).unwrap().1
    }

    fn feed(p: &mut OutputParser, lines: &[Value]) -> Vec<StreamEvent> {
        lines.iter().flat_map(|l| p.feed(&l.to_string())).collect()
    }

    #[test]
    fn codex_uses_stdin_and_never_needs_git() {
        let mut w = cli("codex");
        w.model = Some("gpt-x".into());
        let inv = build_invocation(&w, "olá\nmundo", Path::new("/w"), false, false).unwrap();
        assert_eq!(
            inv.args,
            ["exec", "--skip-git-repo-check", "--json", "-C", "/w", "--sandbox", "workspace-write", "-m", "gpt-x"]
        );
        assert_eq!(inv.stdin.as_deref(), Some("olá\nmundo"));
        let turbo = build_invocation(&w, "x", Path::new("/w"), true, false).unwrap();
        assert!(turbo.args.contains(&"--approve-for-me".to_string()));
        assert!(!turbo.args.contains(&"--sandbox".to_string()));
        w.sandbox = Some("workspace-write".into());
        let pinned = build_invocation(&w, "x", Path::new("/w"), true, false).unwrap();
        assert!(pinned.args.contains(&"workspace-write".to_string()));
        let ro = build_invocation(&w, "x", Path::new("/w"), true, true).unwrap();
        assert!(ro.args.contains(&"read-only".to_string()));
    }

    #[test]
    fn hermes_gets_prompt_as_argument_and_spills_when_long() {
        let _home = crate::config::test_home();
        let mut w = cli("hermes");
        w.provider = Some("openrouter".into());
        let inv = build_invocation(&w, "oi {model}", Path::new("/w"), true, false).unwrap();
        assert_eq!(&inv.args[..4], ["-z", "oi {model}", "--in", "/w"]);
        assert!(inv.args.contains(&"--yolo".to_string()));
        assert!(inv.args.contains(&"openrouter".to_string()));
        assert!(inv.stdin.is_none());

        let long = "x".repeat(MAX_ARG_PROMPT + 1);
        let inv = build_invocation(&w, &long, Path::new("/w"), false, false).unwrap();
        assert!(inv.args[1].len() < 600);
        assert_eq!(std::fs::read_to_string(&inv.temp_files[0]).unwrap(), long);
        drop(TempFiles(inv.temp_files));
    }

    #[test]
    fn custom_worker_is_fully_configurable() {
        let w = WorkerConfig {
            worker_type: "cli-bridge".into(),
            preset: Some("custom".into()),
            command: Some("meucli".into()),
            args: vec!["ask".into(), "--q={prompt}".into(), "--m={model}".into()],
            model: Some("m1".into()),
            turbo_args: Some(vec!["--go".into()]),
            ..Default::default()
        };
        let inv = build_invocation(&w, "oi", Path::new("/w"), true, false).unwrap();
        assert_eq!(inv.args, ["ask", "--q=oi", "--m=m1", "--go"]);
        assert_eq!(inv.parser, "text");
    }

    #[test]
    fn parses_codex_stream() {
        let mut p = OutputParser::new("codex-jsonl");
        let ev = feed(&mut p, &[
            json!({"type":"thread.started","thread_id":"t"}),
            json!({"type":"item.started","item":{"id":"i0","type":"command_execution","command":"ls","status":"in_progress"}}),
            json!({"type":"item.completed","item":{"id":"i0","type":"command_execution","command":"ls","aggregated_output":"a.txt","exit_code":0,"status":"completed"}}),
            json!({"type":"error","message":"Reconnecting... 1/5"}),
            json!({"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"pong"}}),
            json!({"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":3}}),
        ]);
        assert_eq!(p.text, "pong");
        assert!(!p.failed, "a reconnect notice is not a failure");
        assert_eq!((p.prompt_tokens, p.completion_tokens), (10, 3));
        assert_eq!(ev.len(), 3);
        assert!(matches!(&ev[1], StreamEvent::ToolFinished{ok:true,output,..} if output=="a.txt"));

        let mut p = OutputParser::new("codex-jsonl");
        feed(&mut p, &[json!({"type":"turn.failed","error":{"message":"You've hit your usage limit"}})]);
        assert!(p.failed && is_rate_limit_text(p.error.as_deref().unwrap()));
    }

    #[test]
    fn parses_claude_partials_without_duplicating_text() {
        let mut p = OutputParser::new("claude-stream-json");
        let ev = feed(&mut p, &[
            json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"po"}},"parent_tool_use_id":null}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"ng"}},"parent_tool_use_id":null}),
            json!({"type":"assistant","message":{"id":"m","content":[{"type":"text","text":"pong"},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a.rs"}}]},"parent_tool_use_id":null}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"fn"}]}]}}),
            json!({"type":"result","is_error":false,"result":"pong","usage":{"input_tokens":2,"cache_read_input_tokens":8,"output_tokens":4}}),
        ]);
        assert_eq!(p.text, "pong");
        assert_eq!(p.prompt_tokens, 10);
        assert!(ev.contains(&StreamEvent::ToolStarted { id: "t1".into(), name: "Read".into(), detail: "a.rs".into() }));
    }

    #[test]
    fn parses_opencode_agy_gemini_and_text() {
        let mut p = OutputParser::new("opencode-json");
        feed(&mut p, &[
            json!({"type":"tool_use","part":{"callID":"c","tool":"bash","state":{"status":"completed","input":{"command":"ls"},"output":"ok"}}}),
            json!({"type":"text","part":{"id":"p","text":"pong"}}),
            json!({"type":"step_finish","part":{"tokens":{"input":5,"output":1}}}),
        ]);
        assert_eq!((p.text.as_str(), p.prompt_tokens), ("pong", 5));

        let mut p = OutputParser::new("agy-stream-json");
        feed(&mut p, &[
            json!({"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"pong"}}),
            json!({"event":"result","result":{"status":"SUCCESS","response":"pong","usage":{"input_tokens":7,"output_tokens":1}}}),
        ]);
        assert_eq!((p.text.as_str(), p.prompt_tokens), ("pong", 7));

        let mut p = OutputParser::new("gemini-stream-json");
        feed(&mut p, &[json!({"type":"message","role":"assistant","content":"pong","delta":true})]);
        assert_eq!(p.text, "pong");

        let mut p = OutputParser::new("text");
        p.feed("\u{1b}[31mpong\u{1b}[0m\r\n");
        assert_eq!(p.text, "pong\n");
    }

    #[cfg(windows)]
    #[test]
    fn unwraps_npm_shims_but_not_custom_scripts() {
        let dir = std::env::temp_dir().join(new_id("sweat_shim"));
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("node.exe"), "").unwrap();
        std::fs::write(dir.join("node_modules/cli.js"), "").unwrap();
        let shim = dir.join("x.cmd");
        std::fs::write(&shim, "@ECHO off\r\nSET dp0=%~dp0\r\nSET \"_prog=node\"\r\nendLocal & \"%_prog%\"  \"%dp0%\\node_modules\\cli.js\" %*\r\n").unwrap();
        let l = Launcher::new(&shim);
        assert!(l.program.ends_with("node.exe") && l.prefix[0].ends_with("cli.js"));
        std::fs::write(&shim, "@set FOO=1\r\n@node \"%~dp0node_modules\\cli.js\" %*\r\n").unwrap();
        assert!(Launcher::new(&shim).is_batch);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn shell_worker(script: &str) -> WorkerConfig {
        let (cmd, args) = if cfg!(windows) {
            ("powershell", vec!["-NoProfile", "-Command", script])
        } else {
            ("sh", vec!["-c", script])
        };
        WorkerConfig {
            worker_type: "cli-bridge".into(),
            preset: Some("custom".into()),
            command: Some(cmd.into()),
            args: args.into_iter().map(String::from).collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn runs_real_process_through_stdin() {
        let dir = std::env::temp_dir().join(new_id("sweat_run"));
        let ctx = RunCtx::detached(&crate::store::HarnessStore::open(dir.clone()).unwrap());
        let w = shell_worker(if cfg!(windows) { "$input | % { \"got $_\" }" } else { "sed 's/^/got /'" });
        let r = run_cli_worker(&ctx, "w", &w, &dir, "hello").await;
        assert!(r.succeeded, "{}", r.error_message);
        assert_eq!(r.output.trim(), "got hello");
        let bad = run_cli_worker(&ctx, "w", &shell_worker("echo 'usage limit reached'; exit 3"), &dir, "x").await;
        assert!(!bad.succeeded && bad.rate_limited);
        assert_eq!(bad.exit_code, 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancel_stops_a_running_cli_quickly() {
        let dir = std::env::temp_dir().join(new_id("sweat_run"));
        let ctx = RunCtx::detached(&crate::store::HarnessStore::open(dir.clone()).unwrap());
        let c = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            c.cancel();
        });
        let w = shell_worker(if cfg!(windows) { "Start-Sleep 30" } else { "sleep 30" });
        let t = Instant::now();
        let r = run_cli_worker(&ctx, "w", &w, &dir, "x").await;
        assert!(r.cancelled && !r.succeeded);
        assert!(t.elapsed() < Duration::from_secs(12));
        let _ = std::fs::remove_dir_all(dir);
    }
}
