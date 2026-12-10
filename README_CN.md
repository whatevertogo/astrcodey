# AstrCode

**[English](README.md) | 中文**

**本地优先的个人 AI Agent —— 原生内置完整代码工程能力。**  
*用 Rust 构建，集多用户持久化记忆、Telegram / QQ 多通道、S5R 扩展生态与全链路编程工作流于一体。*

| 界面 | 预览 |
|---|---|
| **CLI（TUI）** | <img width="1210" height="924" alt="astrcode TUI screenshot" src="https://github.com/user-attachments/assets/55259723-9bd7-4a1a-a74e-1e799ece2eed" /> |
| **Web / 桌面端** | <img width="1197" height="805" alt="AstrCode Web 与桌面端截图" src="https://github.com/user-attachments/assets/9c8d96e1-61df-4e3e-8139-34a8b1b3aaef" /> |

AstrCode 是用 Rust 原生构建的个人 Agent 平台，基于统一的事件溯源内核，提供全屏交互式终端 TUI、React 19 + TypeScript Web 前端、Tauri v2 桌面端，以及面向 Rust 与 Python 的进程外扩展 SDK。它将跨端长期记忆、多平台消息通道、网页检索、可复用技能与 MCP 工具整合在本地运行时中，同时以纯 SDK 扩展形式提供完整的本地编程、LSP 导航与子 Agent 编排能力。

**核心特性：**
- **多用户持久化记忆（`astrcode.memory`）** — 单文件 SQLite（`memory.db`）权威存储，统一承载 `Soul`、`Profile`（安全域隔离与版本快照回滚）、`Semantic` 槽位事实、`Episodic` 时间线（带 Index-to-Raw 原文指针）、`Reflective` 行为教训与 `Memo` 跨会话备忘；支持四信号混合召回（BM25 + CJK2 + API/本地 `potion-i8` 向量 + 2-hop 双时态图谱 PPR）、可复用 `memory.*@1` 插件服务与 6 页签 Workbench 控制台。
- **随时随地触达（`astrcode-channels` 与多端统一内核）** — 通过 Telegram、QQ（OneBot v11）与 QQ 官方机器人直接对话，具备 UMO 会话路由与私聊/群聊记忆隔离，并与全屏终端 TUI（`ratatui`）、无头 `exec`、HTTP/SSE 服务（`Axum`）、Web 界面、Tauri 桌面应用及 ACP v1（stdio + WebSocket `/api/acp`）共用同一套无传输层内核。
- **纯 SDK 扩展架构** — 13 个第一方内置扩展全部仅依赖 `astrcode-extension-sdk`（记忆、通道、定时任务、网页工具、技能、MCP、子 Agent、目标管理、代码工程、LSP、Code/Plan 模式、结构化提问、Todo）；支持沙箱 Workbench Webview 与基于 S5R 3.0 stdio 协议的 Rust / 零依赖 Python（`sdks/python`）子进程扩展。
- **事件溯源运行时与物化时间线** — 追加式 JSONL v3 事件日志、`SessionReadModel` 零拷贝快照共享、zstd 冷数据外置存储，以及可随时重建的 SQLite WAL + FTS5 会话索引与对话时间线。
- **多 Provider LLM 与三层上下文压缩** — 支持 Anthropic Messages、OpenAI Chat Completions 与 OpenAI Responses API，内置跨 chunk UTF-8 安全 SSE 解码、严格工具 Schema 编译、Prompt Cache 断点、无 LLM 微压缩、共享缓存前缀的增量摘要与 `PromptTooLong` 反应式恢复。

## 目录

