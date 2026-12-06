# AstrCode

**[English](README.md) | 中文**

**BE PI OR BETTER THAN PI**  
*受 Claude Code、Codex、OpenCode 和 Pi 启发 — 但用 Rust 原生构建*

| 界面 | 预览 |
|------|------|
| **CLI（TUI）** | <img width="1210" height="924" alt="astrcode TUI screenshot" src="https://github.com/user-attachments/assets/55259723-9bd7-4a1a-a74e-1e799ece2eed" /> |
| **Web / 桌面端** | <img width="1197" height="805" alt="image" src="https://github.com/user-attachments/assets/9c8d96e1-61df-4e3e-8139-34a8b1b3aaef" /> |

用 Rust 从零构建的 AI 编程助手平台。

AstrCode 是一个由 Rust workspace 与 React + TypeScript 前端组成的全栈 AI 编程助手。包含带工具执行的 Agent 循环、基于 SSE 流式传输的多 Provider LLM 层（Anthropic 与 OpenAI 兼容 Provider）、面向内置扩展与磁盘 IPC 子进程扩展的类型化作者接口（后台预热、健康检查、启动阶段事件通道）、MCP 常驻进程池（跨 turn 复用长连接）、内置 Web 搜索与 URL 抓取工具、带自动压缩的上下文窗口管理、评测框架，以及多种交互方式：终端 TUI、Web 前端、Tauri 桌面应用、HTTP/SSE API 和 ACP（Agent Client Protocol）适配器。

## 目录

