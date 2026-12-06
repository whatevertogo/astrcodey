# AstrCode

**English | [中文](README_CN.md)**

**BE PI OR BETTER THAN PI**  
*Inspired by Claude Code, Codex, OpenCode, and Pi — but built as a Rust-native*

| Interface | Preview |
|-----------|---------|
| **CLI (TUI)** | <img width="1210" height="924" alt="astrcode TUI screenshot" src="https://github.com/user-attachments/assets/55259723-9bd7-4a1a-a74e-1e799ece2eed" /> |
| **Web / Desktop** | <img width="1197" height="805" alt="image" src="https://github.com/user-attachments/assets/5ee17441-e478-476e-b8f5-f426e1ff1867" /> |

A Rust-built AI coding agent platform.

AstrCode is a full-stack AI coding assistant with a Rust workspace and a React + TypeScript frontend. It features an agent loop with tool execution, a streaming SSE-based multi-provider LLM layer (Anthropic and OpenAI-compatible providers), typed authoring APIs for bundled and disk IPC subprocess extensions, background pre-warm, health checks, and a startup event channel, a persistent MCP process pool (reusing long-lived connections across turns), built-in web search and URL fetch tools, context window management with auto-compaction, an eval framework for automated benchmarking, and multiple interfaces: a terminal TUI, Web frontend, Tauri desktop app, HTTP/SSE API, and ACP (Agent Client Protocol) adapter.

## Table of Contents

