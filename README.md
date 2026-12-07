# AstrCode

**English | [中文](README_CN.md)**

**BE PI OR BETTER THAN PI**  
*Inspired by Claude Code, Codex, OpenCode, and Pi — built natively in Rust.*

| Interface | Preview |
|---|---|
| **CLI (TUI)** | <img width="1210" height="924" alt="astrcode TUI screenshot" src="https://github.com/user-attachments/assets/55259723-9bd7-4a1a-a74e-1e799ece2eed" /> |
| **Web / Desktop** | <img width="1197" height="805" alt="AstrCode Web and Desktop screenshot" src="https://github.com/user-attachments/assets/5ee17441-e478-476e-b8f5-f426e1ff1867" /> |

AstrCode is a Rust-native AI coding agent platform with a React 19 + TypeScript frontend, a Tauri v2 desktop app, and an out-of-process extension SDK for Rust and Python.

**Highlights:**
- **Event-sourced runtime** — append-only JSONL event log (v3), zero-copy `SessionReadModel` snapshots, externalized zstd cold blobs, and a rebuildable SQLite WAL + FTS5 session index.
- **Multi-provider LLM layer** — Anthropic Messages, OpenAI Chat Completions, and OpenAI Responses APIs with UTF-8 chunk-safe SSE decoding, strict tool schemas, prompt-cache breakpoints, and exponential backoff retry.
- **Three-tier context compaction** — zero-LLM tool-result pruning and image offloading (preserving KV cache), cache-sharing LLM summarization with incremental merge, and reactive `PromptTooLong` recovery.
- **Pure-SDK extension architecture** — 12 first-party extensions built strictly on `astrcode-extension-sdk`, plus S5R 3.0 stdio subprocess extensions in Rust or zero-dependency Python (`sdks/python`).
- **Multiple entrypoints** — in-process terminal TUI (`ratatui`), headless `exec`, HTTP/SSE server (`Axum`), Web UI, Tauri desktop shell, ACP stdio adapter, and `astrcode-eval` benchmark runner.

## Table of Contents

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
cargo run                          # Launches TUI by default (same as `cargo run -- tui`)
cargo run -- exec "summarize the crate layers"
cargo run -- server                # HTTP/SSE backend on 127.0.0.1:3847
```

## Configuration

| Path | Scope | Purpose |
|---|---|---|
| `~/.astrcode/config.toml` | User | LLM profiles/models, permissions, runtime tuning, extension config |
| `<workspace>/.astrcode/config.toml` | Project | Optional workspace-level config overlay |
| `~/.astrcode/mcp.json` | User | Global MCP servers (pre-warmed at startup) |
| `<workspace>/.astrcode/mcp.json` | Project | Project MCP servers (disabled unless `ASTRCODE_ENABLE_PROJECT_MCP=1`) |
| `~/.astrcode/IDENTITY.md` | User | Optional system identity override |
| `AGENTS.md` / `CLAUDE.md` | Project | Project and nested directory rules (`AGENTS.md` takes precedence per directory) |

Full reference: [Configuration Guide](docs/configuration.md).

### LLM Providers (`~/.astrcode/config.toml`)

Use `env:VAR_NAME` so API keys stay out of config files. `activeSmallProfile` / `activeSmallModel` configure a lightweight model for background tasks such as memory extraction and URL summarization.

```toml
version = "1"
activeProfile = "deepseek"
activeModel = "deepseek-v4-flash"
activeSmallProfile = "deepseek"
activeSmallModel = "deepseek-v4-flash"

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

### Extension States & Settings

All bundled extensions are enabled by default except `astrcode.memory` and `astrcode-channels`:

```toml
[runtime.extensionStates]
"astrcode.memory" = true
"astrcode-channels" = true

[extensions.astrcode-channels.telegram]
enabled = true
botTokenEnv = "TELEGRAM_BOT_TOKEN"
allowedChatIds = ["123456789"]      # Required unless allowAllChats = true

[extensions.astrcode-web-tools.search]
provider = "deepseek"               # Default: "duckduckgo" (also supports "brave", "serper")
deepseekApiKeyEnv = "DEEPSEEK_API_KEY"
```

## Built-in Extensions

First-party extensions are wired in [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) and depend exclusively on [`astrcode-extension-sdk`](crates/astrcode-extension-sdk).