- [Personal Agent 能力](#personal-agent-能力)
- [快速开始](#快速开始)
- [配置](#配置)
- [内置扩展](#内置扩展)
- [架构](#架构)
- [Workspace 与 Crate](#workspace-与-crate)
- [核心设计](#核心设计)
- [运行模式与 TUI 参考](#运行模式与-tui-参考)
- [延伸阅读](#延伸阅读)
- [发行](#发行)
- [致谢](#致谢)
- [License](#license)

## Personal Agent 能力

### 人格、长期记忆与跨会话延续（`astrcode.memory`）
- **六类一等记忆对象** — 区分 `Soul`（助理人格、称呼与行为边界）、`Profile`（结构化用户画像，含安全红线隔离与版本快照回滚）、`Semantic`（规范点分槽位事实，同槽无冲突覆写）、`Episodic`（带时间戳且通过 Index-to-Raw 指针回溯原话的经历）、`Reflective`（行为教训）与 `Memo`（跨会话提醒与约定），并支持 `~/.astrcode/IDENTITY.md` 覆盖系统身份提示词。
- **多用户命名空间强隔离** — 显式隔离 `owner`（CLI / Web / 桌面 / 私聊共享的主人私域）、`person:<id>`、`group:<umo>`（独立且默认标记为不可信，防止群聊消息泄露或污染主人隐私）、`project:<key>` 与第三方插件私有域 `custom:<ext>:<name>`。
- **当轮实时四信号混合召回** — 单文件 SQLite（`memory.db`）搭配内存多视图索引，融合代码感知 BM25、紧凑 `u32` 中文双字（CJK2）、双路线 Embedding（OpenAI 兼容 / Ollama API 或纯 Rust 本地 `potion-multilingual-128M` int8，无向量时无缝降级）与 2-hop 双时态实体图谱 PPR；自动注入受 6 道防过度个性化门控约束，同时提供 `memory_search` 与 `memory_trace_raw` 按需检索和原文核验。
- **可复用记忆底座与 Workbench 控制台** — 通过版本化 `memory.*@1` 插件服务供下游 Rust/Python 扩展（群聊记忆、陪伴、日程等）共享同一份记忆真相源，并内置 6 页签自托管 Workbench 管理界面（概览、记忆管理、画像 / Soul / Memo、四信号召回调试台、模型与 Embedding 配置、治理与导出）。

### 多平台消息通道（`astrcode-channels`）
- **开箱支持三类 IM 接入** — **Telegram Bot**（长轮询、可选流式输出与输入中状态）、**QQ OneBot v11**（NapCat / Lagrange / LLOneBot 反向或正向 WebSocket）与 **QQ 官方机器人**（Ed25519 验签 HTTP Webhook 或 WebSocket Gateway，覆盖 C2C 单聊、QQ 群与频道）。
- **安全路由与会话管理** — 默认 fail-closed 白名单（`allowedChatIds` / `allowedUserIds` / `allowedGroupIds` / `allowedOrigins`）、群聊 `@机器人` 与唤醒前缀门禁、Markdown 代码围栏感知分段回复、按来源串行 / 跨来源并发调度，以及内置通道命令（`/help`、`/sid`、`/new`、`/status`、`/fork`）。
- **记忆作用域联动与运维面板** — 启用 `astrcode.memory` 时自动通过 `memory.session.bind@1` 绑定作用域（私聊归入 `owner`，群聊/频道归入 `group:<umo>`），并提供 Workbench 控制台查看在线状态、管理会话绑定、审阅未授权来源与测试草稿凭据。

### 技能、网页检索、MCP 与原生编程能力
- **日常助理工具链** — 用 `future_task` 与 PrimaryNav 管理面板编排 5 字段 cron 或一次性定时任务（`astrcode-future-tasks`），用 `SKILL.md` 沉淀可复用工作流（`astrcode-skill`），通过常驻连接池接入 `stdio` / `http` MCP 工具生态（`astrcode-mcp`，含 `tool_search_tool` 延迟加载 Schema），使用带 SSRF 防护的 `web-search` / `fetch-url` 联网检索（`astrcode-web-tools`），并将多步任务委派给独立子 Agent（`astrcode-agent-tools`）。
- **随时切入完整本地开发** — 工作区读写、补丁、持久 Shell（`astrcode-coding`）、stdio LSP 代码导航与诊断（`astrcode-lsp`）、只读 `Plan` 与 `Code` 双模式切换（`astrcode-mode`）、结构化提问（`astrcode-ask-user`）、进度清单（`astrcode-todo-tool`）与 Token 预算目标自动续跑（`astrcode-goal`）——全部以纯 SDK 扩展交付，可按需启停、配置或替换。

## 快速开始

### 通过 npm 安装

提供 Linux、macOS、Windows（`x64` + `arm64`）预编译二进制：

```bash
npm i -g @whatevertogo/astrcode
```

包地址：[`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode)

### 从源码构建运行

1. 按下方[配置](#配置)创建 `~/.astrcode/config.toml`，并导出对应 API Key：

```bash
export DEEPSEEK_API_KEY="sk-..."   # 或 ANTHROPIC_API_KEY / OPENAI_API_KEY
```

2. 启动：

```bash
cargo run                          # 默认启动全屏交互式 TUI（等价于 `cargo run -- tui`）
cargo run -- exec "整理今天的笔记和待办事项"
cargo run -- server                # 启动 HTTP/SSE 与 WebSocket ACP 后端（默认 127.0.0.1:3847）
```

3. *（可选）* 在 `~/.astrcode/config.toml` 或 Web/桌面端 Workbench 中启用 Personal Agent 核心扩展（`astrcode.memory` 与 `astrcode-channels`），见[Personal Agent 扩展（记忆与通道）](#personal-agent-扩展记忆与通道)。

## 配置

| 路径 | 作用域 | 用途 |
|---|---|---|
| `~/.astrcode/config.toml` | 用户级 | LLM Profile/模型、权限规则、运行时参数、扩展启停与配置 |
| `<workspace>/.astrcode/config.toml` | 项目级 | 工作区配置覆盖（可选） |
| `~/.astrcode/mcp.json` | 用户级 | 全局 MCP 服务器（启动时后台预热） |
| `<workspace>/.astrcode/mcp.json` | 项目级 | 项目 MCP 服务器（默认关闭，设 `ASTRCODE_ENABLE_PROJECT_MCP=1` 启用） |
| `~/.astrcode/IDENTITY.md` | 用户级 | 自定义系统身份提示词（可选） |
| `AGENTS.md` / `CLAUDE.md` | 项目级 | 项目与子目录规则文件（同目录优先读取 `AGENTS.md`） |

完整字段说明见[配置指南](docs/configuration.md)。

### LLM Provider（`~/.astrcode/config.toml`）

建议用 `env:VAR_NAME` 引用环境变量，避免明文保存密钥。记忆巩固、画像编译等后台辅助模型可在对应扩展下单独配置（如 `[extensions."astrcode.memory"]`，默认复用当前会话模型）。Web / 桌面端也内置双栏「模型与提供商」设置工作台，支持远端 `/models` 拉取与连通性测试。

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

### Personal Agent 扩展（记忆与通道）

内置扩展除 `astrcode.memory` 与 `astrcode-channels` 默认关闭外，其余默认启用。可在 `~/.astrcode/config.toml` 中开启，或直接在 Web / 桌面端 Workbench 中热开关与配置：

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
allowedChatIds = ["123456789"]      # 除非显式设 allowAllChats = true，否则默认白名单拦截

[extensions.astrcode-channels.qq]
enabled = true
mode = "reverseWs"                  # 反向 WS 供 NapCat / Lagrange 连入（亦支持 "forwardWs"）
listenHost = "127.0.0.1"
listenPort = 6199
wsPath = "/ws"
accessTokenEnv = "QQ_ONEBOT_TOKEN"
allowedUserIds = ["123456789"]

[extensions.astrcode-web-tools.search]
provider = "deepseek"               # 默认 "duckduckgo"，可选 "brave" / "serper" / "deepseek"
deepseekApiKeyEnv = "DEEPSEEK_API_KEY"
```

QQ 官方机器人（`[extensions.astrcode-channels.qqOfficial]`）同样支持 `webhook` 与 `websocket` 双模式，完整参数见[配置指南](docs/configuration.md)。

### MCP 服务器（`~/.astrcode/mcp.json`）

支持 `stdio`（默认）与 `http` 两种传输方式。连接通过常驻池跨 turn 复用；全局配置在进程启动时预热，项目配置在打开会话时后台预热。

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

## 内置扩展

第一方扩展统一由 [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) 装配，在 workspace 内仅依赖 [`astrcode-extension-sdk`](crates/astrcode-extension-sdk)。

| 扩展 ID | Crate | 默认 | 功能说明 |
|---|---|---|---|
| `astrcode.memory` | `astrcode-extension-memory` | 关闭 | 多用户 SQLite 记忆引擎（`memory.db`），支持 `Soul`/`Profile`/`Semantic`/`Episodic`/`Reflective`/`Memo`、BM25 + CJK2 + API/本地 `potion-i8` 向量 + 双时态图谱召回、`memory.*@1` 服务及 6 页签 Workbench 控制台 |
| `astrcode-channels` | `astrcode-extension-channels` | 关闭 | 外部聊天通道桥接，支持 Telegram Bot、QQ（OneBot v11）与 QQ 官方机器人，含 UMO 会话路由、记忆作用域绑定与 Workbench 管理面板 |
| `astrcode-web-tools` | `astrcode-extension-web-tools` | 启用 | `web-search`（`duckduckgo` / `brave` / `serper` / `deepseek`）与 `fetch-url`（内置私网/本地地址 SSRF 拦截与抓取缓存） |
| `astrcode-future-tasks` | `astrcode-extension-future-tasks` | 启用 | 定时（5 字段 cron，支持 IANA 时区）与一次性任务调度（`future_task`）、SQLite WAL 存储与 PrimaryNav Workbench 管理面板 |
| `astrcode-skill` | `astrcode-builtin-extensions`（`skill`） | 启用 | `SKILL.md` 扫描索引、`Skill` 加载工具与动态斜杠命令注册 |
| `astrcode-mcp` | `astrcode-extension-mcp` | 启用 | MCP 客户端，支持常驻进程池、后台预热与 `tool_search_tool` 延迟按需加载 Schema |
| `astrcode-agent-tools` | `astrcode-builtin-extensions`（`agent_tools`） | 启用 | 子 Agent 派生（`agent`），支持 `forkContext`、`isolation="worktree"` 自动隔离回收、`outputSchema` 校验修复与 Agent 发现 |
| `astrcode-goal` | `astrcode-builtin-extensions`（`goal`） | 启用 | 会话目标管理（`/goal`）、非缓存 Token 预算与 `ContinueAfterStop` 自动续跑 |
| `astrcode-todo-tool` | `astrcode-builtin-extensions`（`todo_tool`） | 启用 | 会话任务进度管理（`todoWrite`），支持压缩前状态保留 |
| `astrcode-ask-user` | `astrcode-extension-ask-user` | 启用 | 结构化用户提问（`askUser`）与挂起状态恢复 |
| `astrcode-coding` | `astrcode-extension-coding` | 启用 | `read`、`read_tool_result`、`write`、`edit`、`patch`、`glob`、`grep`、`shell`、`shell_poll` 与会话级持久 `shell_session` |
| `astrcode-lsp` | `astrcode-extension-lsp` | 启用 | 基于 stdio 的 LSP 代码导航与诊断（`lsp`：定义、引用、悬停、文档/工作区符号、push/pull 诊断） |
| `astrcode-mode` | `astrcode-extension-mode` | 启用 | `Code` / `Plan` 模式切换（`/mode`、`Shift+Tab`、状态栏项）、只读工具门禁、退出自审门禁与计划文件持久化 |

## 架构

```text
          ┌──────────┐  ┌──────────────────────┐  ┌─────────────────┐
          │   TUI    │  │  Web / Tauri 前端    │  │   ACP 客户端    │
          │ (ratatui)│  │ React 19 + TypeScript│  │  (stdio / WS)   │
          └────┬─────┘  └──────────┬───────────┘  └────────┬────────┘
               │ 进程内直连        │ HTTP / SSE            │ ACP v1 JSON-RPC
               │                   │ / WS (/api/acp)       │ (stdio 或 WS)
               └─────────┬─────────┴───────────────────────┘
                   ┌─────┴──────┐
                   │astrcode-cli│  TUI / exec / server / daemon / acp 入口
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  Axum HTTP/SSE、WebSocket ACP（/api/acp）
                   │server      │  与 stdio ACP v1 协议网关
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  无传输层内核：SessionManager、
                   │runtime     │  TurnScheduler、ConfigManager、RuntimeEventBus
                   └─────┬──────┘
                         │
                   ┌─────┴───────┐
                   │astrcode-    │  Agent 循环：turn runner、工具管线、
                   │session      │  权限链、上下文压缩编排
                   └─────┬───────┘
             ┌───────────┼───────────┐
             │           │           │
    ┌────────┴───┐ ┌─────┴─────┐ ┌───┴──────────┐
    │ astrcode-ai│ │astrcode-  │ │ astrcode-    │
    │            │ │context    │ │ extensions   │
    │ Anthropic  │ │三层压缩   │ │HostRouter、  │
    │ OpenAI 兼容│ │与提示词   │ │类型化钩子与  │
    │ SSE + 重试 │ │组装       │ │S5R 3.0 宿主  │
    └────────────┘ └───────────┘ └──────┬───────┘
                                        │
                   ┌────────────────────┴──────────────────┐
                   │ 扩展层                                │
                   │ memory（SQLite + memory.*@1）         │
                   │ channels（Telegram · QQ · QQ 官机）   │
                   │ future-tasks · web-tools · skill · mcp│
                   │ agent-tools · coding · lsp · mode     │
                   │ ask-user · goal · todo-tool           │
                   │ S5R 3.0 子进程（Rust / Python）       │
                   └───────────────────────────────────────┘
        ┌────────────────────────────────────────────┐
        │                共享基础层                  │
        │ infra · core · session-projection          │
        │ storage（JSONL v3 + SQLite WAL）· protocol │
        └────────────────────────────────────────────┘
```

## Workspace 与 Crate

Cargo workspace 包含 [`crates/`](crates/) 下 **27 个 crate** 与桌面壳 [`src-tauri/`](src-tauri/)（共 **28 个成员**），由 [`scripts/check-deps.py`](scripts/check-deps.py) 强制执行 8 层单向依赖检查。仓库同时在 [`sdks/python/`](sdks/python/) 提供零第三方依赖的 Python S5R 3.0 扩展 SDK（`astrcode-s5r`，Python ≥ 3.10）。

| 层级 | Crate | 职责边界 |
|---|---|---|
| **L1 基础设施与根契约** | [`astrcode-infra`](crates/astrcode-infra) | 进程目录原语（`paths`）、原子写盘（`fs`）、共享 daemon 双锁/租约（`daemon`）与可选 `tracing` 日志初始化 |
| | [`astrcode-core`](crates/astrcode-core) | 领域事件、配置解析与 `provider_catalog`、工具与权限契约、`hooks` 与 `runtime_ports` |
| **L2 纯投影原语** | [`astrcode-session-projection`](crates/astrcode-session-projection) | 无 I/O 的持久化事件 reducer 与 `SessionReadModel` |
| **L3 基础服务** | [`astrcode-ai`](crates/astrcode-ai) | Anthropic 与 OpenAI 兼容 Provider、严格工具 Schema 编译、SSE 流式解码与重试 |
| | [`astrcode-context`](crates/astrcode-context) | 系统提示词组装、动态规则发现、Token 预算门控与三层上下文压缩 |
| | [`astrcode-storage`](crates/astrcode-storage) | JSONL v3 事件日志、SQLite WAL + FTS5 会话索引、zstd 冷数据与大工具结果存储、原子配置写入 |
| | [`astrcode-extension-sdk`](crates/astrcode-extension-sdk) | 扩展作者公开 API、按能力裁剪的宿主客户端与跨边界操作契约 |
| | [`astrcode-s5r-runtime`](crates/astrcode-s5r-runtime) | S5R 3.0 长度前缀帧编解码、握手状态机与多路复用异步 I/O 驱动 |
| **L4 引擎、协议与具体扩展** | [`astrcode-protocol`](crates/astrcode-protocol) | HTTP/SSE DTO 与前端 TypeScript 线缆类型生成（`ts-rs`） |
| | [`astrcode-session`](crates/astrcode-session) | Turn 循环、并行/串行工具管线、权限审批链与压缩持久化 |
| | [`astrcode-extensions`](crates/astrcode-extensions) | 扩展生命周期、Generation 发布、Hook 调度、`HostRouter` 与 S5R 子进程加载 |
| | [`astrcode-extension-worker`](crates/astrcode-extension-worker) | 承载进程外 Rust 扩展的 S5R 3.0 stdio worker 运行时 |
| | [`astrcode-builtin-extensions`](crates/astrcode-builtin-extensions) | 4 个轻量纯 SDK 内置扩展：`agent_tools`、`goal`、`skill`、`todo_tool` |
| | `astrcode-extension-*` | 9 个独立纯 SDK 扩展 crate：[`memory`](crates/astrcode-extension-memory)、[`channels`](crates/astrcode-extension-channels)、[`future-tasks`](crates/astrcode-extension-future-tasks)、[`web-tools`](crates/astrcode-extension-web-tools)、[`mcp`](crates/astrcode-extension-mcp)、[`coding`](crates/astrcode-extension-coding)、[`lsp`](crates/astrcode-extension-lsp)、[`mode`](crates/astrcode-extension-mode)、[`ask-user`](crates/astrcode-extension-ask-user) |
| **L5 内置扩展组合** | [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) | 组合根：按 feature 链接全部 13 个第一方扩展并统一校验配置 |
| **L6 应用内核** | [`astrcode-runtime`](crates/astrcode-runtime) | 无传输层内核：`SessionManager`、`TurnScheduler`、`ConfigManager`、`SessionCommandService`、`RuntimeEventBus`、`WorkspaceService` |
| **L7 协议网关** | [`astrcode-server`](crates/astrcode-server) | Axum HTTP/SSE 服务、SQLite 物化时间线、共享 daemon 协调、WebSocket ACP（`/api/acp`）与 stdio ACP v1 网关 |
| **L8 入口与评测** | [`astrcode-cli`](crates/astrcode-cli) | `astrcode` 主程序：全屏交互式 TUI、`exec`、`server`、`daemon`、`acp`、`version` |
| | [`src-tauri/`](src-tauri) | `astrcode-desktop` Tauri v2 桌面壳、系统托盘、共享 daemon 复用/拉起与 WebSocket 租约、单实例协调 |
| | [`astrcode-eval`](crates/astrcode-eval) | SWE-bench / 任务评测运行器与零网络内部性能基准套件 |

## 核心设计

### 事件溯源存储与只读投影
- **事实与信号分离** — 持久化事实（`DurableEvent`）追加写入会话级 JSONL v3 日志，瞬态流式信号（`LiveEvent`）不落盘，经单会话 `SessionEventSink` 有界 FIFO 严格定序。
- **零拷贝读快照** — 存储层持有进程内唯一可变 `SessionReadModel`，对外通过 `Arc<SessionReadModel>` 共享不可变快照；会话分叉（fork）通过重放指定序号前缀并携带真实 Token 用量锚点完成。
- **派生索引、物化时间线与冷数据外置** — 可重建的 SQLite WAL 数据库加速会话列表、FTS5 全文检索与对话时间线分页，损坏或缺失时自动回退并从 JSONL 重建；超长工具输出与回收站冷日志外置落盘并采用 zstd 压缩。

### Agent 循环与工具管线
- **解耦的线性阶段** — `astrcode-session` 仅面向 `astrcode-core::runtime_ports` 运行，不耦合具体扩展：上下文检查 → `ProviderRequestChain` 请求组装 → SSE 流接收 → 工具批次执行 → 循环或收口。
- **并发与权限受控执行** — `ToolPipeline` 自动修复格式破损的工具 JSON 参数，执行 `PreToolUse` 与工作区路径权限链；只读工具走 `JoinSet` 并行批次（上限 5 并发），写入/进程工具先刷空批次再串行执行，超预算输出自动转存会话级 Artifact。

### 三层上下文压缩与缓存命中
1. **无 LLM 微压缩** — 通过粘性 watermark 对早期超大工具输出做头尾预览裁剪，并卸载较早的内联图片（保留最近 6 张），不改写前缀、不击穿 KV Cache。
2. **共享缓存前缀的 LLM 压缩** — 接近模型窗口约 83.5% 时，直接基于当前对话前缀发起摘要以复用 Provider KV Cache；已有摘要时做增量合并，经 `PreCompact` / `PostCompact` 保留最近读取文件、Todo、编码与记忆上下文，LLM 失败时熔断并降级为规则摘要。
3. **溢出反应式恢复** — 遇到 `PromptTooLong` 时切换归一化转录并逐轮丢弃最早历史重试。
- **提示词与动态规则** — 固定顺序组装：前半段 `Identity → System → Task Guidelines → Communication` 作为冻结稳定前缀命中缓存，后接 `Environment → User Rules → Project Rules → Tool Summary → 扩展段 → Additional Instructions`。启动时向上查找 `AGENTS.md`（回退 `CLAUDE.md`），工具访问工作区子目录时按会话一次性动态注入嵌套规则文件。

### 扩展系统与 S5R 3.0
- **统一作者模型** — 进程内扩展与外部子进程扩展共用 `Extension` / `Registrar` 抽象；进程外 S5R 3.0 扩展通过长度前缀帧在 stdio 上通信（Rust 使用 `astrcode-extension-worker`，Python 使用 [`sdks/python`](sdks/python)）。
- **能力门控与状态隔离** — 扩展在 Manifest 声明所需能力，所有 `astrcode.*` 调用经 `HostRouter` 鉴权；会话级状态隔离在 `<session>/extension_data/<extension-id>/`。
- **类型化 Hook、跨插件服务与 Workbench UI** — 区分 `Blocking` / `Advisory` / `NonBlocking` 模式，提供单步生效的 `ProviderRequestChain` 请求改写链、`ProviderRequestError` 错误重试恢复、三类决策钩子（`continue_after_stop`、`user_message_envelope`、`provider_request_error`），以及版本化跨插件服务（如 `memory.*@1`）、鉴权 HTTP 路由、沙箱 Workbench Webview（CSP + `postMessage` 桥接）、快捷键与状态栏项。

## 运行模式与 TUI 参考

| 模式 | 命令 | 说明 |
|---|---|---|
| **TUI** | `cargo run` 或 `cargo run -- tui [--yolo \| --manual]` | 全屏交互式终端界面（默认子命令） |
| **Exec** | `cargo run -- exec "提示词" [--jsonl] [--timeout 600]` | 无头单次执行（支持 `--yolo` / `--manual`） |
| **Server** | `cargo run -- server [--addr 127.0.0.1:3847] [--auto-shutdown]` | Axum HTTP/SSE 后端与 WebSocket ACP（`GET /api/acp`），支持租约空闲自动停服 |
| **Daemon** | `cargo run -- daemon <status\|start\|stop\|install\|uninstall>` | 管理共享后台常驻服务（`systemd --user` / `LaunchAgent` / Windows 启动项） |
| **ACP** | `cargo run -- acp` | ACP v1 JSON-RPC stdio 适配器（支持 `loadSession`、`list`/`load`/`resume`/`close`/`delete`、图片与内嵌上下文） |
| **Web** | `cd frontend && npm ci && npm run dev` | 浏览器前端（经 HTTP/SSE 连接后端，含记忆、通道与定时任务 Workbench 面板） |
| **Desktop** | `cd frontend && npm ci && npm run tauri:dev` | Tauri v2 桌面端（复用或拉起共享后台 daemon 并持 WebSocket 租约，支持系统托盘） |
| **Eval** | `cargo run -p astrcode-eval --` | 任务与 SWE-bench 评测运行器 |
| **Internal Bench** | `cargo run --release -p astrcode-eval -- --internal-bench` | 零网络内部性能基准（生成 `target/astrcode-bench/report.html`） |

### TUI 快捷键与斜杠命令

| 按键 | 功能 | 命令 | 说明 |
|---|---|---|---|
| `Enter` | 提交输入 / 确认面板选择 | `/new` | 新建会话 |
| `Shift+Enter` / `Alt+Enter` | 插入换行 | `/resume [id]` | 打开会话选择器或按 ID 恢复 |
| `Ctrl+P` | 打开命令面板（Command Palette） | `/fork` | 将当前会话分叉到新分支 |
| `Ctrl+R` | 搜索并恢复历史会话 | `/model` | 切换当前会话或全局默认模型 |
| `Ctrl+O` / 点击卡片 | 折叠或展开最新工具卡片（点击可切换单个卡片） | `/compact [turns]` | 手动压缩当前会话上下文 |
| `Ctrl+T` | 切换思考块显示模式 | `/recap` | 生成当前进展与下一步简报 |
| `F2` / `Ctrl+L` / `?` | 打开设置 / 清空本地视口 / 快捷键帮助 | `/mode [code\|plan]` | 切换 Code / Plan 运行模式 |
| `PageUp` / `PageDown` / 滚轮 | 滚动对话记录（`Ctrl+Home`/`End` 跳至首尾） | `/goal ...` | 管理会话目标与 Token 预算 |
| `Ctrl+V` / `Alt+V` | 粘贴剪贴板图片作为附件 | `/theme` / `/tools` / `/thinking` | 切换明暗主题、工具卡片密度或思考展示 |
| `@path` | 自动补全工作区文件引用 | `/settings` | 打开视图与交互设置弹窗 |
| `Tab` / `Shift+Tab` | 补全斜杠命令 / 触发扩展快捷键 | `/copy` / `/clear` | 复制最新回复 / 清空本地视口 |
| `Ctrl+A`/`E`/`U`/`K`/`W` | 输入框行首行尾与词删除编辑 | `/help` / `/quit`（`/exit`） | 查看快捷键帮助 / 退出 TUI |
| `Esc` / `Ctrl+C`（连按两次） | 中断回复或关闭弹窗 / 退出 | *扩展与技能命令* | 运行时动态扫描注册 |

## 延伸阅读

| 文档 | 内容 |
|---|---|
| [持久化记忆基础设施](docs/architecture/personal-agent-memory-infrastructure.md) | 多用户 SQLite 记忆模型、四信号混合召回与 `memory.*@1` 插件服务 |
| [配置指南](docs/configuration.md) | `config.toml` 全字段、权限门控、MCP、记忆与通道配置说明 |
| [架构设计](docs/architecture.md) | 系统分层、Agent 循环、提示词管线与运行时数据流 |
| [Crate 指南](docs/crates.md) | 各 crate 模块划分、架构不变量与依赖边界 |
| [扩展系统](docs/extension-system.md) | 内置扩展、S5R 子进程扩展与宿主能力矩阵 |
| [跨插件服务架构](docs/architecture/extension-services.md) | 版本化跨插件服务契约与调用方身份鉴权 |
| [扩展 Hook 矩阵](docs/extension-hook-matrix.md) | Hook 分类、执行模式、决策钩子与能力鉴权规则 |
| [扩展作者指南](docs/extension-author-guide.md) | S5R 3.0 扩展开发入门（附 [Python SDK 说明](sdks/python/README.md)） |
| [S5R 协议规范](docs/s5r-protocol.md) | S5R 3.0 帧格式、握手流程与线缆契约 |
| [会话持久化与事件管线](docs/architecture/session-persistence-and-event-pipeline.md) | Durable/Live 排序边界、`SessionEventSink` 与读模型不变量 |
| [内部性能评测](docs/internal-benchmarks.md) | 六条用户路径赛道、17 机型跨机缩放报告与 CI 预算门禁 |
| [发布指南](docs/release.md) | 版本同步、发布工作流、GitHub Release 与 npm 分发 |

## 发行

每次发布标签会自动使用固定 stable Rust 工具链与 `--locked` 构建 6 个平台 CLI 二进制（Linux、macOS、Windows `x86_64` + `aarch64`）与 4 个平台桌面安装包（Linux/Windows `x86_64`、macOS `x86_64` + `aarch64`），并发布至 GitHub Releases 与 [`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode)。发版采用 Release PR 模式：`Prepare Release PR` 工作流在确认 `main` CI 全绿后按提交语义计算版本号、同步 Cargo/npm/前端元数据并通过 `git-cliff` 更新 `CHANGELOG.md`，审核合并后自动打 tag 并触发 `Release` 发布。详见[发布指南](docs/release.md)。

## 致谢

- **[Claude Code](https://docs.anthropic.com/en/docs/claude-code)** — 工具执行管线、系统提示词结构与上下文压缩设计。
- **[AstrBot](https://github.com/AstrBotDevs/AstrBot)** — 多平台个人 Agent 通道路由（UMO）、插件管理卡片与双栏模型/提供商工作台灵感来源。
- **[OpenCode](https://github.com/anomalyco/opencode)** — HTTP/SSE 前后端解耦思路。
- **[Codex CLI](https://github.com/openai/codex)** — 终端输入交互与目标驱动续跑模式。
- **[DeepSeek Harness（`dsh`）](https://github.com/deepseek-ai/deepseek-harness)** — 零网络内部性能基准套件（`astrcode-eval --internal-bench` 与前端流式重连压测），含子进程隔离、17 机型跨机缩放模型、交互式 HTML 报告、22 分位真实会话语料分布、不变量门禁及六条后端工作负载，移植自 DeepSeek Harness（`benchmarks/`，MIT License）。

## License

AGPL-3.0-only
