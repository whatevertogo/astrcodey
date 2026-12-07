# AstrCode

**[English](README.md) | 中文**

**BE PI OR BETTER THAN PI**  
*受 Claude Code、Codex、OpenCode 与 Pi 启发，用 Rust 原生构建。*

| 界面 | 预览 |
|---|---|
| **CLI（TUI）** | <img width="1210" height="924" alt="astrcode TUI screenshot" src="https://github.com/user-attachments/assets/55259723-9bd7-4a1a-a74e-1e799ece2eed" /> |
| **Web / 桌面端** | <img width="1197" height="805" alt="AstrCode Web 与桌面端截图" src="https://github.com/user-attachments/assets/9c8d96e1-61df-4e3e-8139-34a8b1b3aaef" /> |

AstrCode 是用 Rust 构建的 AI 编程 Agent 平台，包含 Rust 工作区后端、React 19 + TypeScript 前端、Tauri v2 桌面端，以及面向 Rust 与 Python 的进程外扩展 SDK。

**核心特性：**
- **事件溯源运行时** — 追加式 JSONL v3 事件日志、`SessionReadModel` 零拷贝快照共享、zstd 冷数据外置存储，以及可随时重建的 SQLite WAL + FTS5 会话索引。
- **多 Provider LLM 层** — 支持 Anthropic Messages、OpenAI Chat Completions 与 OpenAI Responses API，内置跨 chunk UTF-8 安全 SSE 解码、严格工具 Schema 编译、Prompt Cache 断点与指数退避重试。
- **三层上下文压缩** — 无 LLM 工具结果头尾剪枝与历史图片卸载（保持 KV Cache 前缀命中）、共享缓存前缀的 LLM 全量/增量摘要，以及 `PromptTooLong` 反应式逐轮恢复。
- **纯 SDK 扩展架构** — 12 个第一方内置扩展全部仅依赖 `astrcode-extension-sdk`；支持基于 S5R 3.0 stdio 协议的 Rust 与零依赖 Python（`sdks/python`）子进程扩展。
- **多端统一内核** — 进程内终端 TUI（`ratatui`）、无头 `exec`、HTTP/SSE 服务（`Axum`）、Web 界面、Tauri 桌面应用、ACP 编辑器协议适配器与 `astrcode-eval` 评测套件共用同一套无传输层内核。

## 目录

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
cargo run                          # 默认启动交互式 TUI（等价于 `cargo run -- tui`）
cargo run -- exec "梳理当前项目的分层架构"
cargo run -- server                # 启动 HTTP/SSE 服务（默认 127.0.0.1:3847）
```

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

建议用 `env:VAR_NAME` 引用环境变量，避免明文保存密钥。`activeSmallProfile` / `activeSmallModel` 用于记忆提取、网页摘要等轻量后台任务。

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

### 扩展启停与配置

内置扩展除 `astrcode.memory` 与 `astrcode-channels` 默认关闭外，其余默认启用：

```toml
[runtime.extensionStates]
"astrcode.memory" = true
"astrcode-channels" = true

[extensions.astrcode-channels.telegram]
enabled = true
botTokenEnv = "TELEGRAM_BOT_TOKEN"
allowedChatIds = ["123456789"]      # 除非显式设 allowAllChats = true，否则必填白名单

