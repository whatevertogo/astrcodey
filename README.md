# AstrCode

**English | [中文](README_CN.md)**

**Your local-first Personal Agent — with native coding superpowers.**  
*Built in Rust with persistent multi-user memory, Telegram & QQ chat bridges, extensible S5R plugins, and full coding-agent workflows.*

| Interface | Preview |
|---|---|
| **CLI (TUI)** | <img width="1210" height="924" alt="astrcode TUI screenshot" src="https://github.com/user-attachments/assets/55259723-9bd7-4a1a-a74e-1e799ece2eed" /> |
| **Web / Desktop** | <img width="1197" height="805" alt="AstrCode Web and Desktop screenshot" src="https://github.com/user-attachments/assets/5ee17441-e478-476e-b8f5-f426e1ff1867" /> |

AstrCode is a Rust-native personal agent platform built on a single event-sourced kernel, paired with a full-screen terminal TUI, a React 19 + TypeScript web UI, a Tauri v2 desktop app, and an out-of-process extension SDK for Rust and Python. It brings together long-term personal memory, multi-platform IM channels, web research, reusable skills, and MCP integrations — while delivering full local coding, LSP navigation, and sub-agent orchestration as pure-SDK extensions.

**Highlights:**
- **Persistent multi-user memory (`astrcode.memory`)** — single-file SQLite (`memory.db`) authority covering `Soul`, `Profile` (with safety-domain isolation and versioned rollback), `Semantic` slots, `Episodic` timelines with Index-to-Raw transcript pointers, `Reflective` lessons, and `Memo` commitments; 4-signal hybrid recall (BM25 + CJK2 + API / local `potion-i8` embeddings + 2-hop bi-temporal graph PPR), reusable `memory.*@1` plugin services, and a 6-tab Workbench console.
- **Reachable anywhere (`astrcode-channels` & unified surfaces)** — chat from Telegram, QQ (OneBot v11), or QQ Official Bot with UMO session routing and DM/group memory isolation, sharing the same transport-agnostic runtime as the full-screen terminal TUI (`ratatui`), headless `exec`, HTTP/SSE server (`Axum`), Web UI, Tauri desktop app, and ACP v1 (stdio + WebSocket `/api/acp`).
- **Pure-SDK extension architecture** — 13 first-party extensions built strictly on `astrcode-extension-sdk` (memory, channels, future tasks, web tools, skills, MCP, sub-agents, goals, coding, LSP, Plan/Code modes, ask-user, todo), plus sandboxed Workbench Webviews and S5R 3.0 stdio subprocess extensions in Rust or zero-dependency Python (`sdks/python`).
- **Event-sourced runtime & materialized timeline** — append-only JSONL v3 event log, zero-copy `SessionReadModel` snapshots, externalized zstd cold blobs, and rebuildable SQLite WAL + FTS5 session index and conversation timeline.
- **Multi-provider LLM & three-tier compaction** — Anthropic Messages, OpenAI Chat Completions, and OpenAI Responses APIs with UTF-8 chunk-safe SSE decoding, strict tool schemas, prompt-cache breakpoints, zero-LLM micro-compaction, cache-sharing incremental summarization, and reactive `PromptTooLong` recovery.

## Table of Contents