- [安装](#安装)
- [配置（首次运行前推荐）](#配置首次运行前推荐)
- [快速开始](#快速开始)
- [架构](#架构)
- [Crate 一览](#crate-一览)
- [核心设计](#核心设计)
- [运行模式](#运行模式)
- [延伸阅读](#延伸阅读)
- [发行](#发行)
- [致谢](#致谢)
- [License](#license)

## 安装

### NPM 包

```bash
npm i @whatevertogo/astrcode
```

`@whatevertogo/astrcode` npm 包提供了 Linux、macOS 和 Windows（x64 + arm64）的预编译二进制文件。安装后，`astrcode` 命令将全局可用。

**包地址**：[`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode)

### 从源代码构建

参见下方的[快速开始](#快速开始)。

## 配置（首次运行前推荐）

AstrCode 需要配置 LLM Provider 和 API Key 才能正常运行。建议在首次运行前完成以下配置。

### 配置文件位置

| 文件 | 路径 | 用途 |
|---|---|---|
| 主配置 | `~/.astrcode/config.toml` | LLM Provider、模型、运行时参数 |
| 项目配置 | `<workspace>/.astrcode/config.toml` | 项目级覆盖（可选） |
| 全局 MCP | `~/.astrcode/mcp.json` | MCP 服务器配置 |
| 项目 MCP | `<workspace>/.astrcode/mcp.json` | 项目级 MCP 配置（默认关闭，需设置 `ASTRCODE_ENABLE_PROJECT_MCP=1` 启用） |

### LLM Provider 配置

`~/.astrcode/config.toml` 示例：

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

**API 密钥说明**：推荐使用 `apiKey = "env:VARIABLE_NAME"` 引用环境变量，而非直接在配置文件中写入密钥。

请先设置对应的环境变量：

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
export OPENAI_API_KEY="sk-..."
export DEEPSEEK_API_KEY="sk-..."
```

### MCP 服务器配置

`~/.astrcode/mcp.json` 用于注册外部 MCP 工具服务器，支持 stdio（子进程）和 HTTP 两种传输方式：

**Stdio 示例：**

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

**HTTP 示例：**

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

字段说明：

| 字段 | 必填 | 说明 |
|---|---|---|
| `command` | 是（stdio） | 启动 MCP 服务器的命令 |
| `args` | 否 | 命令行参数数组 |
| `env` | 否 | 传递给进程的环境变量 |
| `cwd` | 否 | 工作目录（项目级配置中会校验在工作区内） |
| `type` | 否 | 传输类型：`"stdio"`（默认）或 `"http"` |
| `url` | 是（http） | MCP 服务器的 HTTP 端点 |
| `headers` | 否 | MCP 端点的自定义 HTTP 头 |

MCP 服务器在扩展初始化时启动，通过长连接进程池跨 turn 复用。全局服务器（`~/.astrcode/mcp.json`）在启动时预热；项目级服务器（`<workspace>/.astrcode/mcp.json`，默认关闭，需设置 `ASTRCODE_ENABLE_PROJECT_MCP=1` 启用）在会话创建或恢复时后台预热。仅当后台预热尚未完成时，首个 turn 才会同步等待一次。

### 扩展配置

可通过 `~/.astrcode/config.toml` 的 `runtime.extensionStates` 启用或禁用扩展。默认情况下，除 `memory` 与 `channels` 外均启用。完整字段见 [配置指南](docs/configuration.md)。

```toml
version = "1"

[runtime.extensionStates]
"astrcode.memory" = true
"astrcode-channels" = true
```

要启用 memory 扩展，在 `runtime.extensionStates` 中设置 `"astrcode.memory" = true`。
要启用 channels 扩展，设置 `"astrcode-channels" = true`，并在 `extensions` 中配置 Telegram 通道。
Telegram 通道配置位于 `extensions.astrcode-channels.telegram`；除非显式设置
`allowAllChats = true`，否则应填写 `allowedChatIds` 白名单。

```toml
[extensions.astrcode-channels.telegram]
enabled = true
botTokenEnv = "TELEGRAM_BOT_TOKEN"
allowedChatIds = ["123456789"]
```

### 内置扩展一览

第一方扩展由 [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) 统一注册；新扩展开发应依赖 [`astrcode-extension-sdk`](crates/astrcode-extension-sdk)，而非直接耦合宿主内部 crate。

| 扩展 | Crate | 说明 |
|---|---|---|
| **Coding** | `astrcode-extension-coding` | 10 个第一方工作区与受监管 shell 工具（`read`、`read_tool_result`、`write`、`edit`、`patch`、`glob`、`grep`、`shell`、`shell_poll`、`shell_session`） |
| **LSP** | `astrcode-extension-lsp` | 纯 SDK 语言服务器代码智能工具（`lsp`：definition、references、hover、documentSymbol、workspaceSymbol、diagnostics） |
| **Agent Tools** | `astrcode-builtin-extensions`（`agent_tools`） | 子 Agent 委派、Agent 发现 |
| **MCP** | `astrcode-extension-mcp` | MCP 协议客户端（常驻进程池、后台预热、并发合并） |
| **Skill** | `astrcode-builtin-extensions`（`skill`） | 斜杠命令技能发现与调度 |
| **Session Commands** | `astrcode-builtin-extensions`（`session_commands`） | 声明式 `/compact` 与 `/model` 宿主会话命令 |
| **Todo Tool** | `astrcode-builtin-extensions`（`todo_tool`） | 进度追踪 Todo 工具 |
| **Mode** | `astrcode-builtin-extensions`（`mode`） | Agent 运行模式切换（Code / Plan），含 Exit Gate、计划 Artifact 持久化、快捷键与状态栏注册 |
| **Ask User** | `astrcode-builtin-extensions`（`ask_user`） | 结构化用户交互提问（`askUser`）与挂起状态恢复 |
| **Goal** | `astrcode-builtin-extensions`（`goal`） | Codex 风格会话目标、Token 预算、自动延续 |
| **Memory** | `astrcode-extension-memory` | 项目作用域的 Markdown 记忆存储（默认关闭） |
| **Channels** | `astrcode-extension-channels` | Telegram 通道桥接，可从外部聊天使用 AstrCode（默认关闭） |
| **Web Tools** | `astrcode-extension-web-tools` | 内置 `web-search` 与 `fetch-url` 工具（默认 DuckDuckGo；可选 Brave/Serper/DeepSeek） |

Web Tools 默认使用 DuckDuckGo。以下配置会切换到 DeepSeek，成功返回非空结果的搜索按次计费。

```toml
[extensions.astrcode-web-tools.search]
provider = "deepseek"
deepseekApiKeyEnv = "DEEPSEEK_API_KEY"
```

完整选项见[配置指南](docs/configuration.md#83-astrcode-web-tools)。

## 快速开始

```bash
# 1. 构建
cargo build

# 2. 创建配置目录和配置文件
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

# 3. 设置 API 密钥环境变量
export OPENAI_API_KEY="your-api-key-here"

# 4. 运行交互式终端 UI
cargo run -- tui

# 无头单次执行
cargo run -- exec "解释一下 agent loop 的架构"

# HTTP/SSE 服务器
cargo run -- server

# Web 前端（开发服务器）
cd frontend && npm ci && npm run dev

# Tauri 桌面应用（开发模式）
cd frontend && npm ci && npm run tauri:dev

# 独立评测框架
cargo run -p astrcode-eval --
```

## 配置

AstrCode 使用存储在 `~/.astrcode/config.toml` 的 TOML 配置系统。配置支持多个 LLM Provider、模型选择、运行时行为调优和项目级覆盖。

**主要配置特性：**
- 多 Provider 支持（Anthropic 与 OpenAI 兼容 Provider）
- 独立的小模型配置供扩展使用（如记忆提取）
- 通过 `.astrcode/config.toml` 进行项目级配置覆盖
- API 密钥的环境变量替换（`env:VAR_NAME`）
- 运行时行为调优（超时、重试、压缩、Agent 限制）
- 压缩熔断器与可选的预测性压缩

详细的配置文档请参阅[配置指南](docs/configuration.md)。

## 架构

```
          ┌──────────┐  ┌───────────────────────┐  ┌───────────┐
          │   TUI    │  │  Web / Tauri 前端      │  │ ACP 客户端 │
          │ (ratatui)│  │  React 19 + TypeScript │  │  (stdio)  │
          └────┬─────┘  └────────┬──────────────┘  └─────┬─────┘
               │ 进程内直连       │ HTTP / SSE            │ ACP JSON-RPC
               │                 │                       │ over stdio
               └────────┬────────┘───────────────────────┘
                   ┌─────┴──────┐
                   │astrcode-cli│  TUI / exec / server / acp 启动器
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  HTTP/SSE（Axum）、stdio JSON-RPC、
                   │server      │  ACP 协议网关、ServerEventBus
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  无传输层应用内核：SessionManager、
                   │runtime     │  TurnScheduler、ConfigManager、RuntimeEventBus
                   └─────┬──────┘
                         │
                   ┌─────┴───────┐
                   │astrcode-    │  Agent 循环核心：turn runner、工具管线
                   │session      │  LLM 流消费、上下文压缩编排
                   └─────┬───────┘
             ┌───────────┼───────────┐
             │           │           │
    ┌────────┴───┐ ┌─────┴─────┐ ┌───┴──────────┐
    │ astrcode-ai│ │astrcode-  │ │ astrcode-    │
    │            │ │context    │ │ extensions   │
    │ Anthropic  │ │Token 预算  │ │Host 运行时    │
    │ OpenAI     │ │与上下文    │ │钩子 + S5R    │
    │ 兼容协议   │ │压缩       │ │能力门控      │
    │ SSE + 重试  │ │           │ │              │
    └────────────┘ └───────────┘ └──────┬───────┘
                                      │
                   ┌──────────────────┴─────────┐
                   │ 扩展层                       │
                   │ bundled-extensions          │
                   │ builtin-extensions（7 模块） │
                   │ coding · mcp · memory       │
                   │ channels · web-tools + IPC  │
                   └────────────────────────────┘
        ┌─────────────────────────────────────┐
        │              共享基础层               │
        │ infra · core · session-projection   │
        │ storage · protocol                  │
        └─────────────────────────────────────┘
```

## Crate 一览

Cargo workspace 在 [`crates/`](crates/) 下包含 **23 个 crate**，另有 [`src-tauri/`](src-tauri/) 作为桌面壳（workspace 共 **24 个成员**）。按 [`scripts/check-deps.py`](scripts/check-deps.py) 强制约束的 8 层架构组织如下（详见[架构设计](docs/architecture.md)与[Crate 指南](docs/crates.md)）。

### L1：基础设施与根契约层（Foundation）

| Crate | 说明 |
|---|---|
| [`astrcode-infra`](crates/astrcode-infra) | 进程级目录路径原语（`paths`）与可选 `log` feature 日志初始化 |
| [`astrcode-core`](crates/astrcode-core) | 共享领域契约、完整配置解析与 `provider_catalog`、`hooks` 与 `runtime_ports`、`transport`、`command` |

### L2：基础原语层（Primitives）

| Crate | 说明 |
|---|---|
| [`astrcode-session-projection`](crates/astrcode-session-projection) | 纯 durable-event reducer 与 session read model |

### L3：基础服务层（Services）

| Crate | 说明 |
|---|---|
| [`astrcode-ai`](crates/astrcode-ai) | 多 Provider LLM 层（Anthropic 与 OpenAI 兼容 Provider）、SSE 流式与重试 |
| [`astrcode-context`](crates/astrcode-context) | Token 估算、上下文窗口预算、自动压缩与提示词引擎 |
| [`astrcode-storage`](crates/astrcode-storage) | JSONL 事件日志、快照、配置持久化与文件锁 |
| [`astrcode-extension-sdk`](crates/astrcode-extension-sdk) | 纯扩展作者与宿主域 API，以及共享的跨边界 Host operation 契约 |
| [`astrcode-s5r-runtime`](crates/astrcode-s5r-runtime) | S5R 3.0 子进程线缆帧、manifest/协议消息、hook/plan DTO、Peer 状态机与多路复用 I/O driver |

### L4：领域引擎、线协议与具体扩展层（Engines, Wire Contracts & Extensions）

| Crate | 说明 |
|---|---|
| [`astrcode-protocol`](crates/astrcode-protocol) | JSON-RPC 2.0 线协议类型、命令、事件与 HTTP/UI DTO |
| [`astrcode-session`](crates/astrcode-session) | 面向 `astrcode-core::runtime_ports` 执行的 Agent 循环：turn runner、工具管线、LLM 流与压缩编排 |
| [`astrcode-extensions`](crates/astrcode-extensions) | 宿主侧扩展生命周期、钩子分发、能力门控与磁盘 IPC 加载 |
| [`astrcode-extension-worker`](crates/astrcode-extension-worker) | S5R 子进程 worker 运行时，通过 stdio 承载 `astrcode-extension-sdk` 的 `Extension` 实现 |
| [`astrcode-builtin-extensions`](crates/astrcode-builtin-extensions) | 合并 7 个轻量纯 SDK 内置扩展模块（`agent_tools`、`ask_user`、`goal`、`mode`、`session_commands`、`skill`、`todo_tool`） |
| [`astrcode-extension-coding`](crates/astrcode-extension-coding) | 只通过 SDK Host 能力实现的 10 个第一方工具：read、read_tool_result、write、edit、patch、glob、grep、shell、shell_poll、shell_session |
| [`astrcode-extension-lsp`](crates/astrcode-extension-lsp) | 纯 SDK LSP 代码智能客户端（`lsp`：定义跳转、引用查找、类型悬停、符号大纲与诊断） |
| [`astrcode-extension-mcp`](crates/astrcode-extension-mcp) | MCP 客户端：stdio/HTTP 传输、常驻进程池、预热与健康检查 |
| [`astrcode-extension-memory`](crates/astrcode-extension-memory) | 项目作用域 Markdown 记忆（默认关闭） |
| [`astrcode-extension-channels`](crates/astrcode-extension-channels) | Telegram 通道桥接（默认关闭） |
| [`astrcode-extension-web-tools`](crates/astrcode-extension-web-tools) | Web 搜索与 URL 抓取工具（含 SSRF 防护与抓取缓存） |

### L5：内置扩展组合层（Bundled Extensions）

| Crate | 说明 |
|---|---|
| [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) | 组合根：按配置与 feature 注册全部第一方扩展 |

### L6：应用内核层（Application Kernel）

| Crate | 说明 |
|---|---|
| [`astrcode-runtime`](crates/astrcode-runtime) | 无传输层应用内核：`bootstrap`、`config_manager`、`session_manager`、`turn_scheduler`、`child_session`、`session_operations`、`session_command_service`、`runtime_event_bus` |

### L7：协议网关层（Protocol Gateway）

| Crate | 说明 |
|---|---|
| [`astrcode-server`](crates/astrcode-server) | 基于 `astrcode-runtime` 的 Axum HTTP/SSE、stdio JSON-RPC 与 ACP 协议网关 |

### L8：入口与评测层（Entrypoints）

| Crate | 说明 |
|---|---|
| [`astrcode-cli`](crates/astrcode-cli) | CLI 入口：进程内直连 TUI（ratatui）、无头 exec、server 与 ACP 启动器 |
| [`src-tauri/`](src-tauri) | `astrcode-desktop` Tauri v2 桌面壳：sidecar 管理、单实例协调与原生对话框 |
| [`astrcode-eval`](crates/astrcode-eval) | 独立 `astrcode-eval` 评测与 SWE-bench 运行器：HTTP 服务器控制、事件日志指标与结构化报告 |

## 核心设计

### Agent 循环

Agent 循环（`astrcode-session`）采用分阶段流水线模式：

1. **准备上下文** — 检查 token 预算，必要时触发自动压缩
2. **构建 Provider 请求** — 分发钩子、组装消息、收集工具（MCP 工具从预热缓存读取，延迟工具通过 `tool_search_tool` 激活）
3. **流式接收 LLM 响应** — SSE 解析、UTF-8 安全解码、事件累积
4. **执行工具** — 并行批量执行，支持 pre/post 钩子，结果持久化
5. **循环或返回** — 有工具调用则回到步骤 1；纯文本回复则终止

Agent 支持运行模式切换（Code / Plan）。Plan 模式下只暴露只读工具和计划管理工具，通过 Exit Gate（自审清单 + 必填 heading 校验）控制退出条件，计划 Artifact 持久化到 `<session>/extension_data/astrcode-mode/plan/plan.md`。模式指令通过 `BeforeProviderRequest` 注入，不影响 system prompt 的 KV 缓存。

`ToolPipeline` 结构体负责工具预处理、并行调度和结果持久化。`SharedTurnContext` 携带会话级标识。`consume_llm_stream` 返回 `StreamOutcome` 枚举（`Complete` | `ToolCalls`），让循环体读起来是一组线性排列的命名阶段。

### LLM Provider 层

`astrcode-ai` 支持 Anthropic 原生 Messages API，以及 OpenAI 兼容的 Chat Completions 和 Responses API。核心组件：

- **`Utf8StreamDecoder`** — 跨 TCP chunk 处理多字节 UTF-8 边界和坏字节恢复
- **`SseLineReader`** — 通用 SSE 行缓冲（可供所有 Provider 复用）
- **`RetryPolicy`** — 针对 429/5xx 错误的指数退避重试（带抖动）

### 上下文窗口管理

当对话历史接近模型上下文限制的 83.5% 时，`astrcode-context` 触发自动压缩：

1. 默认使用 LLM 生成结构化 9 段摘要（自动压缩和手动压缩均走此路径）
2. LLM 调用失败（网络错误、解析错误、超时等）时自动降级为确定性规则摘要
3. 压缩熔断器在 LLM 连续失败后临时跳过自动压缩，冷却时间可配置
4. 可选的预测性压缩根据 turn token 增长估算，在超出上下文窗口前提前压缩
5. 压缩结果通过 CAS 冲突检测持久化，并发写入会安全失败而非污染历史
6. 压缩记录持久化为快照，用于调试
7. 压缩后自动恢复最近读取的文件和 Agent/Skill/Tool 状态
8. **增量压缩** — 已有摘要时，新压缩会合并新信息而非从头重写

### 工具执行

工具以并行批量方式执行（最多 5 个并发）。执行管线：

1. **预处理** — 解析 JSON 参数（支持修复格式不正确的 LLM 输出）、检查可见性、分发 `PreToolUse` 钩子
2. **执行** — 通过 `JoinSet` 并行批量执行，串行工具会先刷新当前批次
3. **提交** — 对已完成执行分发 `PostToolUse` 钩子、持久化大结果、执行消息字符预算，并分别发射完成 / 失败 / 取消事件

大型工具结果自动持久化到磁盘，替换为预览摘要以保持在消息字符预算内。每个工具声明执行模式：只读工具（glob/grep/read）标记为 Parallel，写入工具（edit/write/shell）标记为 Sequential。

### 扩展系统

扩展系统（`astrcode-extensions`）是架构核心支柱，而非附属功能：

- **Extension trait** — 每个扩展声明钩子订阅、贡献工具和斜杠命令、处理生命周期事件
- **扩展作者入口** — 内置扩展与磁盘 S5R 扩展统一实现 `astrcode-extension-sdk` 的 `Extension` 与 `Registrar` 契约，不耦合宿主内部 crate；磁盘扩展通过 `astrcode-extension-worker::run_stdio` 运行在 stdio 上
- **能力声明** — 内置扩展通过 `Extension::manifest()` 声明；磁盘 IPC 扩展在 `extension/initialize` 的 `capabilities` 中声明 `session_state`、`session_control`、`small_model` 等；运行时经 `HostRouter` 鉴权后仅允许已声明的 `astrcode.*` invoke
- **隔离状态目录** — session 级扩展状态存入 `<session>/extension_data/<extension-id>/`，避免扩展写入 session 根目录
- **Hook 模式** — `Blocking`（可修改输入/输出）、`NonBlocking`（fire-and-forget）、`Advisory`（仅观察）
- **快捷键注册** — 扩展通过 `Registrar::keybinding()` 注册键盘快捷键（如 `Shift+Tab` 切换模式）
- **状态栏项** — 扩展贡献状态栏条目（如当前模式指示器），通过 `StatusItemUpdate` 通知动态更新
- **磁盘 s5r 扩展** — stdio 长度前缀帧 + JSON `WireMessage`（`extension.json` 中 `protocol.s5r` + `command`）；Worker 发 `Initialize`、`handler.invoke` 与按能力裁剪的 `astrcode.*` invoke。规范见 [docs/extension-system.md](docs/extension-system.md)
- **扩展运行时** — 带深度限制的会话派生、工具注册队列、优先级分派
- **生命周期钩子** — `SessionStart` / `SessionResume` / `SessionShutdown`、`TurnStart` / `TurnEnd` / `TurnAborted`、`PreToolUse` / `PostToolUse`、`BeforeProviderRequest` / `AfterProviderResponse`、`PreCompact` / `PostCompact`、`PromptBuild`、`UserPromptSubmit`
- **扩展运行时 API** — `Extension::start()` 接收 extension 级 `ExtensionStartContext`，提供配置、归属化路径、类型化 host client、事件、受管任务和取消信号；仅 session 可用的操作要等到带 session 归属的 handler 调用。`Extension::stop()` 接收 `StopReason`，`health()` 用于健康探测
- **启动阶段事件** — `bind_startup_event_channel()` 绑定进程级事件通道，扩展在 `start()` 阶段即可 emit 自定义事件

### ACP 适配器

ACP 适配器（`astrcode-server::acp`）将标准 Agent Client Protocol 桥接到 astrcode 内部的命令/广播架构：

- 基于 stdio 的 JSON-RPC 服务器，实现 Initialize / NewSession / Prompt / Cancel
- 通过 broadcast channel 实时流式转发事件为 ACP `SessionNotification`
- 利用 completion oneshot 实现 turn 生命周期的确定性事件刷新
- 为 IDE 插件和编辑器集成设计

### 事件溯源架构

AstrCode 遵循 Session-First 事件溯源模式：

- **EventLog 是唯一事实来源** — 所有状态变化都以不可变事件形式追加写入
- **Session 是投影** — 从事件日志重放重建状态；fork 即从指定序列号重放
- **Agent 无状态** — `TurnRunner` 每回合后丢弃；状态存在于事件日志中
- **恢复即重放** — Agent 崩溃不影响会话完整性；重新投影即可继续

### 提示词工程

系统提示词使用管道式组装：

```
Identity → System → Task Guidelines → Communication → Environment
→ User Rules → Project Rules → Tool Summary → Extension → Additional
```

稳定部分（Identity、System、Task Guidelines）排在前面以利用提示词缓存前缀匹配。用户可通过 `~/.astrcode/IDENTITY.md` 覆盖身份，通过项目级 `AGENTS.md` 提供项目规则（从工作目录向上查找）。

## 运行模式

| 模式 | 命令 | 说明 |
|---|---|---|
| **TUI** | `cargo run -- tui` | 交互式终端 UI，支持消息历史、工具展示、斜杠命令、状态栏 |
| **Exec** | `cargo run -- exec "提示词"` | 无头单次执行，支持 `--jsonl` |
| **Server** | `cargo run -- server [--addr 0.0.0.0:3847]` | HTTP/SSE 服务器，支持 JSON-RPC、会话管理、实时事件流 |
| **ACP** | `cargo run -- acp` | ACP stdio 适配器，用于 IDE/编辑器集成 |
| **Eval** | `cargo run -p astrcode-eval --` | 独立评测基准与 SWE-bench 运行器 |
| **Internal Bench** | `cargo run --release -p astrcode-eval -- --internal-bench` | 借鉴自 DeepSeek Harness（`dsh`，MIT）的零网络内部性能与可扩展性评测套件 |
| **Web** | `cd frontend && npm run dev` | 浏览器聊天界面，通过 SSE 连接后端 |
| **Desktop** | `cd frontend && npm run tauri:dev` | Tauri 桌面应用（自动启动 server 作为 sidecar） |

### 内部性能评测

AstrCode 在 `astrcode-eval` 中内置了一套零网络的内部性能与可扩展性评测套件（含前端流式归并与 10 万条 delta 重连压测），其评测方法论、按赛道独立子进程隔离（真实独立 Peak RSS）、17 种机型跨机缩放模型与交互式 HTML 报告（`report.html`）、基于 1,650 个真实本地会话统计的 22 分位经验语料分布、确定性复杂度/零拷贝不变量门禁，以及六条核心后端用户路径工作负载（`session-open`、`session-corpus`、`agent-continuation`、`terminal-io`、`blob-io`、`stream-reconnect`）直接借鉴并移植自 **[DeepSeek Harness（`deepseek-ai/deepseek-harness`）](https://github.com/deepseek-ai/deepseek-harness)** 的内部评测套件（`benchmarks/`，MIT License）：

```bash
cargo run --release -p astrcode-eval -- --internal-bench
```

运行结果（`results.jsonl`、`environment.json` 以及独立可交互的 `report.html`）默认输出到 `target/astrcode-bench/`。各子套件说明、完整 1,000 会话规模（`--bench-scale full`）、前端重连压测及 CI 预算门禁（`--bench-enforce-budgets`）详见[内部性能评测文档](docs/internal-benchmarks.md)。

### TUI 参考

**键盘快捷键：**

| 按键 | 功能 |
|---|---|
| `Enter` | 提交提示词 / 确认斜杠命令选择 |
| `Shift+Enter` / `Alt+Enter` | 插入换行 |
| `Esc` | 关闭斜杠面板 / 停止流式回复 |
| `Tab` | 补全斜杠命令 |
| `Shift+Tab` | 触发扩展注册的快捷键 |
| `Ctrl+A` / `Ctrl+E` | 移动到行首 / 行尾 |
| `Ctrl+U` / `Ctrl+K` | 删除光标前 / 后的内容 |
| `Ctrl+W` | 删除前一个单词 |
| `Ctrl+C` | 退出（需二次确认） |

**斜杠命令：**

| 命令 | 说明 |
|---|---|
| `/new` | 创建新会话 |
| `/resume [id]` | 打开会话选择器或恢复之前的会话 |
| `/model [model]` | 打开模型选择器或切换当前激活模型 |
| `/compact [turns]` | 压缩当前会话上下文 |
| `/mode [code\|plan]` | 切换或指定 Agent 运行模式 |
| `/goal ...` | 管理会话长期目标与 Token 预算 |
| `/recap` | 生成当前会话的精炼进展回顾 |
| `/help` | 显示命令帮助 |
| `/quit` | 退出 astrcode |

扩展可在运行时注册额外的斜杠命令和快捷键。

## 延伸阅读

| 文档 | 说明 |
|---|---|
| [架构设计](docs/architecture.md) | 事件溯源、Server 分层、压缩、Prompt 管线、工具、扩展 |
| [配置指南](docs/configuration.md) | 完整 `config.toml` 参考 |
| [扩展系统](docs/extension-system.md) | 内置与磁盘 IPC 扩展、宿主能力 |
| [扩展作者指南](docs/extension-author-guide.md) | 磁盘 s5r 扩展开发入门 |
| [Crate 指南](docs/crates.md) | 各 crate 职责、模块与依赖边界 |
| [内部性能评测](docs/internal-benchmarks.md) | 零网络用户路径性能基准、跨机缩放 HTML 报告与 DeepSeek Harness 借鉴说明 |
| [设计:LlmMessage 共享化](docs/llm-message-sharing-design.md) | 模型历史零拷贝共享(projection/context/provider 请求) |
| [设计:Provider 请求改写链](docs/provider-request-rewrite-chain-design.md) | 统一的链式请求改写原语 |
| [架构:统一 Extension 工具运行时](docs/architecture/unified-extension-tool-runtime.md) | 统一扩展工具运行时边界与迁移记录 |
| [架构:S5R 3.0 实现](docs/architecture/s5r-3-implementation.md) | S5R 3.0 实现决策与状态 |
| [发布指南](docs/release.md) | 版本同步、发布 workflow、npm/GitHub 分发 |
| [待办事项](docs/TODO.md) | 项目路线图与待办项 |

## 发行

每个版本标签自动触发 GitHub Release，提供 Linux、macOS、Windows（x86_64 + aarch64）的预编译二进制文件。手动发版应使用 `Release` workflow，确保版本元数据、tag、npm 包和 GitHub 资产保持一致。每周 workflow 仅在上个版本后有新提交时发布 patch 版本。

**NPM 包**：[`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode)

发布检查清单见[发布指南](docs/release.md)。

## 致谢

本项目借鉴了以下开源项目的设计思想和工程实践：

- **[Claude Code](https://docs.anthropic.com/en/docs/claude-code)** — 工具执行管线、系统提示词设计
- **[OpenCode](https://github.com/anomalyco/opencode)** — 前后端分离（HTTP/SSE + JSON-RPC）参考了 OpenCode 的架构。
- **[Codex CLI](https://github.com/openai/codex)** — TUI 布局和终端 UI 设计借鉴了 Codex 在终端中渲染 Agent 交互的方式。
- **[DeepSeek Harness（`dsh`）](https://github.com/deepseek-ai/deepseek-harness)** — 本项目的内部性能评测套件（`astrcode-eval --internal-bench` 与前端流式重连压测），包括独立子进程隔离、17 机型跨机缩放模型、交互式 HTML 报告、22 分位会话语料分布、确定性不变量门禁与六条后端用户路径基准，借鉴并移植自 DeepSeek Harness（MIT License）的 `benchmarks/` 内部评测实现。

## License

AGPL-3.0
