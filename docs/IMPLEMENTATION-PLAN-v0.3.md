# Plano de Implementação — Sweat Harness v0.3.0 (100% Funcional e Personalizável)

Este plano corrige **todos os pontos engessados ou quebrados da v0.2.0** e cobre integralmente a Parte 2 do documento `Sweat — Arquitetura, Agent Hub e Meta-Harness`, colocando o usuário no controle total de **chaves, APIs, CLIs instalados, papéis (quem faz o quê), orquestração, failover e geração de imagens**.

---

## 1. Diagnóstico Real do que Falhou na v0.2.0

Auditoria direta no código e na máquina Windows local:

1. **Por que o Codex CLI (`codex.exe`) falhou mesmo estando instalado (`AppData\Local\Programs\OpenAI\Codex\bin\codex.exe`):**
   - **Loop/quebra de autenticação:** o `cli-bridge` injetava `OPENAI_BASE_URL=http://127.0.0.1:<porta>/v1` dentro do processo `codex.exe`, redirecionando o Codex de volta para o proxy local do Sweat em vez de usar a assinatura nativa do ChatGPT/Codex.
   - **Falta de `--skip-git-repo-check` e `stdin`:** fora de um repo Git (ex.: `~/.sweat/harness/workspace`), `codex exec` aborta imediatamente sem `--skip-git-repo-check`. Passar prompts longos como argumento quebra no Windows; `codex exec` aceita prompt via `stdin` (`-`) e streaming estruturado via `--json`.
   - **Resolução de CLIs no Windows:** CLIs instalados via npm (`.cmd` / `.bat`, como `agy.cmd`, `claude.cmd`, `opencode.cmd`) falham em `Command::new("nome")` sem resolver `PATHEXT` / `where.exe`.
   - **Ordem engessada:** a cadeia padrão tentava `claude-sub` primeiro antes de chegar no `codex-sub` e `hermes` instalados na máquina.
2. **Por que a geração de imagem (`sweat-mcp-image`) não funcionou:**
   - Exigia variáveis de ambiente do Windows (`GEMINI_API_KEY`, `OPENAI_API_KEY`, `FAL_KEY`) sem campo na UI para salvar/testar chaves nem editar `image_workers`.
   - Não suportava o endpoint atual `generateContent` do Gemini Image (`gemini-2.5-flash-image`) nem `gpt-image-1`, nem edição de URL/modelo/provedor na UI.
3. **Por que a experiência parecia engessada:**
   - Sem **Cofre de Chaves (Secrets)** na UI.
   - Sem **CRUD visual completo** para criar, editar, excluir, ativar/desativar e **testar** Workers, Routers e Image Workers.
   - Sem **editor visual de Roteamento, Cadeia de Auto-Failover e Papéis** (*quem faz tarefas mecânicas, quem coda, quem revisa, quem orquestra o Swarm, quais workers entram no Swarm*).
   - Sem **streaming ao vivo**, sem **botão Parar/Cancelar** e sem **cards interativos de aprovação de ferramenta** (`Permitir 1x / Sempre / Negar`).

---

## 2. Arquitetura 100% Personalizável — 5 Fases

```mermaid
flowchart LR
  UI["Sweat Harness Studio (3 painéis + Central de Config)"] --> Vault["Cofre Local (~/.sweat/harness/secrets.json)"]
  UI --> Routing["Roteador & Papéis (sweat.yaml editável)"]
  Routing --> CLI["CLI-Bridge Real (Codex JSONL, Hermes, Claude, OpenCode, Custom)"]
  Routing --> API["Routers & APIs (Smart Probing 0 tokens + OpenAI/Anthropic/Ollama)"]
  Routing --> Swarm["Universal Swarm (Orquestrador escolhido + git worktree)"]
  Routing --> Img["Ponte Multimodal (Gemini/Nano Banana, OpenAI, fal.ai, Custom)"]
  CLI --> SSE["Streaming Ao Vivo (SSE) + Stop + Aprovações + Shadow Rollback"]
  API --> SSE
```

### Fase 1 — Cofre Local de API Keys & Auto-Detecção Real de CLIs
- **Cofre seguro separado do projeto (`~/.sweat/harness/secrets.json`):**
  - Módulo `src/secrets.rs` (com fallback para `std::env::var`).
  - Chaves fora do Git do projeto, mascaradas na UI (`sk-...9a2f`), com ações **Salvar**, **Testar**, **Copiar nome** e **Remover**.
  - Endpoints: `GET /api/secrets`, `POST /api/secrets`, `DELETE /api/secrets`.
- **Scanner Real de CLIs Instalados (`GET /api/detect-clis`):**
  - Varre `PATH`, `PATHEXT` (`.exe`, `.cmd`, `.bat`) e diretórios padrão (`%LOCALAPPDATA%\Programs\OpenAI\Codex\bin`, `%LOCALAPPDATA%\hermes\bin`, `%APPDATA%\npm`, `~/.local/bin`).
  - Detecta `codex`, `hermes`, `claude`, `opencode`, `gemini`, `grok`, `zcode`, `ollama`, `agy` com caminho real, versão e botão **Ativar como Worker** em 1 clique.
  - Primeira inicialização monta `default_chain` apenas com CLIs efetivamente encontrados na máquina.