| Extension ID | Crate | Default | Capabilities |
|---|---|---|---|
| `astrcode-coding` | `astrcode-extension-coding` | On | `read`, `read_tool_result`, `write`, `edit`, `patch`, `glob`, `grep`, `shell`, `shell_poll`, and session-persistent `shell_session` |
| `astrcode-lsp` | `astrcode-extension-lsp` | On | Stdio LSP code intelligence (`lsp`: definition, references, hover, symbols, push/pull diagnostics) |
| `astrcode-agent-tools` | `astrcode-builtin-extensions` (`agent_tools`) | On | Sub-agent delegation (`agent`) with `forkContext`, `isolation="worktree"`, `outputSchema` validation/repair, and agent discovery |
| `astrcode-mcp` | `astrcode-extension-mcp` | On | MCP client with persistent pool, background pre-warm, and `tool_search_tool` deferred schema loading |
| `astrcode-skill` | `astrcode-builtin-extensions` (`skill`) | On | `SKILL.md` discovery, `Skill` loader tool, and dynamic slash commands |
| `astrcode-todo-tool` | `astrcode-builtin-extensions` (`todo_tool`) | On | Session progress list (`todoWrite`) with pre-compact state retention |
| `astrcode-mode` | `astrcode-extension-mode` | On | `Code` / `Plan` mode switching (`/mode`, `Shift+Tab`, status item), read-only tool gate, exit gate, and plan artifact persistence |
| `astrcode-ask-user` | `astrcode-extension-ask-user` | On | Structured interactive user questions (`askUser`) with pending state recovery |
| `astrcode-goal` | `astrcode-builtin-extensions` (`goal`) | On | Session goal tracking (`/goal`), token budgets, and `ContinueAfterStop` auto-continuation |
| `astrcode-web-tools` | `astrcode-extension-web-tools` | On | `web-search` and `fetch-url` with SSRF protection and TTL cache |
| `astrcode.memory` | `astrcode-extension-memory` | Off | Multi-user SQLite memory (`memory.db`), BM25/CJK2/vector/bi-temporal graph hybrid recall, API + local `potion-i8` embeddings, `memory.*@1` services, and 6-tab Workbench console |
| `astrcode-channels` | `astrcode-extension-channels` | Off | External chat bridge for Telegram, QQ (OneBot v11), and QQ Official Bot with session routing and Workbench UI |

## Architecture

```text
          ┌──────────┐  ┌──────────────────────┐  ┌───────────┐
          │   TUI    │  │ Web / Tauri Frontend │  │ ACP Client│
          │ (ratatui)│  │ React 19 + TypeScript│  │  (stdio)  │
          └────┬─────┘  └──────────┬───────────┘  └─────┬─────┘
               │ in-process        │ HTTP / SSE         │ ACP JSON-RPC
               │                   │                    │ over stdio
               └─────────┬─────────┴────────────────────┘
                   ┌─────┴──────┐
                   │astrcode-cli│  TUI / exec / server / acp launcher
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  Axum HTTP/SSE & ACP gateway
                   │server      │  over RuntimeEventBus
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
                   ┌────────────────────┴───────────────┐
                   │ Extension layer                    │
                   │ bundled-extensions                 │
                   │ builtin-extensions (4 modules)     │
                   │ coding · lsp · mcp · mode          │
                   │ ask-user · memory · channels       │
                   │ web-tools · S5R workers (Rust/Py)  │
                   └────────────────────────────────────┘
        ┌────────────────────────────────────────────┐
        │                Shared layer                │
        │ infra · core · session-projection          │
        │ storage (JSONL v3 + SQLite WAL) · protocol │
        └────────────────────────────────────────────┘
```

## Workspace & Crates

The Cargo workspace contains **26 crates** under [`crates/`](crates/) plus [`src-tauri/`](src-tauri/) (**27 workspace members** total), enforced across 8 strict unidirectional layers by [`scripts/check-deps.py`](scripts/check-deps.py). Out-of-process Python extensions are supported via [`sdks/python/`](sdks/python/) (`astrcode-s5r`, Python ≥ 3.10, stdlib-only).

| Layer | Crate | Responsibility |
|---|---|---|
| **L1 Foundation** | [`astrcode-infra`](crates/astrcode-infra) | Process directory primitives (`paths`) and optional `tracing` log initialization |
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
| | `astrcode-extension-*` | 8 dedicated pure-SDK extension crates: [`ask-user`](crates/astrcode-extension-ask-user), [`coding`](crates/astrcode-extension-coding), [`lsp`](crates/astrcode-extension-lsp), [`mcp`](crates/astrcode-extension-mcp), [`memory`](crates/astrcode-extension-memory), [`mode`](crates/astrcode-extension-mode), [`channels`](crates/astrcode-extension-channels), [`web-tools`](crates/astrcode-extension-web-tools) |
| **L5 Bundled** | [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) | Composition root linking and validating first-party extensions |
| **L6 Kernel** | [`astrcode-runtime`](crates/astrcode-runtime) | Transport-agnostic kernel: `SessionManager`, `TurnScheduler`, `ConfigManager`, `SessionCommandService`, `RuntimeEventBus` |
| **L7 Gateway** | [`astrcode-server`](crates/astrcode-server) | Axum HTTP/SSE server and ACP stdio gateway |
| **L8 Entrypoints** | [`astrcode-cli`](crates/astrcode-cli) | `astrcode` binary: in-process TUI, `exec`, `server`, `acp`, `version` |
| | [`src-tauri/`](src-tauri) | `astrcode-desktop` Tauri v2 shell, sidecar lifecycle, single-instance guard |
| | [`astrcode-eval`](crates/astrcode-eval) | SWE-bench / task evaluation harness and zero-network internal performance benchmarks |