[extensions.astrcode-web-tools.search]
provider = "deepseek"               # 默认 "duckduckgo"，可选 "brave" / "serper" / "deepseek"
deepseekApiKeyEnv = "DEEPSEEK_API_KEY"
```

## 内置扩展

第一方扩展统一由 [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) 装配，在 workspace 内仅依赖 [`astrcode-extension-sdk`](crates/astrcode-extension-sdk)。

| 扩展 ID | Crate | 默认 | 功能说明 |
|---|---|---|---|
| `astrcode-coding` | `astrcode-extension-coding` | 启用 | `read`、`read_tool_result`、`write`、`edit`、`patch`、`glob`、`grep`、`shell`、`shell_poll` 与会话级持久 `shell_session` |
| `astrcode-lsp` | `astrcode-extension-lsp` | 启用 | 基于 stdio 的 LSP 代码导航与诊断（`lsp`：定义、引用、悬停、文档/工作区符号、push/pull 诊断） |
| `astrcode-agent-tools` | `astrcode-builtin-extensions`（`agent_tools`） | 启用 | 子 Agent 派生（`agent`），支持 `forkContext`、`isolation="worktree"` 自动隔离回收、`outputSchema` 校验修复与 Agent 发现 |
| `astrcode-mcp` | `astrcode-extension-mcp` | 启用 | MCP 客户端，支持常驻进程池、后台预热与 `tool_search_tool` 延迟按需加载 Schema |
| `astrcode-skill` | `astrcode-builtin-extensions`（`skill`） | 启用 | `SKILL.md` 扫描索引、`Skill` 加载工具与动态斜杠命令注册 |
| `astrcode-todo-tool` | `astrcode-builtin-extensions`（`todo_tool`） | 启用 | 会话任务进度管理（`todoWrite`），支持压缩前状态保留 |
| `astrcode-mode` | `astrcode-extension-mode` | 启用 | `Code` / `Plan` 模式切换（`/mode`、`Shift+Tab`、状态栏项）、只读工具门禁、退出自审门禁与计划文件持久化 |
| `astrcode-ask-user` | `astrcode-extension-ask-user` | 启用 | 结构化用户提问（`askUser`）与挂起状态恢复 |
| `astrcode-goal` | `astrcode-builtin-extensions`（`goal`） | 启用 | 会话目标管理（`/goal`）、非缓存 Token 预算与 `ContinueAfterStop` 自动续跑 |
| `astrcode-web-tools` | `astrcode-extension-web-tools` | 启用 | `web-search` 与 `fetch-url`（内置私网/本地地址 SSRF 拦截与抓取缓存） |
| `astrcode.memory` | `astrcode-extension-memory` | 关闭 | 多用户 SQLite 记忆引擎（`memory.db`），含 BM25/CJK2/向量/双时序图混合检索、API 与本地 `potion-i8` 双路线 Embedding、`memory.*@1` 服务及 6 页签 Workbench 控制台 |
| `astrcode-channels` | `astrcode-extension-channels` | 关闭 | 外部聊天通道桥接，支持 Telegram Bot、QQ（OneBot v11）与 QQ 官方机器人，含会话路由绑定与 Workbench 管理面板 |

## 架构

```text
          ┌──────────┐  ┌──────────────────────┐  ┌───────────┐
          │   TUI    │  │  Web / Tauri 前端    │  │ ACP 客户端│
          │ (ratatui)│  │ React 19 + TypeScript│  │  (stdio)  │
          └────┬─────┘  └──────────┬───────────┘  └─────┬─────┘
               │ 进程内直连         │ HTTP / SSE         │ ACP JSON-RPC
               │                   │                    │ over stdio
               └─────────┬─────────┴────────────────────┘
                   ┌─────┴──────┐
                   │astrcode-cli│  TUI / exec / server / acp 入口
                   └─────┬──────┘
                         │
                   ┌─────┴──────┐
                   │astrcode-   │  Axum HTTP/SSE 与 ACP 协议网关
                   │server      │  （订阅 RuntimeEventBus）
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
                   ┌────────────────────┴───────────────┐
                   │ 扩展层                             │
                   │ bundled-extensions                 │
                   │ builtin-extensions（4 模块）       │
                   │ coding · lsp · mcp · mode          │
                   │ ask-user · memory · channels       │
                   │ web-tools · S5R 子进程（Rust/Py）  │
                   └────────────────────────────────────┘
        ┌────────────────────────────────────────────┐
        │                共享基础层                  │
        │ infra · core · session-projection          │
        │ storage（JSONL v3 + SQLite WAL）· protocol │
        └────────────────────────────────────────────┘
