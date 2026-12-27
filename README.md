<p align="center">
  <img src="ui/assets/logo.svg" alt="Sweat Harness Logo" width="84" />
</p>

<h1 align="center">Sweat Harness</h1>
<p align="center"><strong>Written in Blood and Sweat</strong> — Standalone Meta-Harness &amp; Universal Agent Orchestrator</p>

Sweat Harness is a standalone, local-first, zero-server **Meta-Harness** engineered to orchestrate hybrid AI coding workers (existing CLI subscriptions, OpenAI/Anthropic-compatible API routers, and local Ollama models) under one unified runtime, proxy, and dark-mode Telemetry X-Ray Studio.

It operates as an **independent program** alongside [Sweat Hub](https://github.com/shorastes/sweat), seamlessly sharing `sweat.yaml`, `~/.sweat/global.yaml`, `~/.sweat/packages/`, and `~/.sweat/profiles/`.

## Key Capabilities

- **Hybrid Workers (No Double Billing):** Execute native `api` / `local` (Ollama) tool-calling loops alongside headless `cli-bridge` workers (`claude`, `codex`, `opencode`, `antigravity`, `hermes`, `grok`, `gemini`, `zcode`).
- **Zero-Cost Smart Probing:** Auto-discovers models via `GET /v1/models`, `/models`, `/api/v1/models`, and `/api/tags` without consuming inference tokens, plus manual model override.
- **Universal Swarm (`git worktree` Isolation):** User-chosen Orchestrator splits tasks across parallel workers in isolated `git worktree` lanes with diff review, Auto-Failover, and safe `--merge`.
- **Auto-Failover with `git diff` Handoff:** Detects HTTP `429`/`402`/`529` and CLI quota exhaustion, preserves partial output, attaches workspace `git diff`, and hands off seamlessly along `routing.default_chain`.
- **Local `/v1` Model Proxy & Hybrid Smart Routing:** Exposes `/v1/chat/completions` (OpenAI) and `/v1/messages` (Anthropic) with SSE streaming, dynamic Sweat Hub skill/instruction injection, and automatic routing of mechanical tasks to local Ollama.
- **Shadow-Git Snapshots & 1-Click Rollback:** Captures content-addressed shadow git trees before tools mutate files (never touching your `.git` history) with safety guards against `/`, `$HOME`, and data directories.
- **Composable Permission Policy (`Deny > Ask > Allow`):** Layered `Override` + `Fallback` saved approvals with cross-platform case-insensitive path wildcards.
- **Context Usage X-Ray & Auto-Compaction:** Per-bucket token breakdown (`System`, `Instructions`, `Skills`, `Tools`, `Conversation`) with `15% / 16k` reserve and progressive transcript compaction.
- **Instruction Forge (`/harness`) & Multimodal Bridge (`sweat-mcp-image`):** Built-in MIT-credited OpenCode-inspired system prompt templates, custom profile generator saved to `~/.sweat/profiles/`, `sweat-registry` export, and `generate_image` MCP bridge (Gemini Imagen, OpenAI DALL-E, fal.ai Flux).
- **Agent-Friendly CLI:** `--json`, `--yes`, `--no-tty`, and standardized exit codes (`0` success, `1` error, `2` rate limit exhausted).

## Quick Start

```bash
# Build from source (100% pure Rust, zero C compiler required)
cargo build --release

# Initialize a starter sweat.yaml
./target/release/sweat-harness init

# Probe configured routers at zero token cost
./target/release/sweat-harness probe --json

# Launch Sweat Harness Studio UI + Local /v1 Proxy + Live SSE
./target/release/sweat-harness ui --port 3444
```

## License & Attribution

MIT License — see [LICENSE](LICENSE).
Architectural analysis & clean-room specification documented in [docs/OPENCODE-RE-SPEC.md](docs/OPENCODE-RE-SPEC.md), crediting OpenCode (`anomalyco/opencode`, MIT License).