- [Installation](#installation)
- [Configuration (Recommended Before First Run)](#configuration-recommended-before-first-run)
- [Quick Start](#quick-start)
- [Architecture](#architecture)
- [Crates](#crates)
- [Key Design Decisions](#key-design-decisions)
- [Running Modes](#running-modes)
- [Further Reading](#further-reading)
- [Distribution](#distribution)
- [Acknowledgments](#acknowledgments)
- [License](#license)

## Installation

### NPM Package

```bash
npm i @whatevertogo/astrcode
```

The `@whatevertogo/astrcode` npm package provides pre-built binaries for Linux, macOS, and Windows (x64 + arm64). After installation, the `astrcode` command will be available globally.

**Package**: [`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode)

### Build from Source

See [Quick Start](#quick-start) below for building from source.

## Configuration (Recommended Before First Run)

AstrCode requires LLM provider and API key configuration to function properly. It is recommended to complete the following configuration before the first run.

### Configuration File Locations

| File | Path | Purpose |
|---|---|---|
| Main config | `~/.astrcode/config.toml` | LLM providers, models, runtime parameters |
| Project config | `<workspace>/.astrcode/config.toml` | Project-level overrides (optional) |
| Global MCP | `~/.astrcode/mcp.json` | MCP server configuration |
| Project MCP | `<workspace>/.astrcode/mcp.json` | Project-level MCP configuration (disabled by default; enable with `ASTRCODE_ENABLE_PROJECT_MCP=1`) |

### LLM Provider Configuration

Example `~/.astrcode/config.toml`:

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
wireFormat = "anthropic_messages"
authScheme = "x_api_key"
apiKey = "env:ANTHROPIC_API_KEY"

[[profiles.models]]
id = "claude-sonnet-4-6"
maxTokens = 64000
contextLimit = 1000000
```

**API Key Note**: Use `apiKey = "env:VARIABLE_NAME"` to reference environment variables instead of writing keys directly in the configuration file.

Set the corresponding environment variables beforehand:

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
export OPENAI_API_KEY="sk-..."
export DEEPSEEK_API_KEY="sk-..."
```

### MCP Server Configuration

`~/.astrcode/mcp.json` registers external MCP tool servers. Both stdio (subprocess) and HTTP transports are supported:

**Stdio example:**

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/allowed/dir"],
      "env": {}
    }
  }
}
```

**HTTP example:**

```json
{
  "mcpServers": {
    "web-reader": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

Field descriptions:

| Field | Required | Description |
|---|---|---|
| `command` | Yes (stdio) | Command to start the MCP server |
| `args` | No | Command line arguments array |
| `env` | No | Environment variables to pass to the process |
| `cwd` | No | Working directory (validated to be within workspace in project-level config) |
| `type` | No | Transport type: `"stdio"` (default) or `"http"` |
| `url` | Yes (http) | MCP server HTTP endpoint |
| `headers` | No | Custom HTTP headers for the MCP endpoint |

MCP servers start at extension initialization and persist across turns via a long-lived process pool. Global servers (`~/.astrcode/mcp.json`) are pre-warmed at startup; project-level servers (`<workspace>/.astrcode/mcp.json`, disabled by default unless `ASTRCODE_ENABLE_PROJECT_MCP=1` is set) are pre-warmed in the background when a session is created or resumed. The first turn only blocks if the background pre-warm has not yet completed.

### Extension Configuration

Extensions can be enabled or disabled via `~/.astrcode/config.toml`. By default, all extensions are enabled except `memory` and `channels`, which are disabled by default.

```toml
version = "1"

[runtime.extensionStates]
"astrcode.memory" = true
"astrcode-channels" = true
```

To enable the memory extension, set `"astrcode.memory" = true` under `runtime.extensionStates`.
To enable the channels extension, set `"astrcode-channels" = true` there and configure Telegram under `extensions`. See the [Configuration Guide](docs/configuration.md).
Telegram channels are configured under `extensions.astrcode-channels.telegram`; keep
`allowedChatIds` populated unless you explicitly set `allowAllChats` to `true`.

```toml
[extensions.astrcode-channels.telegram]
enabled = true
botTokenEnv = "TELEGRAM_BOT_TOKEN"
allowedChatIds = ["123456789"]
```

### Built-in Extensions

First-party extensions are wired through [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions). Authors of new extensions should depend on [`astrcode-extension-sdk`](crates/astrcode-extension-sdk) rather than internal host crates.

| Extension | Crate | Description |
|---|---|---|
| **Coding** | `astrcode-extension-coding` | Ten first-party workspace and supervised shell tools (`read`, `read_tool_result`, `write`, `edit`, `patch`, `glob`, `grep`, `shell`, `shell_poll`, `shell_session`) |
| **LSP** | `astrcode-extension-lsp` | Semantic code intelligence (`lsp`: definition, references, hover, document/workspace symbols, diagnostics) over stdio LSP servers |
| **Agent Tools** | `astrcode-builtin-extensions` (`agent_tools`) | Sub-agent delegation, agent discovery |
| **MCP** | `astrcode-extension-mcp` | MCP protocol client with persistent process pool, background pre-warm, inflight merge |
| **Skill** | `astrcode-builtin-extensions` (`skill`) | Slash-command skill discovery and dispatch |
| **Todo Tool** | `astrcode-builtin-extensions` (`todo_tool`) | Progress tracking todo list tool |
| **Mode** | `astrcode-extension-mode` | Agent running mode switching (Code / Plan), with Exit Gate, plan artifact persistence, keybinding & status item registration |
| **Ask User** | `astrcode-extension-ask-user` | Structured interactive user prompts (`askUser`) with pending state recovery |
| **Goal** | `astrcode-builtin-extensions` (`goal`) | Codex-style session goal tracking, token budgets, and automatic continuation |
| **Memory** | `astrcode-extension-memory` | Project-scoped markdown memory storage (disabled by default) |
| **Channels** | `astrcode-extension-channels` | Telegram channel bridge for using AstrCode from an external chat (disabled by default) |
| **Web Tools** | `astrcode-extension-web-tools` | Built-in `web-search` and `fetch-url` tools (DuckDuckGo default; Brave/Serper/DeepSeek optional) |

Web Tools use DuckDuckGo by default. To select DeepSeek, which bills per successful search with results, configure the extension as follows.

```toml
[extensions.astrcode-web-tools.search]
provider = "deepseek"
deepseekApiKeyEnv = "DEEPSEEK_API_KEY"
```

See [Configuration Guide](docs/configuration.md#83-astrcode-web-tools) for full options.

## Quick Start

```bash
# 1. Build backend
cargo build

# 2. Create config directory and config file
mkdir -p ~/.astrcode
cat > ~/.astrcode/config.toml << 'EOF'
version = "1"
activeProfile = "openai"
activeModel = "gpt-4o"
activeSmallProfile = "openai"
activeSmallModel = "gpt-4o-mini"

[[profiles]]
name = "openai"
providerKind = "openai"
wireFormat = "openai_chat_completions"
authScheme = "bearer"
baseUrl = "https://api.openai.com/v1"
apiKey = "env:OPENAI_API_KEY"

[[profiles.models]]
id = "gpt-4o"
maxTokens = 128000
contextLimit = 128000

[[profiles.models]]
id = "gpt-4o-mini"
maxTokens = 128000
contextLimit = 128000
EOF

# 3. Set API key environment variable
export OPENAI_API_KEY="your-api-key-here"

# 4. Run interactive terminal UI
cargo run -- tui

# Headless single-shot execution
cargo run -- exec "explain the agent loop architecture"

# HTTP/SSE server
cargo run -- server

# Web frontend (dev server)
cd frontend && npm ci && npm run dev

# Tauri desktop app (dev mode)
cd frontend && npm ci && npm run tauri:dev

# Standalone evaluation framework
cargo run -p astrcode-eval --
```

## Configuration

AstrCode uses a TOML-based configuration system stored in `~/.astrcode/config.toml`. The configuration supports multiple LLM providers, model selection, runtime behavior tuning, and project-level overrides.

**Key configuration features:**
- Multi-provider support (Anthropic and OpenAI-compatible providers)
- Separate small LLM configuration for extensions (e.g., memory extraction)
- Project-level config overrides via `.astrcode/config.toml`
- Environment variable substitution for API keys (`env:VAR_NAME`)
- Runtime behavior tuning (timeouts, retries, compaction, agent limits)
- Compact circuit breaker and optional predictive compact

For detailed configuration documentation, see [Configuration Guide](docs/configuration.md).

## Architecture

```
          ┌──────────┐  ┌──────────────────────┐  ┌───────────┐
          │   TUI    │  │ Web / Tauri Frontend  │  │ ACP Client│
          │ (ratatui)│  │ React 19 + TypeScript │  │  (stdio)  │
          └────┬─────┘  └────────┬─────────────┘  └─────┬─────┘
               │ in-process      │ HTTP / SSE           │ ACP JSON-RPC
               │                 │                      │ over stdio
               └────────┬────────┘──────────────────────┘
                   ┌─────┴──────┐
                   │astrcode-cli│  TUI / exec / server / acp launcher
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  HTTP/SSE (Axum), ACP gateway
                   │server      │  over RuntimeEventBus
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  Transport-agnostic kernel: SessionManager,
                   │runtime     │  TurnScheduler, ConfigManager, RuntimeEventBus
                   └─────┬──────┘
                         │
                   ┌─────┴───────┐
                   │astrcode-    │  Agent loop core: turn runner, tool pipeline
                   │session      │  LLM stream, context compaction orchestration
                   └─────┬───────┘
             ┌───────────┼───────────┐
             │           │           │
    ┌────────┴───┐ ┌─────┴─────┐ ┌───┴──────────┐
    │ astrcode-ai│ │astrcode-  │ │ astrcode-    │
    │            │ │context    │ │ extensions   │
    │ Anthropic  │ │Token      │ │Host runtime  │
    │ OpenAI     │ │budget and │ │hooks + S5R   │
    │ compatible │ │compaction │ │capabilities  │
    │ SSE+retry  │ │           │ │              │
    └────────────┘ └───────────┘ └──────┬───────┘
                                      │
                   ┌──────────────────┴─────────┐
                   │ Extension layer             │
                   │ bundled-extensions          │
                   │ builtin-extensions (4 mods) │
                   │ coding · mcp · memory       │
                   │ channels · web-tools + IPC  │
                   └────────────────────────────┘
        ┌─────────────────────────────────────┐
        │              Shared layer            │
        │ infra · core · session-projection    │
        │ storage · protocol                   │
        └─────────────────────────────────────┘
```

## Crates

The Cargo workspace under [`crates/`](crates/) contains **23 crates**, plus [`src-tauri/`](src-tauri/) as the desktop shell (**24 workspace members** total). Crates are organized into 8 strict dependency layers enforced by [`scripts/check-deps.py`](scripts/check-deps.py) (details in [Architecture](docs/architecture.md) and [Crate Guide](docs/crates.md)).

### L1: Foundation

| Crate | Description |
|---|---|
| [`astrcode-infra`](crates/astrcode-infra) | Process-level directory primitives (`paths`) and optional `log` feature initialization |
| [`astrcode-core`](crates/astrcode-core) | Shared domain contracts, config resolution & `provider_catalog`, `hooks` & `runtime_ports`, `transport`, `command` |

### L2: Primitives

| Crate | Description |
|---|---|
| [`astrcode-session-projection`](crates/astrcode-session-projection) | Pure durable-event reducer and session read model |

### L3: Services

| Crate | Description |
|---|---|
| [`astrcode-ai`](crates/astrcode-ai) | Multi-provider LLM layer (Anthropic and OpenAI-compatible providers), SSE streaming, and retry |
| [`astrcode-context`](crates/astrcode-context) | Token estimation, context window budgeting, auto-compact, and prompt engine |
| [`astrcode-storage`](crates/astrcode-storage) | JSONL event log, snapshots, config persistence, and file locking |
| [`astrcode-extension-sdk`](crates/astrcode-extension-sdk) | Pure extension authoring & host-domain API and shared wire operation contracts |
| [`astrcode-s5r-runtime`](crates/astrcode-s5r-runtime) | S5R 3.0 subprocess wire framing, manifest/protocol messages, hook/plan DTOs, peer state machine, and multiplexed I/O driver |

### L4: Domain Engines, Wire Contracts & Concrete Extensions

| Crate | Description |
|---|---|
| [`astrcode-protocol`](crates/astrcode-protocol) | HTTP/SSE API DTOs, session links, and shared frontend wire types |
| [`astrcode-session`](crates/astrcode-session) | Agent loop executing against `astrcode-core::runtime_ports`: turn runner, tool pipeline, LLM stream, compact orchestration |
| [`astrcode-extensions`](crates/astrcode-extensions) | Host-side extension lifecycle, hook dispatch, capability gating, and disk IPC loader |
| [`astrcode-extension-worker`](crates/astrcode-extension-worker) | S5R subprocess worker runtime hosting `astrcode-extension-sdk` `Extension` implementations over stdio |
| [`astrcode-builtin-extensions`](crates/astrcode-builtin-extensions) | Consolidated lightweight pure-SDK built-in extensions (`agent_tools`, `goal`, `skill`, `todo_tool`) |
| [`astrcode-extension-ask-user`](crates/astrcode-extension-ask-user) | Structured interactive user prompts (`askUser`) with pending state recovery |
| [`astrcode-extension-coding`](crates/astrcode-extension-coding) | Ten first-party tools—read, read_tool_result, write, edit, patch, glob, grep, shell, shell_poll, and shell_session—using only SDK host capabilities |
| [`astrcode-extension-lsp`](crates/astrcode-extension-lsp) | Pure-SDK Language Server Protocol client (`lsp`: definition, references, hover, symbols, diagnostics) over stdio |
| [`astrcode-extension-mcp`](crates/astrcode-extension-mcp) | MCP client: stdio/HTTP transports, persistent process pool, pre-warm, and health checks |
| [`astrcode-extension-memory`](crates/astrcode-extension-memory) | Project-scoped markdown memory (disabled by default) |
| [`astrcode-extension-mode`](crates/astrcode-extension-mode) | Agent running mode switching (Code / Plan), plan artifact persistence, keybinding & status item registration |
| [`astrcode-extension-channels`](crates/astrcode-extension-channels) | Telegram channel bridge (disabled by default) |
| [`astrcode-extension-web-tools`](crates/astrcode-extension-web-tools) | Web search and URL fetch tools with SSRF guards and fetch cache |

### L5: Bundled Extensions

| Crate | Description |
|---|---|
| [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) | Composition root that registers all first-party extensions |

### L6: Application Kernel

| Crate | Description |
|---|---|
| [`astrcode-runtime`](crates/astrcode-runtime) | Transport-agnostic application kernel: `bootstrap`, `config_manager`, `session_manager`, `turn_scheduler`, `child_session`, `session_operations`, `session_command_service`, `runtime_event_bus` |

### L7: Protocol Gateway

| Crate | Description |
|---|---|
| [`astrcode-server`](crates/astrcode-server) | Axum HTTP/SSE and ACP protocol gateway over `astrcode-runtime` |

### L8: Entrypoints

| Crate | Description |
|---|---|
| [`astrcode-cli`](crates/astrcode-cli) | CLI entry: in-process TUI (ratatui), headless exec, server, and ACP launcher |
| [`src-tauri/`](src-tauri) | `astrcode-desktop` Tauri v2 desktop shell: sidecar management, single-instance coordination, and native dialogs |
| [`astrcode-eval`](crates/astrcode-eval) | Standalone `astrcode-eval` benchmark & SWE-bench runner: HTTP server control, event-log metrics, and structured reports |

## Key Design Decisions

### Agent Loop

The agent loop (`astrcode-session`) follows a phased pipeline pattern:

1. **Prepare context** — token budget check, auto-compact if needed
2. **Build provider request** — hook dispatch, message assembly, collect tools (MCP tools served from pre-warmed cache; deferred tools activated via `tool_search_tool`)
3. **Stream LLM response** — SSE parsing, UTF-8 safe decoding, event accumulation
4. **Execute tools** — parallel batch execution with pre/post hooks, result persistence
5. **Loop or return** — tool calls loop back; text-only responses terminate

The agent supports running mode switching (Code / Plan). Plan mode restricts tools to read-only and plan management, enforces an exit gate (self-review checklist + required heading validation), and persists the plan artifact to `<session>/extension_data/astrcode-mode/plan/plan.md`. Mode instructions are injected via `BeforeProviderRequest`, preserving the system prompt KV cache.

The `ToolPipeline` struct owns tool preprocessing, parallel scheduling, and result persistence. The `SharedTurnContext` struct carries session-level identifiers. `consume_llm_stream` returns a `StreamOutcome` enum (`Complete` | `ToolCalls`) that makes the loop body read as a linear sequence of named phases.

### LLM Provider Layer

`astrcode-ai` supports Anthropic's native Messages API and OpenAI-compatible Chat Completions and Responses APIs. Key components:

- **`Utf8StreamDecoder`** — handles multi-byte UTF-8 boundaries and bad-byte recovery across TCP chunks
- **`SseLineReader`** — generic SSE line buffering (reusable across all providers)
- **`RetryPolicy`** — exponential backoff with jitter for 429/5xx errors

### Context Window Management

When conversation history approaches 83.5% of the model's context limit, `astrcode-context` triggers automatic compaction:

1. LLM-backed compaction (model generates a structured 9-section summary) runs by default for both auto and manual compact
2. On LLM failure (network error, parse error, timeout), the system falls back to deterministic rule-based summarization
3. A compact circuit breaker temporarily skips auto-compact after consecutive LLM failures, with configurable cooldown
4. Optional predictive compact estimates turn token growth and compacts before the context window is exceeded
5. Compact results are persisted with CAS conflict detection; concurrent writes fail safely instead of corrupting history
6. Compact transcripts are persisted as snapshots for debugging
7. Post-compact context restoration re-reads recent files and preserves agent/skill/tool state
8. **Incremental compact** — when a summary already exists, new compaction merges new information rather than rewriting from scratch

### Tool Execution

Tools run in parallel batches (up to 5 concurrent). The pipeline:

1. **Prepare** — parse JSON args (with repair for malformed LLM output), check visibility, dispatch `PreToolUse` hooks
2. **Execute** — parallel batch via `JoinSet`, sequential tools flush the batch first
3. **Commit** — dispatch `PostToolUse` for completed executions, persist large results, enforce message budget, and emit distinct completed / failed / cancelled events

Large tool results are automatically persisted to disk and replaced with preview summaries to stay within the message character budget. Each tool declares an `ExecutionMode`: read-only tools (glob/grep/read) are marked Parallel, writing tools (edit/write/shell) are marked Sequential.

### Extension System

The extension system (`astrcode-extensions`) is a core architectural pillar, not an afterthought:

- **Extension trait** — each extension declares hook subscriptions, contributes tools and slash commands, handles lifecycle events
- **Extension authoring** — both bundled extensions and disk S5R extensions implement `astrcode-extension-sdk`'s `Extension` and `Registrar` contract without coupling to host-internal crates; disk S5R extensions run over stdio via `astrcode-extension-worker::run_stdio`
- **Capability declarations** — bundled extensions declare capabilities in `Extension::manifest()`; disk IPC extensions declare them during `extension/initialize`; the runtime authorizes `astrcode.*` invokes via `HostRouter`
- **Namespaced session state** — session-scoped extension state is stored under `<session>/extension_data/<extension-id>/`, keeping the session root owned by the host
- **Hook modes** — `Blocking` (can modify input/output), `NonBlocking` (fire-and-forget), `Advisory` (observe-only); lifecycle Blocking is limited to turn-entry gates
- **Keybinding registration** — extensions register keyboard shortcuts (e.g. `Shift+Tab` for mode toggle) via `Registrar::keybinding()`
- **Status bar items** — extensions contribute status bar entries (e.g. current mode indicator) with runtime updates via `StatusItemUpdate` notifications
- **Disk s5r extensions** — stdio length-prefixed frames + JSON `WireMessage` (`protocol.s5r` + `command` in `extension.json`); worker `Initialize`, `handler.invoke`, and capability-scoped `astrcode.*` invoke. See [docs/extension-system.md](docs/extension-system.md)
- **Extension runtime** — session spawning with depth limits, tool registration queue, priority-based dispatch
- **Lifecycle hooks** — `SessionStart` / `SessionResume` / `SessionShutdown`, `TurnStart` / `TurnEnd` / `TurnAborted`, `PreToolUse` / `PostToolUse`, `BeforeProviderRequest` / `AfterProviderResponse`, `PreCompact` / `PostCompact`, `PromptBuild`, `UserPromptSubmit`
- **Extension runtime APIs** — `Extension::start()` receives an extension-scoped `ExtensionStartContext` with config, attributed paths, typed host clients, events, managed tasks, and cancellation; session-only operations remain unavailable until a session-scoped handler call. `Extension::stop()` receives `StopReason`; `health()` supports health probes
- **Startup event channel** — `bind_startup_event_channel()` binds a process-level event channel so extensions can emit custom events during `start()`

### ACP Adapter

The ACP adapter (`astrcode-server::acp`) bridges the standard Agent Client Protocol to astrcode's internal command/broadcast architecture:

- Stdio JSON-RPC server implementing Initialize / NewSession / Prompt / Cancel
- Real-time event streaming via broadcast channel to ACP `SessionNotification`
- Deterministic event flushing with completion oneshot for turn lifecycle
- Designed for IDE extensions and editor integrations

### Event-Sourcing Architecture

AstrCode follows a session-first event-sourcing pattern:

- **EventLog is the single source of truth** — all state changes are immutable, append-only events
- **Session is a projection** — reconstructed by replaying from the event log; fork = replay from a specific sequence number
- **Agent is stateless** — `TurnRunner` is discarded after each turn; state lives in the event log
- **Recovery is replay** — if the agent crashes, the session is intact; simply re-project from the event log

### Prompt Engineering

System prompt assembly follows a pipeline pattern:

```
Identity → System → Task Guidelines → Communication → Environment
→ User Rules → Project Rules → Tool Summary → Extension → Additional
```

Stable sections (Identity, System, Task Guidelines) come first to leverage prompt cache prefix matching. Users can customize via `~/.astrcode/IDENTITY.md` (identity override) and project-level `AGENTS.md` (project rules, searched upward from working directory).

## Running Modes

| Mode | Command | Description |
|---|---|---|
| **TUI** | `cargo run -- tui` | Interactive terminal UI with message history, tool display, slash commands, status bar |
| **Exec** | `cargo run -- exec "prompt"` | Headless single-shot execution, supports `--jsonl`|
| **Server** | `cargo run -- server [--addr 0.0.0.0:3847]` | HTTP/SSE server with JSON-RPC, session management, real-time event streaming |
| **ACP** | `cargo run -- acp` | ACP stdio adapter for IDE/editor integration |
| **Eval** | `cargo run -p astrcode-eval --` | Standalone evaluation benchmark and SWE-bench runner |
| **Internal Bench** | `cargo run --release -p astrcode-eval -- --internal-bench` | Deterministic internal performance & scalability benchmarks adapted from DeepSeek Harness (`dsh`, MIT) |
| **Web** | `cd frontend && npm run dev` | Browser-based chat interface connected to the server via SSE |
| **Desktop** | `cd frontend && npm run tauri:dev` | Tauri desktop app (auto-launches server as sidecar) |

### Internal Performance Benchmarks

AstrCode includes a zero-network internal performance benchmark suite inside `astrcode-eval` (plus a frontend streaming-fold & 100k-delta reconnect profile) whose methodology, per-track child-process isolation, 17-machine interactive scaling report (`report.html`), 22-quantile empirical session length distribution, deterministic invariant gates, and six backend user-path workloads (`session-open`, `session-corpus`, `agent-continuation`, `terminal-io`, `blob-io`, `stream-reconnect`) are adapted from **[DeepSeek Harness (`deepseek-ai/deepseek-harness`)](https://github.com/deepseek-ai/deepseek-harness)** (`benchmarks/`, MIT License):

```bash
cargo run --release -p astrcode-eval -- --internal-bench
```

Artifacts (`results.jsonl`, `environment.json`, and self-contained `report.html`) are written to `target/astrcode-bench/`. See [Internal Performance Benchmarks](docs/internal-benchmarks.md) for track details, `--bench-scale full`, frontend reconnect benchmarks, and CI budget enforcement (`--bench-enforce-budgets`).

### TUI Reference

**Keyboard Shortcuts:**

| Key | Action |
|---|---|
| `Enter` | Submit prompt / accept slash command selection |
| `Shift+Enter` / `Alt+Enter` | Insert newline |
| `Esc` | Close slash palette / stop streaming turn |
| `Tab` | Complete slash command selection |
| `Shift+Tab` | Trigger extension-registered keybinding |
| `Ctrl+A` / `Ctrl+E` | Move to start / end of line |
| `Ctrl+U` / `Ctrl+K` | Delete before / after cursor |
| `Ctrl+W` | Delete previous word |
| `Ctrl+C` | Quit (with confirmation) |

**Slash Commands:**

| Command | Description |
|---|---|
| `/new` | Create a fresh session |
| `/resume [id]` | Open session picker or resume a previous session |
| `/model [model]` | Open model selector or switch active model |
| `/compact [turns]` | Compact the current session context |
| `/mode [code\|plan]` | Toggle or switch agent running mode |
| `/goal ...` | Manage session goal and token budget |
| `/recap` | Generate a concise recap of the current session |
| `/help` | Show command help |
| `/quit` | Exit astrcode |

Extensions can register additional slash commands and keybindings at runtime.

## Further Reading

| Document | Description |
|---|---|
| [Architecture](docs/architecture.md) | Event-sourcing, server layers, compact, prompt pipeline, tools, extensions |
| [Configuration Guide](docs/configuration.md) | Full `config.toml` reference |
| [Extension System](docs/extension-system.md) | Built-in vs disk IPC extensions, host capabilities |
| [Extension Author Guide](docs/extension-author-guide.md) | Disk s5r extension development guide |
| [Crate Guide](docs/crates.md) | Per-crate responsibilities, module map, and dependency boundaries |
| [Internal Performance Benchmarks](docs/internal-benchmarks.md) | Zero-network user-path benchmark tracks, machine-profile scaling report, and DeepSeek Harness attribution |
| [Design: LLM Message Sharing](docs/llm-message-sharing-design.md) | Zero-copy `LlmMessage` sharing across projection, context, and provider requests |
| [Design: Provider Request Rewrite Chain](docs/provider-request-rewrite-chain-design.md) | Unified chained primitive for provider request rewrites |
| [Architecture: Unified Extension Tool Runtime](docs/architecture/unified-extension-tool-runtime.md) | Unified extension tool runtime boundaries and migration notes |
| [Architecture: S5R 3.0 Implementation](docs/architecture/s5r-3-implementation.md) | S5R 3.0 implementation decisions and status |
| [Release Guide](docs/release.md) | Version sync, release workflows, and npm/GitHub distribution |
| [TODO](docs/TODO.md) | Project roadmap and pending items |

## Distribution

Pre-built binaries are available for Linux, macOS, and Windows (x86_64 + aarch64) via GitHub Releases on every version tag. Manual releases should use the `Release` workflow so version metadata, tags, npm packages, and GitHub assets stay in sync. The weekly workflow publishes a patch release only when commits landed since the previous version.

**NPM Package**: [`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode)

See [Release Guide](docs/release.md) for the release checklist.

## Acknowledgments

This project drew inspiration and design patterns from several open-source projects:

- **[Claude Code](https://docs.anthropic.com/en/docs/claude-code)** — tool execution pipeline, system prompt design, compact design
- **[OpenCode](https://github.com/anomalyco/opencode)** — the frontend-backend separation (HTTP/SSE + JSON-RPC) references OpenCode's architecture.
- **[Codex CLI](https://github.com/openai/codex)** — TUI layout and terminal UI design borrow from Codex's approach to rendering agent interactions in the terminal.
- **[DeepSeek Harness (`dsh`)](https://github.com/deepseek-ai/deepseek-harness)** — AstrCode's internal performance benchmark suite (`astrcode-eval --internal-bench` and `frontend` delta/reconnect profile), including per-track worker isolation, the 17-machine scaling model, interactive HTML report, 22-quantile empirical session corpus distribution, deterministic invariant gates, and six backend user-path workloads, is adapted from DeepSeek Harness's MIT-licensed `benchmarks/` suite.

## License

AGPL-3.0