```

## Workspace 与 Crate

Cargo workspace 包含 [`crates/`](crates/) 下 **26 个 crate** 与桌面壳 [`src-tauri/`](src-tauri/)（共 **27 个成员**），由 [`scripts/check-deps.py`](scripts/check-deps.py) 强制执行 8 层单向依赖检查。仓库同时在 [`sdks/python/`](sdks/python/) 提供零第三方依赖的 Python S5R 3.0 扩展 SDK（`astrcode-s5r`，Python ≥ 3.10）。

| 层级 | Crate | 职责边界 |
|---|---|---|
| **L1 基础设施与根契约** | [`astrcode-infra`](crates/astrcode-infra) | 进程目录原语（`paths`）与可选 `tracing` 日志初始化 |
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
| | `astrcode-extension-*` | 8 个独立纯 SDK 扩展 crate：[`ask-user`](crates/astrcode-extension-ask-user)、[`coding`](crates/astrcode-extension-coding)、[`lsp`](crates/astrcode-extension-lsp)、[`mcp`](crates/astrcode-extension-mcp)、[`memory`](crates/astrcode-extension-memory)、[`mode`](crates/astrcode-extension-mode)、[`channels`](crates/astrcode-extension-channels)、[`web-tools`](crates/astrcode-extension-web-tools) |
| **L5 内置扩展组合** | [`astrcode-bundled-extensions`](crates/astrcode-bundled-extensions) | 组合根：按 feature 链接第一方扩展并统一校验配置 |
| **L6 应用内核** | [`astrcode-runtime`](crates/astrcode-runtime) | 无传输层内核：`SessionManager`、`TurnScheduler`、`ConfigManager`、`SessionCommandService`、`RuntimeEventBus` |
| **L7 协议网关** | [`astrcode-server`](crates/astrcode-server) | Axum HTTP/SSE 服务器与 ACP stdio 网关 |
| **L8 入口与评测** | [`astrcode-cli`](crates/astrcode-cli) | `astrcode` 主程序：进程内直连 TUI、`exec`、`server`、`acp`、`version` |
| | [`src-tauri/`](src-tauri) | `astrcode-desktop` Tauri v2 桌面壳、sidecar 托管与单实例协调 |
| | [`astrcode-eval`](crates/astrcode-eval) | SWE-bench / 任务评测运行器与零网络内部性能基准套件 |

## 核心设计

### 事件溯源存储与只读投影
- **事实与信号分离** — 持久化事实（`DurableEvent`）追加写入会话级 JSONL v3 日志，瞬态流式信号（`LiveEvent`）不落盘，经单会话 `SessionEventSink` 有界 FIFO 严格定序。
- **零拷贝读快照** — 存储层持有进程内唯一可变 `SessionReadModel`，对外通过 `Arc<SessionReadModel>` 共享不可变快照；会话分叉（fork）通过重放指定序号前缀并携带真实 Token 用量锚点完成。
- **派生索引与冷数据外置** — `.astrcode-session-index.sqlite3`（WAL + FTS5）加速会话列表与全文检索，损坏或缺失时自动回退并从 JSONL 重建；超长工具输出与回收站冷日志外置落盘并采用 zstd 压缩。

### Agent 循环与工具管线
- **解耦的线性阶段** — `astrcode-session` 仅面向 `astrcode-core::runtime_ports` 运行，不耦合具体扩展：上下文检查 → `ProviderRequestChain` 请求组装 → SSE 流接收 → 工具批次执行 → 循环或收口。
- **并发与权限受控执行** — `ToolPipeline` 自动修复格式破损的工具 JSON 参数，执行 `PreToolUse` 与工作区路径权限链；只读工具走 `JoinSet` 并行批次（上限 5 并发），写入/进程工具先刷空批次再串行执行，超预算输出自动转存会话级 Artifact。

### 三层上下文压缩与缓存命中
1. **无 LLM 微压缩** — 通过粘性 watermark 对早期超大工具输出做头尾预览裁剪，并卸载较早的内联图片（保留最近 6 张），不改写前缀、不击穿 KV Cache。
2. **共享缓存前缀的 LLM 压缩** — 接近模型窗口约 83.5% 时，直接基于当前对话前缀发起摘要以复用 Provider KV Cache；已有摘要时做增量合并，经 `PreCompact` / `PostCompact` 保留最近读取文件、Todo 与编码上下文，LLM 失败时熔断并降级为规则摘要。
3. **溢出反应式恢复** — 遇到 `PromptTooLong` 时切换归一化转录并逐轮丢弃最早历史重试。
- **提示词与动态规则** — 固定顺序组装：前半段 `Identity → System → Task Guidelines → Communication` 作为冻结稳定前缀命中缓存，后接 `Environment → User Rules → Project Rules → Tool Summary → 扩展段 → Additional Instructions`。启动时向上查找 `AGENTS.md`（回退 `CLAUDE.md`），工具访问工作区子目录时按会话一次性动态注入嵌套规则文件。

### 扩展系统与 S5R 3.0
- **统一作者模型** — 进程内扩展与外部子进程扩展共用 `Extension` / `Registrar` 抽象；进程外 S5R 3.0 扩展通过长度前缀帧在 stdio 上通信（Rust 使用 `astrcode-extension-worker`，Python 使用 [`sdks/python`](sdks/python)）。
- **能力门控与状态隔离** — 扩展在 Manifest 声明所需能力，所有 `astrcode.*` 调用经 `HostRouter` 鉴权；会话级状态隔离在 `<session>/extension_data/<extension-id>/`。
- **类型化 Hook 与交互面** — 区分 `Blocking` / `Advisory` / `NonBlocking` 模式，提供单步生效的 `ProviderRequestChain` 请求改写链、`ProviderRequestError` 错误重试恢复、三类决策钩子（`continue_after_stop`、`user_message_envelope`、`provider_request_error`），以及版本化插件服务、鉴权 HTTP 路由、Workbench 面板、快捷键与状态栏项。

## 运行模式与 TUI 参考

| 模式 | 命令 | 说明 |
|---|---|---|
| **TUI** | `cargo run` 或 `cargo run -- tui [--yolo \| --manual]` | 交互式终端界面（默认子命令） |
| **Exec** | `cargo run -- exec "提示词" [--jsonl] [--timeout 600]` | 无头单次执行（支持 `--yolo` / `--manual`） |
| **Server** | `cargo run -- server [--addr 127.0.0.1:3847]` | Axum HTTP/SSE 后端服务 |
| **ACP** | `cargo run -- acp` | 面向 IDE/编辑器的 ACP stdio JSON-RPC 适配器 |
| **Web** | `cd frontend && npm ci && npm run dev` | 浏览器前端（经 HTTP/SSE 连接后端） |
| **Desktop** | `cd frontend && npm ci && npm run tauri:dev` | Tauri v2 桌面端（自动拉起后端 sidecar） |
| **Eval** | `cargo run -p astrcode-eval --` | 任务与 SWE-bench 评测运行器 |
| **Internal Bench** | `cargo run --release -p astrcode-eval -- --internal-bench` | 零网络内部性能基准（生成 `target/astrcode-bench/report.html`） |

### TUI 快捷键与斜杠命令

| 按键 | 功能 | 命令 | 说明 |
|---|---|---|---|
| `Enter` | 提交输入 / 确认面板选择 | `/new` | 新建会话 |
| `Shift+Enter` / `Alt+Enter` | 插入换行 | `/resume [id]`（`/r`） | 打开会话选择器或按 ID 恢复 |
| `Esc` | 中断当前回复 / 关闭弹窗面板 | `/model` | 打开模型选择器 |
| `Tab` | 补全斜杠命令 | `/compact [turns]` | 手动压缩当前会话上下文 |
| `Shift+Tab` | 触发扩展快捷键（如切换运行模式） | `/recap` | 生成当前任务进展与下一步简报 |
| `Up` / `Down` | 列表选择、多行光标上下或历史输入 | `/mode [code\|plan]` | 切换 Code / Plan 运行模式 |
| `Ctrl+A` / `Ctrl+E` | 光标移至行首 / 行尾 | `/goal ...` | 管理会话目标与 Token 预算 |
| `Ctrl+U` / `Ctrl+K` | 删除光标前 / 后文本 | `/help`（`/?`） | 查看命令帮助 |
| `Ctrl+W` / `Alt+Backspace` | 删除前一个词 | `/quit`（`/q`、`/exit`） | 退出 AstrCode |
| `y` / `n` | 允许 / 拒绝待确认工具调用 | *扩展与技能命令* | 运行时动态扫描注册 |
| `Ctrl+C` | 退出（连按两次确认） | | |

## 延伸阅读

| 文档 | 内容 |
|---|---|
| [架构设计](docs/architecture.md) | 系统分层、Agent 循环、提示词管线与运行时数据流 |
| [Crate 指南](docs/crates.md) | 各 crate 模块划分、架构不变量与依赖边界 |
| [配置指南](docs/configuration.md) | `config.toml` 全字段、权限门控、MCP 与扩展配置说明 |
| [扩展系统](docs/extension-system.md) | 内置扩展、S5R 子进程扩展与宿主能力矩阵 |
| [扩展 Hook 矩阵](docs/extension-hook-matrix.md) | Hook 分类、执行模式、决策钩子与能力鉴权规则 |
| [扩展作者指南](docs/extension-author-guide.md) | S5R 3.0 扩展开发入门（附 [Python SDK 说明](sdks/python/README.md)） |
| [S5R 协议规范](docs/s5r-protocol.md) | S5R 3.0 帧格式、握手流程与线缆契约 |
| [会话持久化与事件管线](docs/architecture/session-persistence-and-event-pipeline.md) | Durable/Live 排序边界、`SessionEventSink` 与读模型不变量 |
| [持久化记忆基础设施](docs/architecture/personal-agent-memory-infrastructure.md) | SQLite 多视图记忆模型、混合检索与插件服务契约 |
| [内部性能评测](docs/internal-benchmarks.md) | 六条用户路径赛道、17 机型跨机缩放报告与 CI 预算门禁 |
| [发布指南](docs/release.md) | 版本同步、发布工作流、GitHub Release 与 npm 分发 |

## 发行

每次发布标签会自动使用固定 stable Rust 工具链与 `--locked` 构建 Linux、macOS、Windows（`x86_64` + `aarch64`）预编译二进制与桌面安装包，并发布至 GitHub Releases 与 [`@whatevertogo/astrcode`](https://www.npmjs.com/package/@whatevertogo/astrcode)。发版采用 Release PR 模式：`Prepare Release PR` 工作流在确认 `main` CI 全绿后按提交语义计算版本号、同步 Cargo/npm/前端元数据并通过 `git-cliff` 更新 `CHANGELOG.md`，审核合并后自动打 tag 并触发 `Release` 发布。详见[发布指南](docs/release.md)。

## 致谢

- **[Claude Code](https://docs.anthropic.com/en/docs/claude-code)** — 工具执行管线、系统提示词结构与上下文压缩设计。
- **[OpenCode](https://github.com/anomalyco/opencode)** — HTTP/SSE 前后端解耦思路。
- **[Codex CLI](https://github.com/openai/codex)** — 终端内联滚动布局、输入交互与目标驱动续跑模式。
- **[DeepSeek Harness（`dsh`）](https://github.com/deepseek-ai/deepseek-harness)** — 零网络内部性能基准套件（`astrcode-eval --internal-bench` 与前端流式重连压测），含子进程隔离、17 机型跨机缩放模型、交互式 HTML 报告、22 分位真实会话语料分布、不变量门禁及六条后端工作负载，移植自 DeepSeek Harness（`benchmarks/`，MIT License）。

## License

AGPL-3.0-only