### Fase 2 — Motor `cli-bridge` Real com Streaming Ao Vivo
- **Execução Windows/POSIX (`src/cli_bridge.rs`):**
  - Resolve `.exe`, `.cmd`, `.bat` no Windows; envia prompt via **`stdin`**; flag `use_local_proxy: bool` (padrão `false` para `cli-bridge` para preservar assinatura nativa).
- **Presets reais e 100% editáveis:**
  - **Codex CLI (`codex`):** `codex exec --skip-git-repo-check --json -C {workdir}` (+ `-m {model}`, `--sandbox workspace-write` ou `--approve-for-me` no Turbo), com parser JSONL em tempo real via SSE.
  - **Hermes Agent (`hermes`):** `hermes -z {prompt} --in {workdir}` (+ `-m {model}`, `--provider`, `--yolo` no Turbo).
  - **Claude Code (`claude`):** `claude -p --output-format stream-json --verbose`.
  - **OpenCode (`opencode`):** `opencode run --format json`.
  - **CLI Customizado:** binário, argumentos, `stdin` vs `{prompt}`, env vars e parser configuráveis por worker.
- **Testar Worker (`POST /api/workers/test`) & Parar (`POST /api/run/cancel`).**

### Fase 3 — Central de Controle Total (Routers, Workers, Failover & Papéis)
- **Routers & Chaves (CRUD + Smart Probing 0 tokens):** OpenRouter, OpenAI, Anthropic, DeepSeek, Groq, Ollama local ou qualquer Base URL + API Key do Cofre, com seletor pesquisável de modelos + input manual.
- **Workers (CRUD completo + Testar):** criar, editar, duplicar, ativar/desativar, excluir qualquer worker (`cli-bridge`, `api`, `local`), escolher modelo, `role`, `context_window`, `use_local_proxy` e sandbox.
- **Roteamento & Papéis ("Quem faz o quê"):**
  - Reordenar `routing.default_chain` (↑ / ↓ / + / ✕), `include_git_diff`, `max_retries`.
  - Atribuir explicitamente worker por função: **Código**, **Arquitetura/Debug**, **Mecânico (Ollama/rápido)**, **Revisor de Diff**, **Orquestrador do Swarm**, **Pool de Workers do Swarm** e isolamento (`git-worktree` | `subdir`).
  - Persistência imediata no `sweat.yaml` (`POST /api/config/routing`, `POST /api/config/swarm`, `POST/DELETE /api/config/worker`, `DELETE /api/config/router`).

### Fase 4 — Ponte Multimodal de Imagem Real (`sweat-mcp-image`)
- **CRUD visual de `image_workers`** + escolha do provedor padrão:
  - **Gemini Image:** `gemini-2.5-flash-image` (`generateContent` / Nano Banana) e `imagen-3.0-generate-002` / `imagen-4.0-generate-001` (`:predict`).
  - **OpenAI Images:** `gpt-image-1` e `dall-e-3` (com `base_url` customizável).
  - **fal.ai Flux:** `fal-ai/flux/schnell`, `fal-ai/flux/dev`, `fal-ai/flux-pro`.
  - **Custom CLI / Local** (ComfyUI / Stable Diffusion / script próprio).
- Vínculo direto com o Cofre de Chaves na tela de imagem, preview inline no chat (`/image ...`) e na galeria, e configuração em 1 clique para injetar `sweat-mcp-image` no Codex/Claude/OpenCode.

### Fase 5 — Streaming SSE no Chat, Aprovações Interativas, Folder Picker & Sweat Hub
- `/api/run` assíncrono com streaming SSE (`run.delta`, `run.tool.started`, `run.tool.finished`, `run.failover`, `run.approval_required`, `run.completed`) + botão **Parar (■)**.
- Card inline de permissão no modo `Ask` (**Permitir 1x / Permitir sempre / Negar**).
- Instruction Forge (`/harness`) com geração real pelo worker escolhido + consulta ao `sweat-registry` local + edição antes de salvar em `~/.sweat/profiles/`.
- Seletor nativo de pasta do sistema operacional + painel de skills/instruções/MCPs ativos do **Sweat Hub** (`~/.sweat/`).

---

## 3. Checklist de Validação Obrigatória (v0.3.0)
1. Prompt real executado no `codex.exe` da máquina via `sweat-harness` (sem proxy loop, `--skip-git-repo-check --json`, streaming real).
2. Teste real com `hermes.exe` + `GET /api/detect-clis`.
3. CRUD completo do Cofre (`secrets.json`), Routers, Workers, Image Workers e reordenação de `routing.default_chain` persistindo em `sweat.yaml`.
4. Teste real de geração de imagem (Gemini `generateContent` + `:predict`, OpenAI, fal.ai) + `sweat-harness mcp-image` JSON-RPC 2.0.
5. `cargo test` + `src-tauri/src/lib.rs` + verificação JS/DOM + build multiplataforma `v0.3.0` com Sigstore.