## Core Design

### Event-Sourced Storage & Read Projection
- **Single source of truth** — `DurableEvent` facts append to per-session JSONL v3 logs; transient `LiveEvent` streams never touch disk, ordered together per session via `SessionEventSink`.
- **Zero-copy snapshots** — storage owns the single mutable `SessionReadModel` and shares immutable `Arc<SessionReadModel>` snapshots with turns and readers; fork replays up to a sequence cursor with token-usage anchors.
- **Derived SQLite index & externalized blobs** — `.astrcode-session-index.sqlite3` (WAL + FTS5) accelerates session listing and full-text search, rebuilding automatically from JSONL if missing or corrupt; oversized tool outputs and recycled logs are stored out-of-line with zstd compression.

### Agent Loop & Tool Pipeline
- **Linear turn phases** — `astrcode-session` runs against narrow `astrcode-core::runtime_ports` without coupling to concrete extensions: context check → `ProviderRequestChain` hook assembly → SSE stream → tool batch execution → loop or complete.
- **Batched tool execution** — `ToolPipeline` repairs malformed JSON arguments, enforces `PreToolUse` admission and workspace permission gates, runs read-only tools concurrently (`JoinSet`, up to 5) while flushing before sequential mutating tools, and spills oversized outputs to session-scoped artifacts.

### Three-Tier Context Compaction & Prompt Cache
1. **Zero-LLM micro-compact** — a sticky watermark prunes older oversized tool outputs (head/tail preview) and offloads historical inline images (keeping the 6 most recent) without busting the KV-cache prefix.
2. **Cache-sharing LLM compact** — near 83.5% of the context window, compaction forks from the live message prefix for KV-cache reuse, merges incrementally with prior summaries, restores recent file/todo/coding context via `PreCompact` / `PostCompact`, and falls back to deterministic summarization with a circuit breaker on LLM errors.
3. **Reactive overflow recovery** — on `PromptTooLong`, the compactor switches to normalized transcripts and drops earliest rounds progressively.
- **Prompt assembly** — fixed order (`Identity → System → Task Guidelines → Communication` frozen stable prefix, then `Environment → User Rules → Project Rules → Tool Summary → Extension sections → Additional Instructions`). Discovers `AGENTS.md` (falling back to `CLAUDE.md`) upward at session start and injects nested subdirectory rule files once on demand when tools access them.

### Extension System & S5R 3.0
- **Unified authoring** — bundled crates and external workers share the `Extension` / `Registrar` model. External S5R 3.0 workers communicate over length-prefixed stdio JSON frames (`astrcode-extension-worker` for Rust, [`sdks/python`](sdks/python) for Python).
- **Capabilities & isolation** — extensions declare capabilities in their manifest; `HostRouter` gates all `astrcode.*` host operations, and session state is isolated under `<session>/extension_data/<extension-id>/`.
- **Typed hooks & surfaces** — supports `Blocking` / `Advisory` / `NonBlocking` hooks, `ProviderRequestChain` step-scoped rewrites, `ProviderRequestError` retry/recovery, decision hooks (`continue_after_stop`, `user_message_envelope`, `provider_request_error`), versioned plugin services, authenticated HTTP routes, Workbench UI views, keybindings, and status items.

## Running Modes & TUI Reference

| Mode | Command | Description |
|---|---|---|
| **TUI** | `cargo run` or `cargo run -- tui [--yolo \| --manual]` | Interactive terminal UI (default subcommand) |
| **Exec** | `cargo run -- exec "prompt" [--jsonl] [--timeout 600]` | Headless single-shot run (`--yolo` / `--manual` supported) |
| **Server** | `cargo run -- server [--addr 127.0.0.1:3847]` | Axum HTTP/SSE server |
| **ACP** | `cargo run -- acp` | ACP JSON-RPC stdio adapter for IDEs/editors |
| **Web** | `cd frontend && npm ci && npm run dev` | Browser UI connected to the HTTP/SSE server |
| **Desktop** | `cd frontend && npm ci && npm run tauri:dev` | Tauri v2 desktop app (manages server sidecar) |
| **Eval** | `cargo run -p astrcode-eval --` | Task & SWE-bench evaluation runner |
| **Internal Bench** | `cargo run --release -p astrcode-eval -- --internal-bench` | Zero-network performance & scaling suite (outputs `target/astrcode-bench/report.html`) |