- [Personal Agent Capabilities](#personal-agent-capabilities)
- [Quick Start](#quick-start)
- [Configuration](#configuration)
- [Built-in Extensions](#built-in-extensions)
- [Architecture](#architecture)
- [Workspace & Crates](#workspace--crates)
- [Core Design](#core-design)
- [Running Modes & TUI Reference](#running-modes--tui-reference)
- [Further Reading](#further-reading)
- [Distribution](#distribution)
- [Acknowledgments](#acknowledgments)
- [License](#license)

## Personal Agent Capabilities

### Persona, Long-Term Memory & Continuity (`astrcode.memory`)
- **Six first-class memory layers** — `Soul` (assistant persona, tone, and boundaries), `Profile` (structured user profile with safety-domain isolation and versioned snapshot rollback), `Semantic` (conflict-free canonical dot-slot facts), `Episodic` (timestamped experiences linked to original turns via Index-to-Raw pointers), `Reflective` (behavioral lessons), and `Memo` (cross-session reminders and commitments), plus optional `~/.astrcode/IDENTITY.md` system identity overrides.
- **Multi-user namespace isolation** — separates `owner` (shared across CLI, Web, Desktop, and private DMs), `person:<id>`, `group:<umo>` (isolated and marked untrusted so group chats never leak or pollute private memory), `project:<key>`, and `custom:<ext>:<name>`.
- **Real-time 4-signal hybrid recall** — single-file SQLite (`memory.db`) backed by in-memory indexes combining code-aware BM25, compact `u32` CJK2 bigrams, dual-route embeddings (OpenAI-compatible / Ollama API or pure-Rust local `potion-multilingual-128M` int8, with seamless zero-vector fallback), and 2-hop bi-temporal entity graph PPR. Six anti-over-personalization gates keep automatic injection restrained, while `memory_search` and `memory_trace_raw` provide explicit lookup and raw-transcript verification.
- **Reusable memory infrastructure & Workbench console** — exposes versioned `memory.*@1` plugin services so downstream Rust/Python extensions (group memory, companions, schedulers) share one authoritative store, alongside a 6-tab self-hosted Workbench UI (Overview, Records, Profile/Soul/Memo, 4-Signal Recall Debugger, Models & Embeddings, Governance & Export).

### Multi-Platform Chat Bridges (`astrcode-channels`)
- **Three IM adapters out of the box** — **Telegram Bot** (long polling, optional streaming & typing indicators), **QQ OneBot v11** (NapCat / Lagrange / LLOneBot via reverse or forward WebSocket), and **QQ Official Bot** (Ed25519-verified HTTP Webhook or WebSocket Gateway covering C2C DMs, groups, and guilds).
- **Safe routing & session lifecycle** — fail-closed allowlists (`allowedChatIds` / `allowedUserIds` / `allowedGroupIds` / `allowedOrigins`), `@mention` and wake-prefix gating in groups, Markdown fence-aware reply chunking, per-origin sequential / cross-origin concurrent execution, and built-in chat commands (`/help`, `/sid`, `/new`, `/status`, `/fork`).
- **Memory-aware & operable** — automatically invokes `memory.session.bind@1` when `astrcode.memory` is active (binding private DMs to `owner` and group chats to `group:<umo>`), and ships a Workbench UI for live channel diagnostics, session bindings, unauthorized-origin inspection, and draft credential tests.

### Skills, Research, MCP & Coding Superpowers
- **Everyday assistant tools** — schedule recurring cron or one-time agent jobs with `future_task` and a PrimaryNav Workbench panel (`astrcode-future-tasks`), teach repeatable workflows with `SKILL.md` (`astrcode-skill`), connect external tools and data sources through pooled `stdio` / `http` MCP servers (`astrcode-mcp` with `tool_search_tool` deferred schema loading), browse and research with SSRF-protected `web-search` and `fetch-url` (`astrcode-web-tools`), and delegate multi-step work to isolated sub-agents (`astrcode-agent-tools`).
- **Native coding workflow when you need it** — full workspace file editing, patching, session-persistent shell (`astrcode-coding`), stdio LSP code intelligence (`astrcode-lsp`), read-only `Plan` vs. `Code` modes (`astrcode-mode`), structured user prompts (`astrcode-ask-user`), progress lists (`astrcode-todo-tool`), and token-budgeted goal auto-continuation (`astrcode-goal`) — all implemented as pure-SDK extensions you can enable, configure, or swap out.

## Quick Start

### Install via npm

Pre-built binaries for Linux, macOS, and Windows (`x64` + `arm64`):

```bash
npm i -g @whatevertogo/astrcode
```

Package: [`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode)

### Build from Source & Run

1. Create `~/.astrcode/config.toml` (see [Configuration](#configuration)) and export your API key:

```bash
export DEEPSEEK_API_KEY="sk-..."   # or ANTHROPIC_API_KEY / OPENAI_API_KEY
```

2. Build and launch:

```bash
cargo run                          # Launches full-screen TUI by default (same as `cargo run -- tui`)
cargo run -- exec "summarize today's notes and open TODOs"
cargo run -- server                # HTTP/SSE + WebSocket ACP backend on 127.0.0.1:3847
```

3. *(Optional)* Enable Personal Agent extensions (`astrcode.memory` and `astrcode-channels`) in `~/.astrcode/config.toml` or directly from the Web/Desktop Workbench UI (see [Personal Agent Extensions](#personal-agent-extensions-memory--channels)).

## Configuration

| Path | Scope | Purpose |
|---|---|---|
| `~/.astrcode/config.toml` | User | LLM profiles/models, permissions, runtime tuning, extension states & settings |
| `<workspace>/.astrcode/config.toml` | Project | Optional workspace-level config overlay |
| `~/.astrcode/mcp.json` | User | Global MCP servers (pre-warmed at startup) |
| `<workspace>/.astrcode/mcp.json` | Project | Project MCP servers (disabled unless `ASTRCODE_ENABLE_PROJECT_MCP=1`) |
| `~/.astrcode/IDENTITY.md` | User | Optional system identity override |
| `AGENTS.md` / `CLAUDE.md` | Project | Project and nested directory rules (`AGENTS.md` takes precedence per directory) |

Full reference: [Configuration Guide](docs/configuration.md).

### LLM Providers (`~/.astrcode/config.toml`)

Use `env:VAR_NAME` so API keys stay out of config files. Background auxiliary models (such as memory consolidation and profile compilation) are configured per extension under `[extensions."astrcode.memory"]` (defaulting to the active session model). In the Web/Desktop app, providers and models can also be managed interactively in the dual-pane settings workbench with upstream `/models` discovery and connectivity tests.

```toml
version = "1"
activeProfile = "deepseek"
activeModel = "deepseek-v4-flash"

[[profiles]]
name = "deepseek"
providerKind = "deepseek"
baseUrl = "https://api.deepseek.com"
apiKey = "env:DEEPSEEK_API_KEY"
wireFormat = "openai_chat_completions"
authScheme = "bearer"

[[profiles.models]]
id = "deepseek-v4-flash"
maxTokens = 393216
contextLimit = 1000000
modelOptions = { thinking = { enabled = true } }

[[profiles]]
name = "openai"
providerKind = "openai"
baseUrl = "https://api.openai.com/v1"
apiKey = "env:OPENAI_API_KEY"
wireFormat = "openai_responses"
authScheme = "bearer"

[[profiles.models]]
id = "gpt-4.1"
maxTokens = 16384
contextLimit = 128000

[[profiles]]
name = "anthropic"
providerKind = "anthropic"
baseUrl = "https://api.anthropic.com/v1"
apiKey = "env:ANTHROPIC_API_KEY"
wireFormat = "anthropic_messages"
authScheme = "x_api_key"

[[profiles.models]]
id = "claude-sonnet-4-6"
maxTokens = 64000
contextLimit = 1000000
```

### Personal Agent Extensions (Memory & Channels)

All bundled extensions are enabled by default except `astrcode.memory` and `astrcode-channels`. Turn them on in `~/.astrcode/config.toml` (or hot-toggle and configure them in the Web/Desktop Workbench):

```toml
[runtime.extensionStates]
"astrcode.memory" = true
"astrcode-channels" = true

[extensions."astrcode.memory"]
includeChannelSessions = true

[extensions."astrcode.memory".embedding]
mode = "auto"                       # "auto" | "api" | "local" (potion-i8) | "none"

[extensions.astrcode-channels.telegram]
enabled = true
botTokenEnv = "TELEGRAM_BOT_TOKEN"
allowedChatIds = ["123456789"]      # Fail-closed unless allowAllChats = true

[extensions.astrcode-channels.qq]
enabled = true
mode = "reverseWs"                  # Reverse WS server for NapCat / Lagrange ("forwardWs" also supported)
listenHost = "127.0.0.1"
listenPort = 6199
wsPath = "/ws"
accessTokenEnv = "QQ_ONEBOT_TOKEN"
allowedUserIds = ["123456789"]

[extensions.astrcode-web-tools.search]
provider = "deepseek"               # Default: "duckduckgo" (also supports "brave", "serper")
deepseekApiKeyEnv = "DEEPSEEK_API_KEY"
```

QQ Official Bot (`[extensions.astrcode-channels.qqOfficial]`) is also supported in `webhook` and `websocket` modes — see [Configuration Guide](docs/configuration.md).

### MCP Servers (`~/.astrcode/mcp.json`)

Supports `stdio` (default) and `http` transports. Connections persist across turns in a shared pool; global servers pre-warm at startup and workspace servers pre-warm on session open.

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/allowed/dir"],
      "env": {}
    },
    "web-reader": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

## Built-in Extensions

First-party extensions are wired in [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) and depend exclusively on [`astrcode-extension-sdk`](crates/astrcode-extension-sdk).

| Extension ID | Crate | Default | Capabilities |
|---|---|---|---|
| `astrcode.memory` | `astrcode-extension-memory` | Off | Multi-user SQLite memory (`memory.db`), `Soul`/`Profile`/`Semantic`/`Episodic`/`Reflective`/`Memo`, BM25 + CJK2 + API/local `potion-i8` vector + bi-temporal graph recall, `memory.*@1` services, and 6-tab Workbench console |
| `astrcode-channels` | `astrcode-extension-channels` | Off | External chat bridge for Telegram Bot, QQ (OneBot v11), and QQ Official Bot with UMO session routing, memory scope binding, and Workbench UI |
| `astrcode-web-tools` | `astrcode-extension-web-tools` | On | `web-search` (`duckduckgo` / `brave` / `serper` / `deepseek`) and `fetch-url` with SSRF protection and TTL cache |
| `astrcode-future-tasks` | `astrcode-extension-future-tasks` | On | Recurring 5-field cron (IANA timezone) & one-time scheduled agent runs (`future_task`), SQLite WAL store, and PrimaryNav Workbench view |
| `astrcode-skill` | `astrcode-builtin-extensions` (`skill`) | On | `SKILL.md` discovery, `Skill` loader tool, and dynamic slash commands |
| `astrcode-mcp` | `astrcode-extension-mcp` | On | MCP client with persistent pool, background pre-warm, and `tool_search_tool` deferred schema loading |
| `astrcode-agent-tools` | `astrcode-builtin-extensions` (`agent_tools`) | On | Sub-agent delegation (`agent`) with `forkContext`, `isolation="worktree"`, `outputSchema` validation/repair, and agent discovery |
| `astrcode-goal` | `astrcode-builtin-extensions` (`goal`) | On | Session goal tracking (`/goal`), token budgets, and `ContinueAfterStop` auto-continuation |
| `astrcode-todo-tool` | `astrcode-builtin-extensions` (`todo_tool`) | On | Session progress list (`todoWrite`) with pre-compact state retention |
| `astrcode-ask-user` | `astrcode-extension-ask-user` | On | Structured interactive user questions (`askUser`) with pending state recovery |
| `astrcode-coding` | `astrcode-extension-coding` | On | `read`, `read_tool_result`, `write`, `edit`, `patch`, `glob`, `grep`, `shell`, `shell_poll`, and session-persistent `shell_session` |
| `astrcode-lsp` | `astrcode-extension-lsp` | On | Stdio LSP code intelligence (`lsp`: definition, references, hover, symbols, push/pull diagnostics) |
| `astrcode-mode` | `astrcode-extension-mode` | On | `Code` / `Plan` mode switching (`/mode`, `Shift+Tab`, status item), read-only tool gate, exit gate, and plan artifact persistence |

## Architecture

```text
          ┌──────────┐  ┌──────────────────────┐  ┌─────────────────┐
          │   TUI    │  │ Web / Tauri Frontend │  │   ACP Client    │
          │ (ratatui)│  │ React 19 + TypeScript│  │  (stdio / WS)   │
          └────┬─────┘  └──────────┬───────────┘  └────────┬────────┘
               │ in-process        │ HTTP / SSE            │ ACP v1 JSON-RPC
               │                   │ / WS (/api/acp)       │ (stdio or WS)
               └─────────┬─────────┴───────────────────────┘
                   ┌─────┴──────┐
                   │astrcode-cli│  TUI / exec / server / daemon / acp launcher
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  Axum HTTP/SSE, WebSocket ACP (/api/acp)
                   │server      │  & stdio ACP v1 gateway over RuntimeEventBus
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  Transport-agnostic kernel: SessionManager,
                   │runtime     │  TurnScheduler, ConfigManager, RuntimeEventBus
                   └─────┬──────┘
                         │
                   ┌─────┴───────┐
                   │astrcode-    │  Agent loop: turn runner, tool pipeline,
                   │session      │  permission chain, compaction orchestration
                   └─────┬───────┘
             ┌───────────┼───────────┐
             │           │           │
    ┌────────┴───┐ ┌─────┴─────┐ ┌───┴──────────┐
    │ astrcode-ai│ │astrcode-  │ │ astrcode-    │
    │            │ │context    │ │ extensions   │
    │ Anthropic  │ │3-tier     │ │HostRouter,   │
    │ OpenAI     │ │compaction │ │typed hooks & │
    │ SSE+retry  │ │& prompts  │ │S5R 3.0 host  │
    └────────────┘ └───────────┘ └──────┬───────┘
                                        │
                   ┌────────────────────┴──────────────────┐
                   │ Extension layer                       │
                   │ memory (SQLite + memory.*@1)          │
                   │ channels (Telegram · QQ OneBot · Bot) │
                   │ future-tasks · web-tools · skill · mcp│
                   │ agent-tools · coding · lsp · mode     │
                   │ ask-user · goal · todo-tool           │
                   │ S5R 3.0 workers (Rust / Python)       │
                   └───────────────────────────────────────┘
        ┌────────────────────────────────────────────┐
        │                Shared layer                │
        │ infra · core · session-projection          │
        │ storage (JSONL v3 + SQLite WAL) · protocol │
        └────────────────────────────────────────────┘
```

## Workspace & Crates

The Cargo workspace contains **27 crates** under [`crates/`](crates/) plus [`src-tauri/`](src-tauri/) (**28 workspace members** total), enforced across 8 strict unidirectional layers by [`scripts/check-deps.py`](scripts/check-deps.py). Out-of-process Python extensions are supported via [`sdks/python/`](sdks/python/) (`astrcode-s5r`, Python ≥ 3.10, stdlib-only).

| Layer | Crate | Responsibility |
|---|---|---|
| **L1 Foundation** | [`astrcode-infra`](crates/astrcode-infra) | Process directory primitives (`paths`), atomic file writes (`fs`), shared daemon locks/leases (`daemon`), and optional `tracing` log initialization |
| | [`astrcode-core`](crates/astrcode-core) | Domain events, config & `provider_catalog`, tools, permissions, `hooks` & `runtime_ports` |
| **L2 Primitives** | [`astrcode-session-projection`](crates/astrcode-session-projection) | Pure durable-event reducer and `SessionReadModel` |
| **L3 Services** | [`astrcode-ai`](crates/astrcode-ai) | Anthropic & OpenAI-compatible providers, strict tool schema compiler, SSE decoder, retry |
| | [`astrcode-context`](crates/astrcode-context) | Prompt assembly, dynamic rule discovery, token budgeting, and 3-tier compaction |
| | [`astrcode-storage`](crates/astrcode-storage) | JSONL v3 EventLog, SQLite WAL + FTS5 session index, zstd cold blobs, tool artifacts, config store |
| | [`astrcode-extension-sdk`](crates/astrcode-extension-sdk) | Public extension authoring API, typed host clients, and wire operation contracts |
| | [`astrcode-s5r-runtime`](crates/astrcode-s5r-runtime) | S5R 3.0 length-prefixed framing, handshake state machine, and multiplexed I/O driver |
| **L4 Engines & Extensions** | [`astrcode-protocol`](crates/astrcode-protocol) | HTTP/SSE DTOs and TypeScript wire bindings (`ts-rs`) |
| | [`astrcode-session`](crates/astrcode-session) | Turn runner, parallel/sequential tool pipeline, permission gates, compact persistence |
| | [`astrcode-extensions`](crates/astrcode-extensions) | Extension lifecycle, generation publishing, hook dispatch, `HostRouter`, S5R host loader |
| | [`astrcode-extension-worker`](crates/astrcode-extension-worker) | S5R 3.0 stdio worker runtime for out-of-process Rust extensions |
| | [`astrcode-builtin-extensions`](crates/astrcode-builtin-extensions) | 4 lightweight pure-SDK extensions: `agent_tools`, `goal`, `skill`, `todo_tool` |
| | `astrcode-extension-*` | 9 dedicated pure-SDK extension crates: [`memory`](crates/astrcode-extension-memory), [`channels`](crates/astrcode-extension-channels), [`future-tasks`](crates/astrcode-extension-future-tasks), [`web-tools`](crates/astrcode-extension-web-tools), [`mcp`](crates/astrcode-extension-mcp), [`coding`](crates/astrcode-extension-coding), [`lsp`](crates/astrcode-extension-lsp), [`mode`](crates/astrcode-extension-mode), [`ask-user`](crates/astrcode-extension-ask-user) |
| **L5 Bundled** | [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) | Composition root linking and validating all 13 first-party extensions |
| **L6 Kernel** | [`astrcode-runtime`](crates/astrcode-runtime) | Transport-agnostic kernel: `SessionManager`, `TurnScheduler`, `ConfigManager`, `SessionCommandService`, `RuntimeEventBus`, `WorkspaceService` |
| **L7 Gateway** | [`astrcode-server`](crates/astrcode-server) | Axum HTTP/SSE server, SQLite materialized timeline, shared daemon coordinator, WebSocket ACP (`/api/acp`), and stdio ACP v1 gateway |
| **L8 Entrypoints** | [`astrcode-cli`](crates/astrcode-cli) | `astrcode` binary: full-screen interactive TUI, `exec`, `server`, `daemon`, `acp`, `version` |
| | [`src-tauri/`](src-tauri) | `astrcode-desktop` Tauri v2 shell, system tray, shared daemon attach/spawn with WebSocket lease, single-instance guard |
| | [`astrcode-eval`](crates/astrcode-eval) | SWE-bench / task evaluation harness and zero-network internal performance benchmarks |

## Core Design

### Event-Sourced Storage & Read Projection
- **Single source of truth** — `DurableEvent` facts append to per-session JSONL v3 logs; transient `LiveEvent` streams never touch disk, ordered together per session via `SessionEventSink`.
- **Zero-copy snapshots** — storage owns the single mutable `SessionReadModel` and shares immutable `Arc<SessionReadModel>` snapshots with turns and readers; fork replays up to a sequence cursor with token-usage anchors.
- **Derived SQLite index, timeline & cold blobs** — rebuildable SQLite WAL databases accelerate session listing/FTS5 full-text search and bounded conversation timeline pagination, recovering automatically from JSONL if missing or corrupt; oversized tool outputs and recycled logs are stored out-of-line with zstd compression.

### Agent Loop & Tool Pipeline
- **Linear turn phases** — `astrcode-session` runs against narrow `astrcode-core::runtime_ports` without coupling to concrete extensions: context check → `ProviderRequestChain` hook assembly → SSE stream → tool batch execution → loop or complete.
- **Batched tool execution** — `ToolPipeline` repairs malformed JSON arguments, enforces `PreToolUse` admission and workspace permission gates, runs read-only tools concurrently (`JoinSet`, up to 5) while flushing before sequential mutating tools, and spills oversized outputs to session-scoped artifacts.

### Three-Tier Context Compaction & Prompt Cache
1. **Zero-LLM micro-compact** — a sticky watermark prunes older oversized tool outputs (head/tail preview) and offloads historical inline images (keeping the 6 most recent) without busting the KV-cache prefix.
2. **Cache-sharing LLM compact** — near 83.5% of the context window, compaction forks from the live message prefix for KV-cache reuse, merges incrementally with prior summaries, restores recent file/todo/coding/memory context via `PreCompact` / `PostCompact`, and falls back to deterministic summarization with a circuit breaker on LLM errors.
3. **Reactive overflow recovery** — on `PromptTooLong`, the compactor switches to normalized transcripts and drops earliest rounds progressively.
- **Prompt assembly** — fixed order (`Identity → System → Task Guidelines → Communication` frozen stable prefix, then `Environment → User Rules → Project Rules → Tool Summary → Extension sections → Additional Instructions`). Discovers `AGENTS.md` (falling back to `CLAUDE.md`) upward at session start and injects nested subdirectory rule files once on demand when tools access them.

### Extension System & S5R 3.0
- **Unified authoring** — bundled crates and external workers share the `Extension` / `Registrar` model. External S5R 3.0 workers communicate over length-prefixed stdio JSON frames (`astrcode-extension-worker` for Rust, [`sdks/python`](sdks/python) for Python).
- **Capabilities & isolation** — extensions declare capabilities in their manifest; `HostRouter` gates all `astrcode.*` host operations, and session state is isolated under `<session>/extension_data/<extension-id>/`.
- **Typed hooks, services & Workbench UI** — supports `Blocking` / `Advisory` / `NonBlocking` hooks, `ProviderRequestChain` step-scoped rewrites, `ProviderRequestError` retry/recovery, decision hooks (`continue_after_stop`, `user_message_envelope`, `provider_request_error`), versioned cross-plugin services (such as `memory.*@1`), authenticated HTTP routes, sandboxed Workbench Webviews (CSP + `postMessage` bridge), keybindings, and status items.

## Running Modes & TUI Reference

| Mode | Command | Description |
|---|---|---|
| **TUI** | `cargo run` or `cargo run -- tui [--yolo \| --manual]` | Full-screen interactive terminal pager (default subcommand) |
| **Exec** | `cargo run -- exec "prompt" [--jsonl] [--timeout 600]` | Headless single-shot run (`--yolo` / `--manual` supported) |
| **Server** | `cargo run -- server [--addr 127.0.0.1:3847] [--auto-shutdown]` | Axum HTTP/SSE backend + WebSocket ACP (`GET /api/acp`) with optional lease-managed auto-shutdown |
| **Daemon** | `cargo run -- daemon <status\|start\|stop\|install\|uninstall>` | Manage the shared background daemon (`systemd --user` / `LaunchAgent` / Windows user startup) |
| **ACP** | `cargo run -- acp` | ACP v1 JSON-RPC stdio adapter (`loadSession`, `list`/`load`/`resume`/`close`/`delete`, image & embedded context) |
| **Web** | `cd frontend && npm ci && npm run dev` | Browser UI connected to the HTTP/SSE server (includes Memory, Channels & Future Tasks Workbench views) |
| **Desktop** | `cd frontend && npm ci && npm run tauri:dev` | Tauri v2 desktop app (attaches to or spawns the shared daemon with WebSocket lease + system tray) |
| **Eval** | `cargo run -p astrcode-eval --` | Task & SWE-bench evaluation runner |
| **Internal Bench** | `cargo run --release -p astrcode-eval -- --internal-bench` | Zero-network performance & scaling suite (outputs `target/astrcode-bench/report.html`) |

### TUI Shortcuts & Slash Commands

| Key | Action | Command | Description |
|---|---|---|---|
| `Enter` | Submit prompt / accept selection | `/new` | Start a fresh session |
| `Shift+Enter` / `Alt+Enter` | Insert newline | `/resume [id]` | Open session picker or resume by ID |
| `Ctrl+P` | Open Command Palette | `/fork` | Fork current session into a new branch |
| `Ctrl+R` | Search and resume previous sessions | `/model` | Switch active session or global default model |
| `Ctrl+O` / Click card | Toggle latest tool card (click to toggle individual cards) | `/compact [turns]` | Compact session context |
| `Ctrl+T` | Cycle thinking visibility | `/recap` | Summarize current progress and next step |
| `F2` / `Ctrl+L` / `?` | Settings / clear local viewport / help modal | `/mode [code\|plan]` | Switch between Code and Plan modes |
| `PageUp` / `PageDown` / Wheel | Scroll transcript (`Ctrl+Home`/`End` jump) | `/goal ...` | Manage session goal and token budget |
| `Ctrl+V` / `Alt+V` | Paste clipboard image as attachment | `/theme` / `/tools` / `/thinking` | Toggle Light/Dark theme, tool density, or thinking view |
| `@path` | Autocomplete workspace file mention | `/settings` | Open view & interaction settings modal |
| `Tab` / `Shift+Tab` | Complete slash command / extension keybinding | `/copy` / `/clear` | Copy latest answer / clear local viewport |
| `Ctrl+A`/`E`/`U`/`K`/`W` | Composer line & word editing | `/help` / `/quit` (`/exit`) | Show keyboard shortcuts / exit TUI |
| `Esc` / `Ctrl+C` (`2×`) | Abort turn or close modal / quit | *extensions / skills* | Dynamically registered at runtime |

## Further Reading

| Document | Topic |
|---|---|
| [Memory Infrastructure](docs/architecture/personal-agent-memory-infrastructure.md) | Multi-user SQLite memory model, 4-signal hybrid recall, and `memory.*@1` services |
| [Configuration Guide](docs/configuration.md) | Complete `config.toml`, permissions, MCP, memory, and channel settings |
| [Architecture](docs/architecture.md) | System layers, agent loop, prompt pipeline, and runtime data flow |
| [Crate Guide](docs/crates.md) | Per-crate modules, invariants, and dependency boundaries |
| [Extension System](docs/extension-system.md) | Bundled vs. S5R subprocess extensions and host capabilities |
| [Extension Services](docs/architecture/extension-services.md) | Versioned cross-plugin service contracts and caller authorization |
| [Extension Hook Matrix](docs/extension-hook-matrix.md) | Hook families, modes, decision hooks, and capability gates |
| [Extension Author Guide](docs/extension-author-guide.md) | Building S5R 3.0 extensions ([Python SDK](sdks/python/README.md)) |
| [S5R Protocol](docs/s5r-protocol.md) | S5R 3.0 framing, handshake, and wire contract |
| [Session Persistence & Event Pipeline](docs/architecture/session-persistence-and-event-pipeline.md) | Durable/live ordering, `SessionEventSink`, and read-model invariants |
| [Internal Performance Benchmarks](docs/internal-benchmarks.md) | Six user-path tracks, 17-machine scaling model, and CI budgets |
| [Release Guide](docs/release.md) | Versioning, CI workflows, GitHub Releases, and npm publishing |

## Distribution

Every release tag publishes pre-built CLI binaries for 6 targets (Linux, macOS, and Windows `x86_64` + `aarch64`) and Desktop installers for 4 targets (Linux/Windows `x86_64`, macOS `x86_64` + `aarch64`) to GitHub Releases and [`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode), built with the pinned stable Rust toolchain and `--locked`. Releases follow a Release PR workflow: `Prepare Release PR` verifies green CI on `main`, computes the SemVer bump, syncs Cargo/npm/frontend metadata, and updates `CHANGELOG.md` via `git-cliff`; merging the PR automatically tags and triggers the `Release` workflow. See [Release Guide](docs/release.md).

## Acknowledgments

- **[Claude Code](https://docs.anthropic.com/en/docs/claude-code)** — tool execution pipeline, system prompt structure, and context compaction design.
- **[AstrBot](https://github.com/AstrBotDevs/AstrBot)** — inspiration for multi-platform personal-agent channel routing (UMO), plugin management cards, and the dual-pane provider/model workbench.
- **[OpenCode](https://github.com/anomalyco/opencode)** — HTTP/SSE client-server separation between the runtime and UI surfaces.
- **[Codex CLI](https://github.com/openai/codex)** — terminal composer interaction and goal-driven execution patterns.
- **[DeepSeek Harness (`dsh`)](https://github.com/deepseek-ai/deepseek-harness)** — the zero-network internal benchmark suite (`astrcode-eval --internal-bench` and frontend delta/reconnect profiles), including child-process isolation, 17-machine scaling reports, 22-quantile empirical session corpus, invariant gates, and six backend workloads, is adapted from DeepSeek Harness (`benchmarks/`, MIT License).

## License

AGPL-3.0-only
