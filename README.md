<p align="center">
  <img src="ui/assets/logo.svg" alt="Sweat Harness Logo" width="84" />
</p>

<h1 align="center">Sweat Harness</h1>
<p align="center"><strong>Written in Blood and Sweat</strong> — Standalone Meta-Harness &amp; Universal Agent Orchestrator</p>

Sweat Harness is a standalone, local-first, zero-server **Meta-Harness** engineered to orchestrate hybrid AI coding workers (existing CLI subscriptions, OpenAI/Anthropic-compatible API routers, and local Ollama models) under one unified runtime, proxy, and dark-mode Telemetry X-Ray Studio.

It operates as an **independent program** alongside [Sweat Hub](https://github.com/shorastes/sweat), seamlessly sharing `sweat.yaml`, `~/.sweat/global.yaml`, `~/.sweat/packages/`, and `~/.sweat/profiles/`.

## Preview

<p align="center">
  <img src="docs/screenshots/harness-workspace.png" alt="Sweat Harness Studio — 3-pane workspace with Auto-Failover timeline and Shadow Snapshots" width="100%" />
</p>
<p align="center">
  <em>3-pane Telemetry X-Ray Studio with multi-project sessions, Auto-Failover timeline (<code>codex-sub → claude-sub</code>), and Shadow-Git rollback.</em>
</p>

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/screenshots/harness-setup.png" alt="Guided 5-step Setup Wizard" width="100%" /><br />
      <sub><strong>Guided Onboarding Wizard</strong> — detect installed CLIs &amp; local LLMs, order failover chains, and pick Ask/Turbo &amp; Instruction Forge profiles.</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/screenshots/harness-hub.png" alt="Live Sweat Hub integration tab inside Sweat Harness" width="100%" /><br />
      <sub><strong>Live Sweat Hub Integration</strong> — toggle synced skills, instructions, and MCP servers and inspect <code>SKILL.md</code> content inline.</sub>
    </td>
  </tr>
</table>

## Key Capabilities

- **Hybrid Workers (No Double Billing):** Execute native `api` / `local` (Ollama) tool-calling loops alongside headless `cli-bridge` workers (`codex`, `hermes`, `claude`, `opencode`, `agy`, `gemini`, `grok`, `zcode`, or any program of your own). CLIs keep their own login: nothing is redirected to the local proxy unless you turn on `use_local_proxy`.
- **Installed CLI Detection:** Finds the agent CLIs on this machine (`PATH`, `PATHEXT` and the usual install folders) and builds the first `default_chain` only from what is really there.
- **Local Key Vault (optional password):** API keys live in `~/.sweat/harness/secrets.json`, outside the project and masked in the UI; environment variables are the fallback. You can set a vault password in *Settings > Keys* (or `sweat-harness secrets protect`): values are then sealed with **AES-256-GCM** under a key derived from the password (PBKDF2-HMAC-SHA256, 600k iterations, random salt) and only decrypt after you unlock in that session. A single value can also use `{secret:NAME}`. Without a password the file is plain JSON protected only by your OS account permissions. **There is no recovery if you forget the password.**
- **Projects (Codex-style):** Every folder opened or chatted in becomes a project in the sidebar; the conversation list shows only the chats of the open project, and conversations remember their folder.
- **Studio Control Center:** Create, edit, test, reorder and remove workers, routers, image providers, roles, failover, Swarm and permissions. Changes are saved to `sweat.yaml` right away (a `.bak` is kept; YAML comments are not preserved).
- **Live Runs:** Streaming output, tool activity, a Stop button that ends the whole CLI process tree, and inline approval cards (*allow once / always / deny*).
- **Zero-Cost Smart Probing:** Auto-discovers models via `GET /v1/models`, `/models`, `/api/v1/models`, and `/api/tags` without consuming inference tokens, plus manual model override.
- **Universal Swarm (`git worktree` Isolation):** User-chosen Orchestrator splits tasks across parallel workers in isolated `git worktree` lanes with diff review, Auto-Failover, and safe `--merge`. Rejected lanes are never merged unless you accept them one by one. In the launcher you can also force **one model for every lane** and pick the **number of processes** (1–64): above a few, the UI warns that it can freeze the machine and burn tokens.
- **Auto-Failover with `git diff` Handoff:** Detects HTTP `429`/`402`/`529` and CLI quota exhaustion, preserves partial output, attaches workspace `git diff`, and hands off seamlessly along `routing.default_chain`.
- **Local `/v1` Model Proxy & Hybrid Smart Routing:** Exposes `/v1/chat/completions` (OpenAI) and `/v1/messages` (Anthropic) with SSE streaming, dynamic Sweat Hub skill/instruction injection, and automatic routing of mechanical tasks to local Ollama.
- **Shadow-Git Snapshots & 1-Click Rollback:** Captures content-addressed shadow git trees before tools mutate files (never touching your `.git` history) with safety guards against `/`, `$HOME`, and data directories.
- **Composable Permission Policy (`Deny > Ask > Allow`):** Layered `Override` + `Fallback` saved approvals with cross-platform case-insensitive path wildcards. Image generation by an agent (`generate_image` tool, `sweat-image` MCP or an agent image provider) also asks the user — **Permitir 1x / Permitir sempre / Negar** — and the rule saved by "Permitir sempre" skips later prompts for that provider.
- **Context Usage X-Ray & Auto-Compaction:** Per-bucket token breakdown (`System`, `Instructions`, `Skills`, `Tools`, `Conversation`) with `15% / 16k` reserve and progressive transcript compaction.
- **Instruction Forge (`/harness`) & Multimodal Bridge (`sweat-mcp-image`):** Built-in MIT-credited OpenCode-inspired system prompt templates, profiles drafted by the worker you choose and edited before being saved to `~/.sweat/profiles/`, `sweat-registry` search, and a `generate_image` MCP bridge (Gemini `generateContent` and Imagen `:predict`, OpenAI Images, fal.ai Flux, ComfyUI or your own script) with one-click install into Codex, Claude Code and OpenCode.
- **Agent-Friendly CLI:** `--json`, `--yes`, `--no-tty`, and standardized exit codes (`0` success, `1` error, `2` rate limit exhausted).
- **Built-in Self-Update:** Checks `shorastes/sweat-harness` GitHub Releases for this OS/arch, verifies the asset against `SHA256SUMS.txt`, and replaces the running binary plus `ui/` from the Settings → System tab (or `GET /api/update/check` and `POST /api/update/apply`). Restart the app to switch versions.

## Quick Start

```bash
# Build from source (100% pure Rust, zero C compiler required)
cargo build --release

# See which agent CLIs are installed
./target/release/sweat-harness detect

# Save an API key in the local vault (reads the value from stdin)
./target/release/sweat-harness secrets set GEMINI_API_KEY

# Initialize a starter sweat.yaml
./target/release/sweat-harness init

# Probe configured routers at zero token cost
./target/release/sweat-harness probe --json

# Launch Sweat Harness Studio UI + Local /v1 Proxy + Live SSE
./target/release/sweat-harness ui --port 3444
```

On Windows, `scripts/build-win.ps1 -Release` builds without a C toolchain and `Open-Sweat-Harness.bat` opens the Studio.

In **Ask** mode, a CLI that approves its own tools (such as Hermes with `-z`) needs your approval before it starts, because the Harness cannot intercept each of its actions.

## License & Attribution

MIT License — see [LICENSE](LICENSE).
Architectural analysis & clean-room specification documented in [docs/OPENCODE-RE-SPEC.md](docs/OPENCODE-RE-SPEC.md), crediting OpenCode (`anomalyco/opencode`, MIT License).