### TUI Shortcuts & Slash Commands

| Key | Action | Command | Description |
|---|---|---|---|
| `Enter` | Submit prompt / accept selection | `/new` | Start a new session |
| `Shift+Enter` / `Alt+Enter` | Insert newline | `/resume [id]` (`/r`) | Open session picker or resume by ID |
| `Esc` | Abort active turn / close picker | `/model` | Open interactive model selector |
| `Tab` | Complete slash command | `/compact [turns]` | Compact session context |
| `Shift+Tab` | Trigger extension keybinding (e.g. toggle mode) | `/recap` | Summarize current progress and next step |
| `Up` / `Down` | Navigate picker, visual line, or input history | `/mode [code\|plan]` | Switch between Code and Plan modes |
| `Ctrl+A` / `Ctrl+E` | Jump to line start / end | `/goal ...` | Manage session goal and token budget |
| `Ctrl+U` / `Ctrl+K` | Delete before / after cursor | `/help` (`/?`) | Show command help |
| `Ctrl+W` / `Alt+Backspace` | Delete previous word | `/quit` (`/q`, `/exit`) | Exit AstrCode |
| `y` / `n` | Approve / deny pending tool call | *extensions / skills* | Dynamically registered at runtime |
| `Ctrl+C` | Quit (press twice to confirm) | | |

## Further Reading

| Document | Topic |
|---|---|
| [Architecture](docs/architecture.md) | System layers, agent loop, prompt pipeline, and runtime data flow |
| [Crate Guide](docs/crates.md) | Per-crate modules, invariants, and dependency boundaries |
| [Configuration Guide](docs/configuration.md) | Complete `config.toml`, permissions, MCP, and extension settings |
| [Extension System](docs/extension-system.md) | Bundled vs. S5R subprocess extensions and host capabilities |
| [Extension Hook Matrix](docs/extension-hook-matrix.md) | Hook families, modes, decision hooks, and capability gates |
| [Extension Author Guide](docs/extension-author-guide.md) | Building S5R 3.0 extensions ([Python SDK](sdks/python/README.md)) |
| [S5R Protocol](docs/s5r-protocol.md) | S5R 3.0 framing, handshake, and wire contract |
| [Session Persistence & Event Pipeline](docs/architecture/session-persistence-and-event-pipeline.md) | Durable/live ordering, `SessionEventSink`, and read-model invariants |
| [Memory Infrastructure](docs/architecture/personal-agent-memory-infrastructure.md) | SQLite memory model, hybrid indexes, and plugin services |
| [Internal Performance Benchmarks](docs/internal-benchmarks.md) | Six user-path tracks, 17-machine scaling model, and CI budgets |
| [Release Guide](docs/release.md) | Versioning, CI workflows, GitHub Releases, and npm publishing |

## Distribution

Every release tag publishes pre-built binaries for Linux, macOS, and Windows (`x86_64` + `aarch64`) to GitHub Releases and [`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode), built with the pinned stable Rust toolchain and `--locked`. Releases follow a Release PR workflow: `Prepare Release PR` verifies green CI on `main`, computes the SemVer bump, syncs Cargo/npm/frontend metadata, and updates `CHANGELOG.md` via `git-cliff`; merging the PR automatically tags and triggers the `Release` workflow. See [Release Guide](docs/release.md).

## Acknowledgments

- **[Claude Code](https://docs.anthropic.com/en/docs/claude-code)** — tool execution pipeline, system prompt structure, and context compaction design.
- **[OpenCode](https://github.com/anomalyco/opencode)** — HTTP/SSE client-server separation between the runtime and UI surfaces.
- **[Codex CLI](https://github.com/openai/codex)** — inline terminal layout, composer interaction, and goal-driven execution patterns.
- **[DeepSeek Harness (`dsh`)](https://github.com/deepseek-ai/deepseek-harness)** — the zero-network internal benchmark suite (`astrcode-eval --internal-bench` and frontend delta/reconnect profiles), including child-process isolation, 17-machine scaling reports, 22-quantile empirical session corpus, invariant gates, and six backend workloads, is adapted from DeepSeek Harness (`benchmarks/`, MIT License).

## License

AGPL-3.0-only
