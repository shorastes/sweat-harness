# Relatório de Engenharia Reversa e Especificação Compatível — OpenCode v2.6.7 → Sweat Harness

Este documento segue o padrão do **Pack de Engenharia Reversa** (`LEIA-ME.md`, `MODELO-RELATORIO.md`, `re-triagem-local`, `re-biblioteca-estatica` e `re-especificacao-compativel`). Nenhuma amostra binária foi executada; nenhuma credencial ou diretório privado foi lido; todas as observações vêm de inspeção estática somente leitura do código-fonte MIT disponibilizado localmente pelo usuário.

---

## 1. Triagem Local (`re-triagem-local`)

- **Objetivo e autorização:** Analisar estaticamente o código-fonte open source do OpenCode (`opencode-dev`, licença MIT) fornecido pelo usuário para extrair padrões arquiteturais de harness de agentes e redigir uma especificação comportamental compatível (clean-room) para o **Sweat Harness** standalone.
- **Arquivos analisados e procedência:**
  - `Sweat/opencode-dev.zip` e cópia extraída em `Sweat/opencode-dev/` (repositório `https://github.com/anomalyco/opencode`, versão `2.6.7`, licença MIT).
  - Arquivos lidos diretamente:
    - `opencode-dev/LICENSE`
    - `opencode-dev/package.json`
    - `opencode-dev/AGENTS.md`
    - `opencode-dev/packages/core/src/session/runner/prompt/system.txt`
    - `opencode-dev/packages/core/src/plugin/system-prompt/anthropic.txt`
    - `opencode-dev/packages/core/src/permission/policy.ts`
    - `opencode-dev/packages/core/src/worktree/git.ts`
    - `opencode-dev/packages/core/src/snapshot.ts`
    - `opencode-dev/packages/core/src/session/inbox.ts`
    - `opencode-dev/packages/core/src/session/runner/index.ts`
    - `opencode-dev/packages/core/src/session/runner/step.ts`
    - `opencode-dev/packages/core/src/session/runner/retry.ts`
    - `opencode-dev/packages/core/src/session/context-usage.ts`
    - `opencode-dev/packages/core/src/session/compaction.ts`
    - `opencode-dev/packages/core/src/mcp/index.ts`
    - `opencode-dev/packages/core/src/tool/plugin/edit.ts`
    - `opencode-dev/packages/core/src/tool/plugin/shell.ts`
    - `opencode-dev/packages/core/src/tool/plugin/subagent.ts`
    - `opencode-dev/packages/core/src/tool/plugin/image-generate.ts`
    - `opencode-dev/packages/ai-rs/Cargo.toml`
    - `opencode-dev/packages/desktop/ARCHITECTURE.md`
- **Versão, tamanho e SHA-256 (medidos com `inventario.py` e `Get-FileHash`):**

| Artefato | Tamanho (bytes) | SHA-256 | Formato provável (`inventario.py`) |
|---|---:|---|---|
| `opencode-dev.zip` | 135.924.272 | `83298b2fc2b300a083fb05b1ca46da4cfb1109bb553ec53a4d7efcbe812a7a31` | ZIP ou formato derivado (`PK\x03\x04`) |
| `opencode-dev/package.json` | 6.969 | `b8c4ef74fb242b7f9db8f45fd4c1b7bc512161d55b34b5a2e5a5c400e667bb14` | UTF-8 JSON (texto) |
| `opencode-dev/LICENSE` | 1.065 | `625f0f619133f89bbbb2abe37369613dfa1885eba1e50d02170deb62bb42cb6b` | UTF-8 texto (MIT License) |
| `opencode-dev/packages/core/src/session/runner/prompt/system.txt` | 1.093 | `c81a8ee5b7da92f8837a885e7af3b713bc59f2c5ee2bfd5d3ccf39bea94b5da4` | UTF-8 texto (template de prompt) |

- **Ferramentas usadas e cobertura:**
  - `inventario.py` (Pack de Engenharia Reversa, via Python 3 em WSL2 Ubuntu): **rodou com evidência** (tabela acima).
  - `Get-FileHash` (PowerShell 5.1): **rodou com evidência** (confirmou hashes idênticos para `package.json` e `LICENSE`).
  - Leitura estática de código-fonte (`read_file`, `Get-ChildItem`): **rodou com evidência** (mapeou 26 pacotes em `packages/`, 49 subdiretórios em `packages/core/src/`, 3 crates em `ai-rs`, 17 crates em `cli-rs`, arquitetura de 4 camadas em `packages/desktop`).
  - `Sigcheck`, `ILSpy`, `Ghidra`, `Kaitai Struct`, `Process Monitor`, `glTF Validator`, `Zword`: **não aplicáveis** — o alvo analisado é código-fonte aberto em texto plano (TypeScript/Rust/Markdown/JSON), não executável PE/ELF/DLL .NET, formato binário desconhecido ou modelo GLB.

---

## 2. Mapa Estático de Componentes (`re-biblioteca-estatica`)

### Observações diretas (Evidência)
1. **Topologia do monorepo (`package.json`, `AGENTS.md`):**
   - Versão `2.6.7`, licença MIT (`Copyright (c) 2025 opencode`).
   - Dependências unidirecionais: `schema` → `core` & `protocol` → `server`; `client` depende apenas de `schema` & `protocol`; `packages/ai` (TS) espelhado em `packages/ai-rs` (Rust, `reqwest` + `rustls` + `tokio`, `unsafe_code = "deny"`).
   - `packages/desktop` é um workspace Rust autocontido com camadas desacopladas (`plugins/` → `features/` → `crates/` → `apps/`).
2. **Núcleo de Sessão Durável (`session/inbox.ts`, `session/runner/{index,step,retry}.ts`):**
   - Admissão de prompts separada da execução (`session_inbox` durável vs `SessionRunner.drain`).
   - Semântica explícita de entrega: `steer` (limites de passo no meio do turno) vs `input` (fronteira ociosa) vs `control`.
   - Cada passo (`SessionStep.attempt`) é uma chamada de streaming explícita (`llm.stream`) sobre histórico recarregado; captura snapshot antes de ferramentas locais rodarem; suporta cancelamento cooperativo e truncamento automático de saídas de ferramentas (`ToolOutput.truncate`).
   - Política de retry encapsulada com hook observável (`SessionRunnerRetry.policy` + `RetryScheduled`).
3. **Motor de Snapshot e Rollback (`snapshot.ts`):**
   - Usa um repositório Git sombra separado (em `<data>/snapshot/<project>/<hash>`) para capturar árvores endereçadas por conteúdo sem poluir o `.git` do projeto.
   - Guarda de segurança explícita: desativa snapshots automaticamente se o diretório alvo for a raiz do sistema de arquivos, `$HOME`, ou contiver a própria pasta de dados da aplicação.
4. **Política Componível de Permissões (`permission/policy.ts`):**
   - Reticulado de efeitos com precedência estrita: `deny > ask > allow`.
   - Composição em dois operadores: `override` (camadas last-match-wins: defaults → agente → sessão) e `fallback` (aprovações salvas "Allow always" que resolvem `ask`, mas nunca sobrescrevem `deny` nem `allow`).
   - Correspondência por wildcard com sensibilidade a maiúsculas/minúsculas consciente de plataforma (case-insensitive para caminhos Windows/macOS).
   - Ações explícitas que exigem regra nominal e não são liberadas por wildcard global.
5. **Ferramentas Principais (`tool/plugin/{edit,shell,subagent,image-generate}.ts`):**
   - `edit`: normaliza aspas tipográficas/traços e preserva finais de linha CRLF/LF/mistos por alinhamento de linhas LCS (`withRegionEndings`), evitando corromper arquivos no Windows.
   - `shell`: timeout padrão de foreground (2 min, teto 10 min) com transição para background, saída combinada stdout+stderr, truncamento com salvamento completo em `fullOutputPath`.
   - `subagent`: sessões filhas assíncronas em background, limite configurável de profundidade (`SubagentDepth`), notificação `<background-result kind="subagent">`.
   - `image-generate`: resolução de modelo de mídia, permissão de download de referências, execução em background e salvamento com extensão validada no workspace.
6. **Telemetria de Contexto e Compactação (`session/context-usage.ts`, `session/compaction.ts`):**
   - Atribuição de tokens por categoria/fonte (system prompt, instruções, skills, ferramentas, arquivos, mensagens, mídia).
   - Compactação automática reservando `RESERVE_SHARE = 0.15` (mínimo `RESERVE_MIN = 16_000` tokens), encolhimento progressivo em caso de overflow (`SHRINK_STEPS = [0.85, 0.7, 0.5, 0.35]`), degradação gradual do histórico (`OUTPUTS_CLIPPED → OUTPUTS_REMOVED → USER_ONLY → OMITTED`) e template estruturado de resumo.
7. **Worktrees e MCP (`worktree/git.ts`, `mcp/index.ts`):**
   - Estratégia Git worktree (`create`, `remove`, `list`) com caminhos canônicos.
   - Ciclo de vida explícito de conexões MCP com janela de graça de inicialização (`STARTUP_GRACE_MS = 2_000`) e marcação de ferramentas por servidor.

### Hipóteses e alternativas
- **Hipótese:** O OpenCode usa Effect 4.1 + Drizzle/SQLite para modelar concorrência estruturada no servidor TS, enquanto já migra HTTP/AI e Desktop para Rust (`ai-rs`, `cli-rs`, `desktop`) por previsibilidade de performance e memória.
- **Alternativa adotada pelo Sweat Harness:** Construir o **Sweat Harness** como um programa independente 100% Rust puro (zero dependências C, compilação nativa Windows/Linux/macOS + UI dark mode dedicada), interoperando via arquivos compartilhados (`sweat.yaml`, `~/.sweat/global.yaml`, `~/.sweat/profiles/`, `~/.sweat/packages/`) com o **Sweat Hub**.

### O que não foi checado
- Não executamos `bun test`, `cargo test` ou os binários do `opencode-dev` (análise estritamente estática).
- Não lemos os 183 arquivos em `packages/core/src/plugin/` nem os migrations individuais em `packages/core/src/database/`.

---

## 3. Especificação Compatível do Sweat Harness (`re-especificacao-compativel`)

O **Sweat Harness** implementa os contratos comportamentais abaixo em clean-room (com atribuição MIT ao OpenCode onde os templates de system prompt foram inspirados) somados a todos os requisitos exclusivos da Parte 2 do documento de arquitetura do Sweat:

1. **Sessão Durável & Runner (`src/session.rs`, `src/store.rs`):**
   - Entradas: prompt do usuário, modo de entrega (`input` | `steer`), worker/chain opcional, perfil opcional.
   - Persistência: log WAL/JSONL durável em `~/.sweat/harness/sessions/<id>.json` + inbox pendente.
   - Saídas: passos numerados, chamadas de ferramentas estruturadas, uso de tokens, snapshot pré/pós-passo e resumo de failover.
2. **Política de Permissões (`src/permission.rs`):**
   - Reticulado `Deny > Ask > Allow`, camadas `Override` e `Fallback` (aprovações persistidas), matching wildcard case-insensitive em caminhos Windows/macOS, suporte a `--yes` / `--no-tty` (modo agent-friendly).
3. **Snapshot & Rollback Sombra (`src/snapshot.rs`):**
   - Captura árvore Git sombra em `~/.sweat/harness/snapshots/<project-hash>/` sem alterar `.git` do usuário; bloqueia `/`, `$HOME` e diretório de dados do Sweat; oferece `diff` e `rollback` instantâneo por snapshot.
4. **Ferramentas Built-in (`src/tools/`):**
   - `read`, `edit` (alinhamento LCS preservando CRLF/LF + normalização tipográfica), `write`, `glob`, `grep`, `shell` (timeout, truncamento com `full_output_path`, stdout+stderr combinados), `git_diff`, `snapshot_rollback`, `generate_image`, `list_skills`.
5. **Workers Híbridos + Smart Probing + Auto-Failover (`src/providers.rs`):**
   - `api` / `local` (OpenAI-compat, Anthropic, Ollama `http://localhost:11434/v1`) e `cli-bridge` headless (`claude`, `codex`, `opencode`, `antigravity`, `hermes`, `grok`, `gemini`, `zcode`).
   - Probing custo zero: `GET /v1/models`, `/models`, `/api/v1/models`, `/api/tags` + fallback manual.
   - Auto-Failover em HTTP `429`/`402`/`529` ou sinais de cota/rate-limit no CLI: salva saída parcial, captura `git diff`, constrói prompt de handoff e transfere ao próximo worker da `routing.default_chain`; exit code `2` quando toda a cadeia esgota cota.
6. **Swarm Universal (`src/swarm.rs`):**
   - Orquestrador configurável quebra demanda em subtarefas; workers executam em paralelo em `git worktree` isolados (ou subdiretórios estritos); coleta diffs, executa Auto-Failover por worker e suporta merge seguro.
7. **Proxy Local `/v1`, Roteamento Híbrido & Contexto Dinâmico (`src/proxy.rs`, `src/context.rs`):**
   - `POST /v1/chat/completions` e `POST /v1/messages` com tradução OpenAI ↔ Anthropic e SSE streaming real (`stream: true`).
   - Roteamento híbrido: tarefas mecânicas → worker local (Ollama); tarefas arquiteturais → cadeia principal.
   - Contexto dinâmico: lê `sweat.yaml`, `~/.sweat/global.yaml`, `~/.sweat/packages/` e `~/.sweat/profiles/` filtrando somente itens relevantes ao prompt; calcula Raio-X por bucket e compacta ao cruzar `85%` da janela (mínimo 16k livres).
8. **Instruction Forge (`/harness`) & Ponte Multimodal (`src/forge.rs`, `src/image_bridge.rs`):**
   - Templates nativos (com crédito MIT ao OpenCode) + gerador de perfis (Backend, Frontend, DevOps, SQL/Dados, Game Dev, Segurança ou prompt livre) salvo em `~/.sweat/profiles/` com exportação para PR no `sweat-registry`.
   - `sweat-mcp-image` (servidor MCP stdio + ferramenta `generate_image(prompt, aspect_ratio, output_path)`) roteado via `image_workers` (Gemini Imagen, OpenAI DALL-E/GPT-Image, fal.ai Flux, `cli-bridge`) com preview na UI.
9. **Telemetria, Raio-X & UI Dedicada (`src/server.rs`, `ui/`):**
   - Interface independente "Sweat Harness" em dark mode minimalista (`#0A0A0B`, `#141416`, `#27272A`, `#F4F4F5`, `#A1A1AA`, `#DC2626`/`#E11D48`, `logo.svg`) com SSE em tempo real e CLI agent-friendly (`--json`, `--yes`, `--no-tty`, exit codes `0`/`1`/`2`).
