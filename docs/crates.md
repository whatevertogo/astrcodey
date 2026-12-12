# AstrCode Crate 说明

本文档按 workspace 成员总结每个 Rust crate 的职责、主要模块、依赖边界和测试线索。

范围来自根目录 `Cargo.toml` 的 `[workspace].members`。`crates/astrcode-extensions/tests/s5r-guest` 和 `eval-tasks/fixtures/*` 也有 `Cargo.toml`，但它们是测试/评测 fixture，不是 workspace 成员，本文不作为正式 crate 展开。

## 总览

AstrCode 当前 workspace 有 28 个成员：`crates/` 下 27 个 crate，加上 `src-tauri` 的桌面壳 `astrcode-desktop`。

整体按 `scripts/check-deps.py` 强制校验的 8 层严格单向依赖组织（上层只能依赖严格更低的层，仅允许显式声明的同层叶子边界）：

1. **L1 Foundation（基础设施与根领域契约）**：`astrcode-infra`（`paths` 目录原语、`fs` 原子落盘、`daemon` 共享后台双锁与租约客户端、`log` 可选日志初始化）、`astrcode-core`（领域契约、`blob`、`message_attachment`、完整配置解析与 `provider_catalog`、`hooks` 与 `runtime_ports`、`transport`；同层仅允许 `astrcode-core -> astrcode-infra`）。
2. **L2 Primitives（基础原语与纯投影）**：`astrcode-session-projection`（纯 durable-event reducer、session read model、`session_lineage` 父链遍历与零分配 `transcript_walk`）。
3. **L3 Services（基础服务与扩展作者契约）**：`astrcode-ai`、`astrcode-context`、`astrcode-storage`、`astrcode-extension-sdk`（纯扩展作者与宿主域 API）、`astrcode-s5r-runtime`（S5R 3.0 子进程线缆帧、握手 manifest/协议消息、hook/plan DTO、Peer 状态机与多路复用 I/O driver；同层仅允许 `astrcode-s5r-runtime -> astrcode-extension-sdk`）。
4. **L4 Domain Engines, Wire Contracts & Concrete Extensions（领域引擎、线协议与具体扩展）**：`astrcode-protocol`、`astrcode-session`（与 `astrcode-extension-sdk` 解耦，仅面向 `astrcode-core::runtime_ports` 执行）、`astrcode-extensions`、`astrcode-extension-worker`、`astrcode-builtin-extensions`（合并 4 个轻量纯 SDK 内置扩展模块：`agent_tools`、`goal`、`skill`、`todo_tool`），以及 9 个独立扩展 crate：`astrcode-extension-ask-user`、`astrcode-extension-channels`、`astrcode-extension-coding`、`astrcode-extension-future-tasks`、`astrcode-extension-lsp`、`astrcode-extension-mcp`、`astrcode-extension-memory`、`astrcode-extension-mode`、`astrcode-extension-web-tools`。
5. **L5 Bundled Extensions（内置扩展组合根）**：`astrcode-bundled-extensions`。
6. **L6 Runtime Kernel（无传输层应用内核）**：`astrcode-runtime`（`bootstrap`、`config_manager`、`session_manager`、`turn_scheduler`、`child_session`、`session_operations`、`session_command_service`、`runtime_event_bus`、`workspace`）。
7. **L7 Server Gateway（协议网关）**：`astrcode-server`（Axum HTTP/SSE、SQLite 物化 timeline、共享 daemon 租约与 ACP v1 网关）。
8. **L8 Entrypoints（可执行入口与独立评测器）**：`astrcode-cli`（进程内直连 `astrcode-runtime`，不依赖 `astrcode-extension-sdk` 或 `astrcode-eval`）、`astrcode-desktop`（`src-tauri`）、`astrcode-eval`（独立 `astrcode-eval` 二进制）。

关键架构不变量（由 `scripts/check-deps.py` 跨生产、测试与构建依赖检查）：

- 所有具体第一方扩展（`astrcode-builtin-extensions` 与各 `astrcode-extension-*`）在 workspace 内只依赖 `astrcode-extension-sdk`，生产依赖方仅限组合根 `astrcode-bundled-extensions`。
- `astrcode-s5r-runtime` 仅被宿主 `astrcode-extensions` 与子进程 `astrcode-extension-worker` 依赖，不属于扩展作者 API。
- `astrcode-session` 不依赖 `astrcode-extension-sdk`、`astrcode-extensions`、`astrcode-runtime` 或 `astrcode-server`。
- `astrcode-runtime` 保持协议无关，不依赖 `astrcode-protocol`、`astrcode-server` 或 `astrcode-cli`。

## Workspace 成员索引

| Crate | 层级 | 路径 | 类型 | 主要用途 |
|---|---|---|---|---|
| `astrcode-infra` | L1 | `crates/astrcode-infra` | lib | 进程级目录路径（`paths`）、原子落盘（`fs`）、共享 daemon 双锁/租约（`daemon`）与可选 `log` 日志初始化 |
| `astrcode-core` | L1 | `crates/astrcode-core` | lib | 稳定领域契约：事件、`blob`、工具、配置解析与 `provider_catalog`、`hooks`、`runtime_ports`、`transport` |
| `astrcode-session-projection` | L2 | `crates/astrcode-session-projection` | lib | session read model、summary、纯事件 reducer、`session_lineage` 与 `transcript_walk` |
| `astrcode-ai` | L3 | `crates/astrcode-ai` | lib | OpenAI/Anthropic provider、`/models` 拉取、strict tool schema 编译、流式解码、重试 |
| `astrcode-context` | L3 | `crates/astrcode-context` | lib | 12 段 prompt 组装、`ContextSnapshot`、token 预算、三层 compact 与 `post_compact` 渲染 |
| `astrcode-storage` | L3 | `crates/astrcode-storage` | lib | JSONL v3 EventLog、SQLite WAL + FTS5 会话索引、zstd 冷数据与 artifact、外置 Blob、配置存储与 `sqlite_wal` 公共辅助 |
| `astrcode-extension-sdk` | L3 | `crates/astrcode-extension-sdk` | lib | 纯扩展作者与宿主域 API、12 类 typed Host client 与 Host operation 契约 |
| `astrcode-s5r-runtime` | L3 | `crates/astrcode-s5r-runtime` | lib + bin | S5R 3.0 子进程线缆帧（`wire::frame`）、握手/协议消息、hook/plan DTO、Peer 状态机、多路复用 I/O driver 与 conformance |
| `astrcode-protocol` | L4 | `crates/astrcode-protocol` | lib | HTTP/SSE DTO、会话链接与共享 wire 类型 |
| `astrcode-session` | L4 | `crates/astrcode-session` | lib | 面向 `astrcode-core::runtime_ports` 执行的 session/turn 运行时、工具管线、权限链、compact 持久化 |
| `astrcode-extensions` | L4 | `crates/astrcode-extensions` | lib | 扩展加载、hook 分发、host router、跨扩展服务、进程树监管与 s5r 子进程运行 |
| `astrcode-extension-worker` | L4 | `crates/astrcode-extension-worker` | lib | s5r worker 运行时：`run_stdio`、handler dispatch、远程 `HostClient` |
| `astrcode-builtin-extensions` | L4 | `crates/astrcode-builtin-extensions` | lib | 4 个轻量纯 SDK 内置扩展模块（`agent_tools`、`goal`、`skill`、`todo_tool`） |
| `astrcode-extension-ask-user` | L4 | `crates/astrcode-extension-ask-user` | lib | `askUser` 结构化交互提问与挂起恢复扩展 |
| `astrcode-extension-channels` | L4 | `crates/astrcode-extension-channels` | lib | Telegram、QQ（OneBot v11）与 QQ 官方机器人通道桥接及 Workbench 管理面板 |
| `astrcode-extension-coding` | L4 | `crates/astrcode-extension-coding` | lib | 只经 SDK Host 能力实现的文件、搜索与受监管/持久 shell 工具 |
| `astrcode-extension-future-tasks` | L4 | `crates/astrcode-extension-future-tasks` | lib | 定时（5 字段 cron）与一次性 Future Tasks SQLite WAL 调度器、`future_task` 工具、鉴权 HTTP 与 PrimaryNav 面板 |
| `astrcode-extension-lsp` | L4 | `crates/astrcode-extension-lsp` | lib | 只经 SDK Host 能力实现的 LSP 语义代码导航与诊断工具（`lsp`） |
| `astrcode-extension-mcp` | L4 | `crates/astrcode-extension-mcp` | lib | MCP server 发现、连接池、工具搜索和工具调用 |
| `astrcode-extension-memory` | L4 | `crates/astrcode-extension-memory` | lib | 多用户 SQLite 记忆底座、多视图混合检索、双路线 Embedding、`memory.*@1` 服务与 Workbench 控制台 |
| `astrcode-extension-mode` | L4 | `crates/astrcode-extension-mode` | lib | Code / Plan 运行模式切换、Plan 工件与权限门控扩展 |
| `astrcode-extension-web-tools` | L4 | `crates/astrcode-extension-web-tools` | lib | `web-search` 和 `fetch-url` 网络工具 |
| `astrcode-bundled-extensions` | L5 | `crates/astrcode-bundled-extensions` | lib | 第一方内置扩展组合根（13 个扩展） |
| `astrcode-runtime` | L6 | `crates/astrcode-runtime` | lib | 无传输层应用内核：`bootstrap`、`config_manager`、`session_manager`、`turn_scheduler`、`runtime_event_bus`、`workspace` |
| `astrcode-server` | L7 | `crates/astrcode-server` | lib + bin | Axum HTTP/SSE、SQLite timeline、共享 daemon 与 ACP v1 协议网关 |
| `astrcode-cli` | L8 | `crates/astrcode-cli` | bin | `astrcode` CLI：进程内直连 TUI、exec，以及 server、daemon、acp 子命令 |
| `astrcode-desktop` | L8 | `src-tauri` | bin | Tauri v2 桌面壳、系统托盘与共享后台 daemon 连接租约管理 |
| `astrcode-eval` | L8 | `crates/astrcode-eval` | lib + bin | 独立 `astrcode-eval` 评测运行器、SWE-bench 适配与零网络内部性能基准（`internal_bench`） |

## `astrcode-infra`

路径：`crates/astrcode-infra`

职责：进程级基础设施叶子原语，承载产品目录路径定位、原子文件落盘、共享后台 daemon 协调与可选进程日志初始化，使桌面壳和入口二进制无需依赖领域层。

主要模块与 Feature：

- `paths`（默认启用）：进程级产品用户目录、daemon 运行时作用域目录（`daemon_runtime_dir` / `daemon_scope_id`）与数据路径原语（`astrcode_dir`、`extension_data_dir`、`user_home_dir` 及 macOS `trusted_tmp_launch_path`）。
- `fs`（默认启用）：原子临时文件写盘与目录 sync（`write_file_atomic_bytes_with_mode`、`sync_directory`，Windows 含 `MoveFileExW` 重试），以及根级 `encode_lower_hex`。
- `daemon`（可选 `daemon` feature，搭配 `daemon-client` 启用 WebSocket 租约客户端 `DaemonLeaseHandle`）：`DaemonPaths`、`DaemonLockGuard`、`BootstrapLockGuard`、`LiveEndpointProbe`、`spawn_detached_command`（Windows 经 `CreateProcessW` 避免继承调用方句柄）。
- `log`（可选 `log` feature）：初始化全局 `tracing` subscriber，提供 stderr 与文件（`~/.astrcode/logs/astrcode-YYYYMMDD-HHMMSS-PID.log` + `latest.logpath`）双层输出，支持 `ASTRCODE_LOG` / `ASTRCODE_LOG_FILE` 环境变量覆盖与 30 天日志清理。

依赖边界：无任何 workspace 内部依赖。`astrcode-core::config::defaults` 对 `paths` 进行 re-export，下游业务代码优先经 `astrcode-core` 访问默认目录；`astrcode-desktop`、`astrcode-server`、`astrcode-cli`、`astrcode-eval` 按需启用 `log`、`daemon` / `daemon-client` feature。

测试线索：模块内单元测试覆盖目录解析、日志文件名唯一性、`latest.logpath` 更新与旧日志清理。

## `astrcode-core`

路径：`crates/astrcode-core`

职责：定义平台最底层的共享类型和 trait，是其他 crate 消费或实现的公共契约。它不承载具体业务运行流程（不运行 turn、不读写 EventLog、不发网络请求）。跨 crate 共用的领域契约和纯原语集中于此。

主要模块：

- `config`：完整配置系统，包含 `raw`、`effective`、`resolve`、`defaults` 与 `provider_catalog`（模型与 provider 目录解析）；`defaults` 同时 re-export 进程级用户目录与数据目录。
- `types`、`time`、`user_input`、`blob`：核心标识符、时间辅助、结构化用户输入与斜杠命令规范化，以及内容寻址外置 Blob 引用（`SessionBlobRef`、`InlineOrBlob`）。
- `event`：分离的 durable/live payload、未分配序号的事件信封与 `StoredEvent`，是 EventLog 和 UI 投影的事实来源。
- `llm`：`LlmProvider` 抽象、消息、内容块、模型限制、流式事件和收集工具（`testing` feature 下提供测试假实现）。
- `tool`：工具 trait、定义、显式执行结果、session access、host services、工具 origin 和 execution mode；`tool::access` 描述权限检查需要的资源访问与 `ResourceLease`，`tool::arguments` 提供两级 JSON 修复，`tool::selection` 定义 session 工具可见性。
- `hooks` 与 `runtime_ports`：会话运行时消费的窄集成端口（runtime publication、tool catalog、prompt contribution、turn hooks、turn extension view、session operations）及运行时 hook 上下文/决策类型，使 `astrcode-session` 与 `astrcode-extension-sdk` 完全解耦。
- `transport`：`TransportProfile` / `TransportFeature` 传输能力描述。
- `hostpaths`、`frontmatter`、`shell`、`discovery`：跨宿主与扩展共用的路径解析校验、frontmatter 解析、shell 探测与目录发现原语（`astrcode-extension-sdk` 保留稳定 re-export）。
- `compaction`、`permission`、`message_attachment`：compact 策略、权限审批模式与消息附件契约。

依赖边界：workspace 内仅依赖同层叶子 `astrcode-infra`，其余只依赖 serde、tokio、uuid、jiff、thiserror、tracing 等基础库。它是 workspace 的根领域契约层，下游应通过完整模块路径导入，例如 `astrcode_core::event::EventPayload`。

测试线索：模块内单元测试覆盖配置解析、provider catalog、指纹、路径校验与契约转换。改动这里影响面最大，通常需要按受影响契约跑对应下游 crate 测试，必要时跑全 workspace clippy/test。

## `astrcode-protocol`

路径：`crates/astrcode-protocol`

职责：定义 HTTP/SSE 与前端/外部客户端边界的 wire DTO 类型，不放业务逻辑。

主要模块：

- `http`：HTTP/SSE API DTO，例如 session CRUD、prompt、compact、fork、conversation snapshot/delta、config、models、extensions、keybindings。
- `wire`：事件流与前端共享的线缆辅助类型。
- `agent_session_link`：父子 agent session 关联 DTO。

依赖边界：只依赖 `astrcode-core`。由于这里是 wire 类型，`serde(rename_all = "camelCase")` 等序列化规则应集中在这里。

测试线索：`http.rs`、`agent_session_link.rs` 有协议序列化与 TypeScript 绑定生成检查。修改字段名或 enum variant 需要同步前端/API 兼容性检查。

## `astrcode-ai`

路径：`crates/astrcode-ai`

职责：实现 LLM provider 集成和流式响应处理。对上层暴露 `create_provider`，根据 provider kind、client config、模型 id 和限制创建 `Arc<dyn LlmProvider>`。

主要模块：

- `providers/openai.rs`：OpenAI 兼容 provider（Chat Completions 与 Responses API），支持流式响应处理与 Responses token 计数。
- `providers/anthropic.rs`：Anthropic Messages API provider 适配，支持 4 断点 prompt cache、thinking budget 与原生 `defer_loading`。
- `models_list`：远程 `/models` 模型列表与上下文窗口限制拉取（`fetch_remote_models`、`RemoteModelInfo`）。
- `strict_tools`：跨 OpenAI / Anthropic 的 strict tool JSON Schema 编译与校验。
- `wire`：按 provider 隔离的零拷贝借用请求/响应序列化结构与流式解析器（`wire/openai` 含 `StandardAccumulator`、`wire/anthropic`、`wire/sse_transport`）。
- `common`、`retry`：集中式 `HttpPostRequest` 指数退避重试、`stream_replay_safe` 重放门控与 `TextDeltaAccumulator`。
- `stream_decoder`：多字节安全 UTF-8/SSE 流式解码。
- `tool_result_wire`：工具结果向 provider wire 内容的映射。

依赖边界：workspace 内仅依赖 `astrcode-core`（跨全部依赖段受 `scripts/check-deps.py` 约束）；不依赖 session/runtime/server，因此模型调用可被上层注入和替换。

测试线索：OpenAI provider、stream decoder、retry 等模块有单元测试。改 provider wire format 时应补对应 provider 的序列化/流式解析测试。

## `astrcode-storage`

路径：`crates/astrcode-storage`

职责：实现持久化层：append-only JSONL v3 EventLog、可重建的 SQLite WAL + FTS5 会话派生索引、session repository、会话级外置 Blob / zstd 冷数据、配置存储和大工具结果 artifact；持有唯一的可变 session projection，并通过 copy-on-write `Arc` 共享不可变读快照；read model 的纯投影逻辑由 `astrcode-session-projection` 提供。

主要模块：

- `event_log`：JSONL v3 EventLog 读写，维护单调递增 `seq`、稀疏偏移索引与尾部损坏校验恢复。
- `session_repo`：文件系统 session repository，负责 session 目录、列表、单写者租约（`owner_lease`）、fork/recycle/delete/restore，
  以及版本化的 durable event-consumer checkpoint。`session_repo/session_index` 在 `<projects_base>/.astrcode-session-index.sqlite3` 维护 WAL + FTS5 派生摘要与全文检索索引（损坏或版本变更时自动回退并从 JSONL 重建）。
- `session_blobs`、`tool_artifacts`、`zstd_file`：会话外置二进制/图片 Blob、大工具结果切片引用，以及回收站冷日志与冷产物的 zstd 压缩读写（带解压上限防护）。
- `sqlite_wal`：公共 SQLite WAL 打开、损坏检测与自动重建辅助（供 `session_index` 与 `astrcode-server` 的 `SqliteConversationTimeline` 复用）。
- `config_store`：配置文件原子读写。
- `traits`：独立调用方使用 journal、事件读取、状态读取、路径、Blob 和 artifact 窄端口；
  `SessionStore` 组合完整 repository 所需的生命周期和 compact snapshot 能力。
- `in_memory`：`testing` feature 下的内存存储，供测试使用。

依赖边界：依赖 `astrcode-core` 和 `astrcode-session-projection`；不依赖 session/runtime/server。按“右侧可以依赖左侧”表示，运行时主方向为 `core → session-projection → storage → session → runtime → server`；协议支线为 `core → protocol → server` 和 `protocol → frontend`，`context → session` 与 `core::runtime_ports → session` 是另外两条显式输入边。

测试线索：`event_log/tests.rs`、`session_repo/tests.rs` 和 `in_memory/tests.rs` 覆盖日志校验、尾部恢复、projection 恢复与并发追加；`tool_artifacts.rs` 有模块内测试。任何事件 payload 或持久化格式变更都应同时验证 replay 和 session repository。

## `astrcode-session-projection`

路径：`crates/astrcode-session-projection`

职责：拥有 session 的纯读模型，不做任何存储 I/O。`SessionReadModelProjection` 以事件序列为唯一输入，把 durable facts fan-out 到 model context、展示、执行和 child-agent 子投影；消息按原始顺序统一容纳 user、assistant、tool 与 synthetic context，不按角色拆 projection。

主要模块：

- `model`：组合 `SessionReadModel`，定义 identity、stats、`SessionSummary` 和跨子投影查询。
- `model_context`：system prompt、provider-visible 消息、usage、compact 元数据，以及 rewrite fingerprint 校验和前缀替换。
- `presentation`：首条用户消息、artifact、错误与 recap 等展示事实。
- `execution`：phase、未结 turn、pending input、tool call、approval 和 active step。
- `agents`：父 session 可见的 child-agent link 与终态。
- `reducer`：事件序列校验、`PreparedProjectionBatch` 两阶段校验、batch/replay/summary，并按固定顺序把已校验事件分派给各子投影。
- `session_lineage`：带环检测的父会话链异步遍历（`collect_parent_chain`）。
- `transcript_walk`：零分配的借用 transcript 视图遍历（`walk_sequenced_messages` / `walk_persisted_messages`）。

依赖边界：只依赖 `astrcode-core` 和序列化基础库，不依赖 storage、session runtime 或 server。

测试线索：模块测试覆盖多样事件 replay、tool 终态与未答调用校验、approval、compact、agent session 与父链防环遍历（`SessionSummary` 支持序列化，完整 `SessionReadModel` 仅通过 EventLog replay 重建）。

## `astrcode-context`

路径：`crates/astrcode-context`

职责：负责 provider-ready 上下文构建：system prompt 组装、token 预算、消息裁剪、LLM compact 和 compact 后上下文补充。

主要模块：

- `prompt_engine`：12 段 system prompt 组装（前 4 稳定段 + 后 8 动态段）、规则文件加载（支持 `AGENTS.md` → `CLAUDE.md` 回退与工作区子目录嵌套规则发现）和 provider message 分组；格式异常的自定义 prompt 会完整回退为单条 system message。
- `context`、`context_assembler`：`ContextSnapshot`（锚定 `Arc<LlmMessage>` 估算与归一化）及 `should_auto_compact` 触发判定。
- `token_budget`、`token_estimate`：启发式 token 估算、compact 阈值与单次请求输出预算门控。
- `compaction`：三层 compact 主流程。包含 `compaction/prune`（无 LLM 工具结果头尾剪枝微压缩）、缓存前缀复用的全量/增量 LLM 摘要、XML `<summary>` contract 解析、确定性 fallback、PTL 降级重试，以及 `compaction/post_compact`（将扩展在 `PreCompact` 贡献的 `CompactRetainedContext` 按数量与 token 预算渲染为 `<post_compact_context>`）。

依赖边界：依赖 `astrcode-core`；不持有 provider，不直接执行 LLM 请求。compact 的 LLM 调用通过闭包注入，保持上下文层无状态。

测试线索：`benches/context_snapshot.rs` 覆盖零拷贝基准；`prompt_engine`、`context`、`context_assembler`、`compaction/*`、`token_budget` 有模块内单元测试。改 compact contract 或 prompt section 顺序时必须跑相关测试。

## `astrcode-session`

路径：`crates/astrcode-session`

职责：会话运行时核心。它把持久 session、运行时状态、LLM 请求、工具管线、权限链、compact、事件发布串成一个 turn 执行流程。

主要公开入口：

- `Session`、`SessionCreateParams`、`SessionError`：session handle 和创建参数。
- `SessionRuntimeState`：同一 session 的进程内共享状态和事件排序边界。
- `SessionRuntimeServices`、`SessionExtensionPorts`：server composition root 注入的 context、窄 extension ports、post-compact enrichment 等能力；工具 catalog 只来自当前 extension generation。
- `ToolRegistry`：由单个 turn 显式持有的不可变工具快照；session 只应用 durable selection，不拥有发现缓存。
- `TurnHandle`、`TurnOutput`、`RunTurnResult`：turn 运行和停止控制。

主要模块：

- `session`、`session_lifecycle`、`session_prompt`、`session_turn`、`session_blobs`：session 对象、payload 级事件写入、子会话事务创建、初始提示词冻结、turn 启动与附件外置。
- `session_event_sink`：每个 session 一条 durable/live 有序发布管线（durable 支持至多 32 条同批合并，best-effort live 旁路直出）。
- `session_runtime`、`session_resource_store`：进程内 runtime state，持有 event sink、file observation store、审批状态、`micro_compact_watermark` 与工具快照缓存。
- `session_runtime_services`：跨 session 共享的运行时服务。
- `session_extension_ports`：runtime snapshot、tool catalog、prompt contribution、turn hooks、turn extension view、session operations 窄端口。
- Extension Runtime 按 generation 与 scope 缓存完整 catalog，并拥有 partial TTL 与 single-flight；session 仅把选择结果冻结进本轮 registry。
- `runtime_stability`：在扩展发布期间以有截止时间的封顶退避等待稳定 generation。
- `tool_registry`：工具定义、执行句柄和 prompt metadata 的不可变快照。
- `turn_context`、`turn_handle`：单 turn 上下文、停止控制与错误类型。
- `turn_runner`、`turn_stages`：`TurnLoop` 主循环和阶段划分。
- `llm_stream`：LLM 流处理与 `provider_request_error` 零输出重试；当轮 provider 请求快照由 `turn_stages` 持有。
- `tool_pipeline/{mod,prepare,events,execute,commit}`：工具调用预处理（含 `ToolPlan`、`PreToolUse`、`PermissionChain`）、声明、并行/串行调度、执行与提交（含 `PostToolUse`、大结果落盘 artifact）。
- `tool_exec`、`tool_results`、`tool_deduplicator`、`deferred_tools`：单个工具执行、file observation store、单条 30 KB inline/artifact 策略、去重与延迟激活工具。
- `permission/*`：默认权限链，包括配置 allow/deny/ask、工具选择、yolo、敏感文件、进程资源、opaque 资源与兜底放行，外加会话级审批历史。
- `compaction/pipeline`：manual、auto、reactive 共用的同步 compact 状态机；负责 hook、重读 projection、摘要、token、保留上下文渲染、durable 提交和唯一终态通知。
- `compaction/turn`、`compaction/manual`：分别负责 turn 内阈值/reactive 编排和空闲 manual 入口。
- `compaction/persistence`：追加 `TranscriptRewritten` 并 fsync EventLog（不额外生成 checkpoint 文件）。
- `compaction/circuit_breaker`：维护 auto LLM compact 的熔断状态（熔断打开时降级为 `use_llm = false` 确定性压缩）。
- `projection_context`：从 projection 映射当前 provider `ContextSnapshot`，不把 context 组装职责下沉到 projection crate。
- `steer`：运行中注入用户消息。
- `turn_publish`、`payload`：turn 事件 ingress、storage projection 读取和 payload 构建。

Compact 调用链只传递 `CompactStrategy`；trigger 与 manual 的 `keep_recent_turns` 由 strategy
唯一派生，避免多个可冲突参数描述同一次 compact。turn 归属由 hook call context 携带，
pipeline 不再接收第二份 `turn_id`。前端同样不复制 conversation phase：服务端
`ConversationControlStateDto.phase` 是远端事实，本地只叠加请求尚未到达 live event 的
`compactSubmitting` 短窗口。

依赖边界：仅依赖 `astrcode-core`、`astrcode-context`、`astrcode-storage` 和 `astrcode-session-projection`。它与 `astrcode-extension-sdk`、`astrcode-extensions`、`astrcode-runtime`、`astrcode-server` 及所有具体扩展完全解耦，仅面向 `astrcode-core::runtime_ports` 执行；`astrcode-runtime` 在 composition root 通过 `SessionRuntimeServices` 注入这些能力。

测试线索：`tests/session_resume.rs`、`tests/ssot_turn_history.rs`、`tests/compact_persist_conflict.rs` 覆盖恢复、历史唯一事实源和 compact 并发；`compaction/pipeline/tests.rs` 覆盖 hook、fsync、checkpoint 与唯一终态顺序；模块内测试覆盖权限链、工具 JSON 修复、工具结果、turn 发布等。

## `astrcode-extension-sdk`

路径：`crates/astrcode-extension-sdk`

职责：纯扩展作者与宿主域 API 的稳定公开契约。进程内内置扩展直接依赖它；s5r 子进程扩展以 `astrcode-extension-worker` 为运行时入口，并在需要 worker prelude 未导出的 SDK 模块时直接依赖它。两类扩展都不依赖宿主内部 crate。

主要模块：

- `extension`：扩展 trait、hook、registrar、HTTP/event 契约、host-attributed call context、namespaced paths 和能力声明。
- `tool`：core 工具契约与扩展专用的私有字段 `ToolContext` / `ToolPlanContext`。
- `host`：按能力和调用上下文裁剪的 12 个类型化宿主域客户端，包括 `model`、`session_control`、`session_history`、`session_state`、`storage`、`session_inspect`、`tool_results`、`workspace`（含 `workspace_patch`）、`process`、`network`、`services` 和 `extension_http`。
- `model_stream`：渐进式模型输出流抽象。
- `llm`、`permission`、`config`（含配置 JSON patch 与密钥脱敏辅助）、`event`、`types`、`message_attachment`：按扩展需要 re-export 或封装的稳定 core 契约。
- `discovery`、`frontmatter`、`hostpaths`、`runtime_ports`、`shell`、`time`、`transport`：对 `astrcode-core` 同名原语的稳定 re-export。
- `builder`：进程内扩展与 worker 共用的定义辅助构建器。
- `manifest`：扩展 manifest 校验。
- `wire`：稳定错误码（`WireErrorCode`）、Host operation catalog 与跨边界命令/会话/工具结果 DTO（S5R 子进程帧编解码、握手 manifest/协议消息与 hook/plan 线缆 DTO 位于 `astrcode-s5r-runtime`）。
- `session`：扩展侧 `tool_selection_to_dto` 转换辅助（完整会话 DTO 位于 `wire::session`）。
- `testing`：只在 `testing` feature 下导出的 context builder（`ToolContextBuilder`、`CommandContextBuilder`、`HttpContextBuilder`、`HookContextBuilder`）。

依赖边界：只依赖 `astrcode-core`。两类扩展都通过 capability-gated typed host API 访问宿主能力；运行时负责注入不可伪造的 extension/session/turn 归属。

测试线索：`builder.rs`、`manifest.rs` 等有单元测试。修改 SDK 类型等同修改扩展 ABI，需要同步内置扩展和 s5r 测试。

## `astrcode-s5r-runtime`

路径：`crates/astrcode-s5r-runtime`

职责：S5R 3.0 子进程线缆协议与运行时基础设施，承载宿主（`astrcode-extensions`）与子进程 worker（`astrcode-extension-worker`）共用的长度前缀帧编解码（`wire::frame`）、握手 manifest 与协议消息（`wire`）、S5R hook/tool-plan 载荷 DTO（`s5r`）、角色化 `Peer` 握手状态机（`peer`）、多路复用异步读写/流式/取消 I/O driver（`peer_runtime`），以及开启 `conformance` feature 时的 `s5r-conformance` 线缆验收二进制。

依赖边界：只依赖 `astrcode-extension-sdk`；工作区内仅允许 `astrcode-extensions` 与 `astrcode-extension-worker` 依赖它，不属于进程内扩展作者直接使用的 API 面。

## `astrcode-extension-worker`

路径：`crates/astrcode-extension-worker`

职责：s5r worker（子进程）侧运行时。磁盘扩展实现 `astrcode-extension-sdk` 的标准 `Extension` 与 `Registrar` 契约，通过 `astrcode-extension-worker` 将其编译并适配到 S5R 3.0 线缆协议（来自 `astrcode-s5r-runtime`）。

主要模块：

- `lib`：公开入口 `run_stdio` 与 `run_transport`，驱动 `impl Extension` 的握手、激活、后台任务和关闭。
- `manifest`：调用 `Extension::manifest` 与 `Registrar::finish` 生成严格类型的 `InitializeManifest` 与本地 handler 索引。
- `dispatch`：实现 `PeerInvokeHandler`，处理 `handler.invoke`（工具/命令/hook/service/HTTP）、配置接口（`s5r.config.view` / `s5r.config.update`）以及 `testing` 特性下的一致性探针。
- `host`：将 `PeerHandle` 适配为 `ExtensionHost`（`HostInvoker`）与 `CustomEventSink`，并为 `ExtensionStartContext::tasks()` 中的后台任务提供激活后延迟就绪的 `DeferredPeerHostApi`。
- `error`：将 `RegistrationError` / `ExtensionError` / `PeerError` 无损映射为 S5R `ErrorPayload`。
- `testing`：只在 `testing` feature 下导出的 `HostApi`、`host_from_api` 与 `invoke_host` 测试接缝；不进入默认生产 API。

依赖边界：只依赖 `astrcode-extension-sdk` 和 `astrcode-s5r-runtime`，不依赖宿主内部 crate。

测试线索：`host.rs`、`manifest.rs` 与 `dispatch.rs` 内置单元测试与双向内存传输集成测试，覆盖 manifest 规范化、生命周期任务启动与 handler 分发。

## `astrcode-extensions`

路径：`crates/astrcode-extensions`

职责：扩展和 hook 系统的宿主实现。它负责加载内置/外置扩展、构建 host router、分发生命周期事件、执行 blocking/non-blocking/advisory hook，并运行 s5r 子进程扩展。

主要模块：

- `loader`：扩展源 `ExtensionSource`、加载上下文、加载结果和多源加载。
- `runner`：扩展生命周期、generation 发布、partial tool catalog、hook 分发、工具/命令/状态注册执行；维护 typed decision hook 的优先级排序和短路语义。
- `host_router`：把扩展请求路由到宿主能力，例如 session、storage、provider、event 等。
- `extension_manifest`：本地扩展 manifest 解析和验证。
- `process_supervision`：跨平台受监管子进程树生命周期管理（Windows Job Object / Unix process group + `PR_SET_PDEATHSIG`）。
- `s5r_ext`：s5r 子进程扩展协议、session、加载和运行。

依赖边界：依赖 `astrcode-core`、`astrcode-session-projection`、
`astrcode-storage`、`astrcode-extension-sdk` 和 `astrcode-s5r-runtime`。它不依赖 `astrcode-context` 或某个
具体内置扩展；内置扩展组合在 `astrcode-bundled-extensions`。

测试线索：`tests/loader_integration_test.rs`、`tests/s5r_e2e_test.rs`、`tests/workspace_read_security.rs` 覆盖加载、s5r 端到端和 workspace read 安全边界；`tests/s5r-guest` 是测试用 guest 程序。

## `astrcode-bundled-extensions`

路径：`crates/astrcode-bundled-extensions`

职责：第一方内置扩展的组合根（L5）。`astrcode-extensions` 负责运行时机制，本 crate 负责决定哪些第一方扩展被链接进二进制、按什么顺序加载，以及统一校验内置扩展配置。

主要内容：

- `BundledExtensionSource`：实现 `ExtensionSource`，根据配置状态返回启用的扩展。
- `bundled_extensions`：按优先级返回扩展列表，早注册的扩展在工具名冲突时有优先权。
- `bundled_extension_ids`：返回当前 feature 编译进来的扩展 id。
- `validate_bundled_extension_configs`：统一校验所有已编译内置扩展的配置（不依赖是否启用）。
- `extension_enabled`：统一配置显式值和默认启用策略。`astrcode.memory`、`astrcode-channels` 默认关闭，其他扩展默认启用。

Feature：

- `default` 包含全部 13 个第一方扩展：`agent-tools`、`coding`、`lsp`、`mcp`、`skill`、`todo-tool`、`mode`、`ask-user`、`goal`、`memory`、`channels`、`web-tools`、`future-tasks`。
- 其中 4 个轻量纯 SDK 扩展对应的 feature 按需开启 `astrcode-builtin-extensions/<feature>`，其余 9 个 feature 按需引入各自的 `astrcode-extension-*` crate，便于裁剪二进制。

依赖边界：依赖 `astrcode-builtin-extensions`、各 `astrcode-extension-*` crate 以及 `astrcode-extensions`/`astrcode-extension-sdk`。这是生产依赖图中唯一允许直接依赖具体第一方扩展的组合根。

测试线索：单元测试覆盖默认启用策略、显式配置优先级、strict tool use 约束与配置校验。

## `astrcode-builtin-extensions`

路径：`crates/astrcode-builtin-extensions`

职责：合并承载 4 个不引入重型外部 I/O 栈的第一方轻量纯 SDK 内置扩展。每个子模块对应一个独立的 `Extension` 实例与同名 Cargo feature（默认全部启用），保持各自的扩展 ID、能力声明与隔离状态目录不变：

- `agent_tools`（扩展 ID：`astrcode-agent-tools`，feature：`agent-tools`）：提供 `agent` 工具，声明 `SessionControl`、`SessionHistory` 与 `ProcessSpawn`，支持同步等待（`waitForResult=true`）或后台运行（`false`）派生子 session，支持 `forkContext`（继承父会话冻结提示词与前缀）、`isolation="worktree"`（自动创建与回收干净 git worktree）及 `outputSchema`（JSON Schema 校验与一次性无工具修复轮），并在 `PromptBuild` 阶段注入工作区与用户目录中发现的 Agent 列表。
- `goal`（扩展 ID：`astrcode-goal`，feature：`goal`）：提供 Codex-style 会话目标状态机（`getGoal`、`createGoal`、`updateGoal` 工具与 `/goal` 命令），声明 `SessionHistory`、`ProviderRequest`、`TurnContinuationControl`，持久化于 `<session>/extension_data/astrcode-goal/goal/goal-state.json`，支持非缓存 token 预算统计与 `ContinueAfterStop` 自动续跑。
- `skill`（扩展 ID：`astrcode-skill`，feature：`skill`）：声明 `WorkspaceRead`，发现 `SKILL.md` 并缓存索引，在 `PromptBuild` 注入简短 skill 索引，按需通过 `Skill` 工具或动态注册的 skill slash command 加载完整技能正文。
- `todo_tool`（扩展 ID：`astrcode-todo-tool`，feature：`todo-tool`）：声明 `ProviderRequest`、`ToolIntercept`，提供 `todoWrite` session-local 进度列表（`<session>/extension_data/astrcode-todo-tool/todos/progress.json`），执行单 `in_progress` 与验证提醒规则，并在长时间未更新时经 `BeforeProviderRequest` 追加提醒。

依赖边界：workspace 内只依赖 `astrcode-extension-sdk`（`dev-dependencies` 启用 `astrcode-extension-sdk/testing`），不依赖任何宿主内部 crate。

测试线索：各子模块包含单元测试；`tests/goal_lifecycle.rs` 覆盖 goal 生命周期、续跑与预算边界。

## `astrcode-extension-ask-user`

路径：`crates/astrcode-extension-ask-user`

职责：独立第一方扩展（扩展 ID：`astrcode-ask-user`），提供 `askUser` 结构化提问交互，声明 `AuthenticatedHttp` 与 `EmitEvents`，维护 `(session_id, call_id)` 并发安全挂起表，通过 `/api/extensions/astrcode-ask-user/sessions/{sessionId}/questions` 与 live-only `ask_user.pending` / `ask_user.resolved` 事件完成回答、拒绝、超时或取消收口。

依赖边界：workspace 内只依赖 `astrcode-extension-sdk`。

## `astrcode-extension-mode`

路径：`crates/astrcode-extension-mode`

职责：独立第一方扩展（扩展 ID：`astrcode-mode`），提供 Code / Plan 运行模式切换（`switchMode`、`upsertSessionPlan` 工具、`/mode` 命令、`shift+tab` 快捷键与 `mode` 状态栏项），声明 `ProviderRequest`、`ToolIntercept`，状态与计划持久化在 `<session>/extension_data/astrcode-mode/`，通过 `PreToolUse` 执行只读限制、通过 `BeforeProviderRequest` 注入模式切换提示以保持 system prompt KV cache 稳定。

依赖边界：workspace 内只依赖 `astrcode-extension-sdk`。

## `astrcode-extension-coding`

路径：`crates/astrcode-extension-coding`

职责：作为普通第一方扩展提供 10 个工作区与受监管进程工具：`read`、`read_tool_result`、`write`、`edit`、`patch`、`glob`、`grep`、`shell`、`shell_poll` 与会话级持久 `shell_session`（复用 `HostProcessLifetime::Session`），并在 `compact.rs` 中经 `PreCompact` 保留活跃文件与进程上下文。schema、展示语义和工具级编排属于本 crate；路径约束、原子文件操作、artifact ID 解析、受监管进程、增量输出与生命周期所有权属于 Host。交互式 PTY 不在产品能力中：迁移前评估的 portable-pty 无法让 Host 在 spawn 前跨平台建立可证明的进程树所有权，因此最终没有保留该依赖或降级实现。

关键边界：只依赖 `astrcode-extension-sdk`，不直接访问 filesystem、artifact storage 或 process API。每个工具都先返回 `ToolPlan`，再由 session 完成权限与 lease，执行时 Host 对具体 operation 二次校验 lease。工具参数不包含 `maxOutputTokens` 一类平台调优字段；Host 有界增量读取与 session 统一 inline/artifact 预算对所有扩展提供相同结果控制。持久化结果通过 `ToolResultClient` 和 session-scoped opaque `artifactId` 读取，不伪装成 workspace path。

测试线索：SDK registration 测试覆盖工具集合、严格 schema、能力声明和 plan；宿主集成测试（如 `crates/astrcode-runtime/tests/coding_shell_test.rs`）覆盖 workspace/process 与 `shell_session` 的真实 Host 路由。

## `astrcode-extension-future-tasks`

路径：`crates/astrcode-extension-future-tasks`

职责：第一方定时与一次性任务调度扩展（扩展 ID：`astrcode-future-tasks`，默认启用）。基于单文件 SQLite WAL 数据库（`~/.astrcode/extension_data/astrcode-future-tasks/future_tasks.db`）管理 5 字段 cron（支持 IANA 时区）与一次性 `runAt` 任务，到点后通过宿主 `SessionControl` 创建独立 root session 并提交 turn，同时提供 Workbench 主导航管理面板。

主要模块：

- `db`：SQLite WAL 持久化、重启中断运行记录回收与原子认领到期任务（`claim_due_tasks`）。
- `schedule`：基于 `jiff` 的 5 字段 cron 与 IANA 时区下次触发时间计算。
- `scheduler`：`FutureTaskRuntime` 后台调度循环（15 秒周期 + `Notify` 即时唤醒、最多 2 路并发运行）。
- `tool`：`future_task` 统一工具（`create` / `edit` / `delete` / `list`）。
- `http_api` 与 `ui/`：7 条鉴权管理路由（`/overview`、`/tasks`、`/tasks/{id}`、`/tasks/{id}/run`、`/runs`）与内置 PrimaryNav Workbench Webview（`future-tasks`）。

能力声明：`SessionControl`、`AuthenticatedHttp`。

依赖边界：workspace 内只依赖 `astrcode-extension-sdk`；拒绝非空配置段。

测试线索：模块内单元测试覆盖 cron/时区调度、SQLite 到期原子认领、并发限流、工具参数与 HTTP 路由。

## `astrcode-extension-lsp`

路径：`crates/astrcode-extension-lsp`

职责：纯 SDK 语言服务器协议（LSP）客户端扩展（扩展 ID：`astrcode-lsp`），提供统一的 `lsp` 代码智能工具（定义跳转 `goToDefinition`、引用查找 `findReferences`、悬停类型 `hover`、文档与工作区符号 `documentSymbol` / `workspaceSymbol`、push/pull 诊断回退 `diagnostics`）。

主要模块：

- `framing`：标准 `Content-Length` JSON-RPC 2.0 stdio 帧编解码。
- `client`：`LspServerPool` 与单连接多路复用会话，自动应答服务端反向请求（如 `workspace/configuration`、`client/registerCapability`）避免死锁，并在 `SessionShutdown` 清理子进程。
- `servers`：内置多语言默认启动规格（如 `rust-analyzer`、`typescript-language-server`、`pyright-langserver`、`gopls`、`clangd`）与 `extensions.astrcode-lsp.servers` 自定义覆盖、路径/URI 转换。
- `lib.rs`：扩展入口、配置校验与 `lsp` 工具注册。

能力声明：`WorkspaceRead`、`ProcessSpawn`。

依赖边界：workspace 内只依赖 `astrcode-extension-sdk`，子进程通过宿主 `ProcessSpawn` 能力受监管启动。

测试线索：内置帧编解码、URI 转换、配置校验单测，以及 mock stdio LSP server 与本地真实语言服务器端到端测试。

## `astrcode-extension-mcp`

路径：`crates/astrcode-extension-mcp`

职责：把 MCP server 暴露为 AstrCode 工具。它负责从配置发现 MCP server、预热进程池、列出工具、规范化工具名、提供 `tool_search_tool` 延迟发现，并执行具体 MCP 工具调用。

主要模块：

- `config`：读取全局和 workspace MCP 配置，生成 server 配置和诊断。
- `pool`：MCP process pool，负责启动、复用、健康检查、shutdown、call/list tools。
- `protocol`：MCP JSON-RPC 协议类型、tool/call result 渲染。
- `names`：MCP server/tool 名规范化为 `mcp__server__tool`。
- `search`：BM25/关键词式工具搜索和 `tool_search_tool` 输出。
- `http_client`：HTTP transport client 支持。
- `lib.rs`：扩展入口、缓存、预热 gate、tool discovery、handler、prompt contribution。

关键行为：

- 注册动态工具：一个 `tool_search_tool` 加若干 `mcp__...` 具体工具。
- 工具发现按 working_dir 缓存，启动/SessionStart/SessionResume 时预热。
- 首轮 discovery 会等待初始预热或同步 refresh，避免工具表为空。
- `tool_search_tool` 使用 deferred discovery metadata；模型先检索 schema，再调用具体工具。
- 重名或非法规范化工具名会记录 diagnostics 并跳过。

能力声明：`WorkspaceRead`、`ProcessSpawn`、`NetworkClient`。

依赖边界：只依赖 `astrcode-extension-sdk`。MCP 进程和网络访问通过扩展能力声明受宿主管控。

测试线索：单元测试覆盖 MCP 工具名转换、`tool_search_tool` 属性、prompt discovery 指令；`pool`、`protocol`、`search` 也有测试。

## `astrcode-extension-memory`

路径：`crates/astrcode-extension-memory`

职责：多用户、可复用的持久化个人与编程 Agent 记忆底座（扩展 ID：`astrcode.memory`，默认关闭）。基于单文件 SQLite 权威存储与内存多视图索引实现混合召回、自动巩固、版本化下游插件服务与自托管 Workbench 控制台。

主要模块：

- `config`：记忆扩展配置解析、热更新与脱敏视图。
- `db`、`model`：单文件 SQLite 存储（`~/.astrcode/extension_data/astrcode.memory/memory.db`）与一等领域对象（Soul、带快照/回滚的安全隔离 Profile、Semantic 槽位、带原文溯源指针的 Episodic 时间线、Reflective 经验与跨会话 Memo）。
- `memory_index`、`tokenizer`：内存多视图混合检索索引（代码感知 BM25、紧凑 `u32` CJK2 二元分词、按模型隔离的向量空间、双时序图 PPR），以及“不要记住”意图识别。
- `embedding`：可插拔双路线 Embedding（OpenAI 兼容 / Ollama 远程 API 与纯 Rust 本地 `potion-i8`）。
- `engine`、`consolidation`、`profile`、`workers`：核心读写与混合召回引擎、后台巩固/去重任务与受管 worker 生命周期。
- `service`：向下游群聊/个人扩展暴露可复用的版本化插件服务族（`memory.*@1`，如 `memory.session.bind@1`、`memory.recall@1`、`memory.record.upsert@1` 等）。
- `handlers`：注册 `memory_save`、`memory_delete`、`memory_search`、`memory_trace_raw`、`memory_soul_update`、`memory_memo` 工具，以及 `SessionStart`、`SessionDeleted`、`PromptBuild`、实时召回 `ProviderContribution`、`TurnEnd`、`PreCompact` / `PostCompact` 钩子。
- `http_api` 与 `ui/`：鉴权 HTTP 管理接口与内置 6 页签 Workbench 记忆控制台 + 召回调试器。

能力声明：`Model`、`SessionHistory`、`SessionInspect`、`ProviderRequest`、`NetworkClient`、`AuthenticatedHttp`。

依赖边界：workspace 内只依赖 `astrcode-extension-sdk`。

测试线索：各子模块包含单元测试，覆盖 SQLite schema/迁移、多视图索引混合打分、双路线 Embedding、Profile 回滚、`memory.*@1` 服务契约与 HTTP 接口。

## `astrcode-extension-channels`

路径：`crates/astrcode-extension-channels`

职责：外部聊天平台通道桥接扩展（扩展 ID：`astrcode-channels`，默认关闭）。目前同时支持 Telegram Bot API、QQ（OneBot v11）与 QQ 官方机器人（`qqOfficial`），将外部会话消息按统一消息来源（UMO）路由为 AstrCode root session 的 turn 并回传分片回复。

主要模块：

- `config`：`ChannelsConfig` 嵌套配置校验、环境变量密钥解析与热更新（含 `telegram`、`qq`、`qqOfficial` 三段配置）。
- `origin`、`router`、`session_store`：统一来源标识（UMO）规范化、来源白名单/群聊提及唤醒门控、UMO 到会话的持久化绑定路由、`LifecycleEvent::SessionDeleted` 级联清理，以及可选接入 `memory.session.bind@1` 服务。
- `message_store`、`service`：插件自持的 SQLite WAL 消息绑定表（`channel-messages.db`，启用 `auto_vacuum = INCREMENTAL`，仅保存 `(session_id, message_id)` 外键与外部平台消息元数据、不复制消息正文），向下游扩展暴露版本化查询服务 `channels.message.batch_get@1` 与 `channels.message.resolve@1`。
- `telegram`：Telegram Bot API `getUpdates` 长轮询、typing 状态与消息收发（含出站 `message_id` 捕获）实现。
- `qq`：OneBot v11 WebSocket 连接中心（`OneBotConnectionHub`）、协议解析与收发（含出站 `data.message_id` 捕获）实现。
- `qq_official`：QQ 官方机器人网关鉴权、事件加解密与 API 传输（含出站 `id` 捕获）实现。
- `chunking`、`status`：按平台字数上限智能切分长回复，以及通道运行计数、连接健康度与未授权拦截审计。
- `http_api` 与内置 Workbench 视图：暴露 `/status`、`/sessions`、`/sessions/unbind`、`/rejected` 等鉴权管理路由与通道状态面板。

能力声明：`InputDelivery`、`NetworkClient`、`AuthenticatedHttp`（并声明对 `memory.session.bind@1` 的可选服务依赖，对外提供 `channels.message.batch_get@1` 与 `channels.message.resolve@1` 服务）。

依赖边界：workspace 内只依赖 `astrcode-extension-sdk`。

测试线索：单元与异步集成测试覆盖三类平台配置校验、密钥脱敏、UMO 路由与解绑、未授权拦截记录、群聊唤醒规则、长消息分片、出站平台消息 ID 捕获、`channels.message.*@1` 服务契约与 `SessionDeleted` 级联清理。

## `astrcode-extension-web-tools`

路径：`crates/astrcode-extension-web-tools`

职责：提供网络信息获取工具：`web-search` 和 `fetch-url`。适合需要当前公开网页信息的任务，避免把网络能力放入核心工具层。

主要模块：

- `config`：扩展 id、工具名、搜索/抓取配置。
- `web_search`：搜索请求、结果类型、查询执行、搜索结果渲染。
- `fetch_url`：通过宿主 `NetworkClient` 抓取 URL、正文提取与二进制内容类型拒绝、可选宿主 `ModelClient` 摘要处理、结果渲染。
- `url_guard`：URL 形态与 scheme 校验（长度限制、仅允许 HTTP(S)、禁止内嵌凭据、HTTP 升级 HTTPS 与同源/`www.` 重定向判定）；localhost / 私网等 SSRF 目标拦截由宿主 `NetworkClient` 统一强制执行。
- `cache`：fetch URL 缓存，支持 TTL、条数和字节上限。
- `preapproved`：预批准域名或来源策略。
- `lib.rs`：扩展入口、共享配置、宿主 `NetworkClient` / `ModelClient` 注入、工具与内置网络搜索 Workbench 视图注册。

关键行为：

- `web-search` 并行执行，参数支持 `query`、`maxResults`、`allowedDomains`、`blockedDomains`。
- `fetch-url` 并行执行，参数为 `url` 和 `prompt`。
- `fetch-url` 由 `url_guard` 校验 URL 形态、HTTP(S) scheme 与重定向边界，由宿主 `NetworkClient` 强制拦截 localhost/私网等 SSRF 地址，并在抓取阶段拒绝二进制内容类型；缓存命中保留首次请求的最终 URL，并按实际最终来源重新应用预批准规则。
- 抓取结果可通过宿主 `ModelClient`（`Model` 能力）依据 prompt 做提取/总结。
- 工具结果 metadata 只携带 URL、数量、缓存状态等展示/诊断信息。

能力声明：`NetworkClient`、`Model`。

依赖边界：只依赖 `astrcode-extension-sdk`。

测试线索：`web_search.rs`、`fetch_url.rs`、`url_guard.rs`、`cache.rs` 覆盖查询、抓取、缓存和安全边界。

## `astrcode-runtime`

路径：`crates/astrcode-runtime`

职责：无传输层应用内核（L6）。它把 session runtime、storage、AI provider、extension runtime 与 bundled extensions 组装成完整的进程内应用内核，承载会话生命周期、turn 调度、配置管理、子会话协调、斜杠命令执行与领域事件总线，供上层协议网关复用。

主要模块：

- `bootstrap`：内核引导、配置合并与覆盖、`ServerRuntime`、`RuntimeApp`、`BootstrapOptions`、`bootstrap_with` 及 `HostRouter` 绑定。
- `config_manager`：配置读取、热重载，并在 composition root 组装 provider、extensions、tools 和 post-compact 能力。
- `session_manager`：根/子/fork session 创建、打开、恢复、列表、删除、recycle/restore 与转换门控。
- `turn_scheduler`：active execution 唯一 owner，提供 `deliver_input`（`StartNew`、`InjectOnly`、`InjectIfRunningElseStart`、`QueueIfRunningElseStart`）、FIFO 排队、协作式 abort 与 stale repair。
- `turn_registry`：进程内活跃 turn 索引与状态对齐。
- `child_session`：子 session 生命周期、后台 agent 完成回调与回收策略。
- `session_operations`：给扩展宿主注入的、带 session 树访问边界校验的操作实现。
- `session_command_service`、`session_command_contract`：与协议无关的会话与斜杠命令执行服务及错误契约（`HandlerError`）。
- `runtime_event_bus`：无协议领域事件总线（`RuntimeEventBus`、`RuntimeNotification`、`StreamingSnapshot`）。
- `workspace`：`WorkspaceService` 工作区文件树、读写、搜索与 git 变更视图（供 IDE 工作台与 HTTP `/api/workspace/*` 使用）。
- `attachment_preparation`、`delivery_gates`、`queue_drains`、`task_utils`：附件准备、每会话操作串行门控与排队排空内部支撑模块。
- `test_support`：`testing` feature 下的内存存储与测试引导辅助。

依赖边界：依赖 `astrcode-core`、`astrcode-ai`、`astrcode-context`、`astrcode-storage`、`astrcode-session-projection`、`astrcode-session`、`astrcode-extensions`、`astrcode-extension-sdk` 和 `astrcode-bundled-extensions`。`scripts/check-deps.py` 强制禁止它依赖 `astrcode-protocol`、`astrcode-server` 或 `astrcode-cli`。

测试线索：`tests/session_operations_test.rs`、`tests/turn_scheduler_behavior_test.rs` 覆盖扩展会话操作与 turn 调度/排队/取消语义；各子模块包含单元测试。

## `astrcode-server`

路径：`crates/astrcode-server`

职责：基于 `astrcode-runtime` 的协议网关（L7）。将无协议应用内核适配为 HTTP/SSE（Axum）与 ACP（Agent Client Protocol）两种外部传输面。

目标：

- lib：`astrcode_server`
- bin：`astrcode-http-server`，HTTP/SSE 与 WebSocket ACP（`/api/acp`）server 入口（亦用作桌面端 sidecar）。

主要模块：

- `bootstrap`：重导出 `astrcode-runtime` 引导原语（`RuntimeApp`、`BootstrapOptions`、`bootstrap_with` 等）。
- `protocol_mapping`：将内核模型/命令面映射为 HTTP DTO。
- `acp`：Agent Client Protocol v1 网关核心（`serve_acp_connection` 供 stdio 与 WebSocket 复用，`run_acp_server` 供独立 stdio 使用），覆盖会话生命周期（`new`/`list`/`load`/`resume`/`close`/`delete`）、模式/模型配置、多模态 prompt、工具审批桥接、历史回放与富 `SessionUpdate` 事件映射。
- `http`：Axum HTTP server、loopback `Host` 校验、共享 daemon 生命周期与租约协调（`GET /api/daemon/status`、`GET /api/daemon/lease`）、SQLite WAL 物化分页读模型（`http/conversation_timeline`）、SSE stream（含 `http/stream/replay` 游标回放与 `http/stream/child_sessions` 子会话投影）、WebSocket ACP（`GET /api/acp`）、REST routes 与 conversation projection。
- `test_support`：`testing` feature 下的测试辅助。

依赖边界：依赖 `astrcode-runtime`、`astrcode-protocol`、`astrcode-infra`（启用 `log`、`daemon` feature），以及 `astrcode-core`、`astrcode-context`、`astrcode-session`、`astrcode-session-projection`、`astrcode-storage`、`astrcode-extensions`、`astrcode-extension-sdk`、`astrcode-bundled-extensions`。

测试线索：`tests/http_routes.rs` 与 `tests/daemon_lifecycle.rs` 覆盖 HTTP 路由、SSE、WebSocket ACP 及共享 daemon 多客户端租约/宽限期关机契约；模块内测试覆盖协议映射、HTTP projection 与 ACP 转换。

## `astrcode-cli`

路径：`crates/astrcode-cli`

职责：命令行入口和 TUI（L8）。默认 workspace member 是它，产物名为 `astrcode`，提供 `tui`（默认）、`exec`、`server`、`daemon`、`acp`、`version` 子命令。

主要模块：

- `main.rs`：CLI 参数解析和子命令入口。
- `daemon.rs`：共享后台常驻服务管理（`status` / `start` / `stop` / `install` / `uninstall`），支持 Linux `systemd --user`、macOS `LaunchAgent` 与 Windows 用户级启动项。
- `exec.rs`：非交互式单次执行模式（支持 `--jsonl`）。
- `transport.rs`：进程内直连层（`InProcessRuntime` 与 `NotificationStream`），引导 `RuntimeApp` 后直接调用 `SessionCommandService` 并订阅 `RuntimeEventBus` 广播通知，无需子进程或跨进程序列化。
- `tui/`：全屏交互式 TUI 实现，拆分为 `mod`、`actions`、`clipboard`、`commands`、`composer`、`events`、`markdown`、`overlays`、`state`、`theme`、`transcript`、`view`。

依赖边界：TUI 与 exec 直接依赖 `astrcode-runtime`、`astrcode-core`、`astrcode-session-projection` 与 `astrcode-infra`（启用 `log`、`daemon` feature）；`server` / `daemon` / `acp` 子命令复用 `astrcode-server` 与 `astrcode-protocol`；`scripts/check-deps.py` 明确禁止它依赖 `astrcode-extension-sdk` 或 `astrcode-eval`。

测试线索：`transport.rs` 与 TUI 各子模块包含丰富的单元测试，覆盖进程内引导/通知流、viewport、render spec、streaming chunking、session picker 与 child agent store。

## `astrcode-eval`

路径：`crates/astrcode-eval`

职责：独立 Agent 任务与 SWE-bench 评测框架（L8），同时提供库与独立二进制 `[[bin]] name = "astrcode-eval"`（通过 `cargo run -p astrcode-eval -- ...` 调用），不进入日常 CLI 发布二进制。

主要模块：

- `main.rs`：`astrcode-eval` 独立命令行入口，定义通用任务评测、SWE-bench 容器评测与 `--internal-bench` 内部性能基准参数。
- `case`、`setup`：`EvalCase`、judge 配置、数据集加载与评测工作区准备。
- `runner`、`client`：`EvalRunner` 并发调度与面向被测 HTTP 服务的 `EvalClient`。
- `swebench_instance`、`adapter`：SWE-bench 数据集接入（JSON/JSONL/Parquet）、`BenchmarkAdapter` 抽象与 Docker 隔离容器逐例求解器。
- `internal_bench`：零网络内部性能与可扩展性评测套件（子进程隔离、真实 Peak RSS 采集、六条核心用户路径基准、复杂度/零拷贝不变量门禁与 17 机型跨机缩放 `report.html` 生成）。
- `judge`、`metrics`、`report`：评分判定、事件日志指标采集与 JSON/Markdown 结构化报告。

依赖边界：外部任务评测通过 `astrcode-protocol` 作为纯 HTTP 协议消费者运行；`internal_bench` 额外直连下层领域与存储引擎（`astrcode-core`、`astrcode-session-projection`、`astrcode-context`、`astrcode-storage`、`astrcode-session`）做确定性微基准，仍不依赖 `astrcode-runtime`、`astrcode-server` 或扩展层。

使用 `cargo run -p astrcode-eval -- --swe <dataset>` 读取本地或远程 Parquet 时，请先激活 Python 虚拟环境并运行 `python -m pip install pyarrow`。运行评测或该模块测试时保持虚拟环境激活。读取器通过 PATH 查找 Unix 的 `python3` 或 Windows 的 `python`；JSON 和 JSONL 输入由 Rust 直接读取。

测试线索：模块内单元测试覆盖数据集解析、checkpoint 续跑、Docker 命令组装与指标汇总；评测 fixture 位于 `eval-tasks/fixtures/*`。

## `astrcode-desktop`

路径：`src-tauri`

职责：Tauri v2 桌面壳（L8）。作为 workspace 成员 binary，负责附着或按需拉起共享本地后台 daemon、维护桌面端系统托盘与 WebSocket 租约，并向 React 前端暴露 Tauri commands。

主要模块：

- `main.rs`、`startup.rs`：Tauri app builder、窗口关闭隐藏至托盘与 macOS `Reopen` 唤起编排。
- `tray.rs`：跨平台系统托盘（Windows 托盘、macOS 菜单栏、Linux AppIndicator），展示后台状态并提供显示窗口、重连、退出与停服菜单。
- `commands.rs`：Tauri command，包含共享 daemon 优先复用/按需拉起（`DaemonConnectionState`）、WebSocket `ClientLease` 保活、窗口控制等。
- `instance.rs`：单实例协调、运行时目录锁文件与已有窗口唤起/复用。
- `build.rs`：Tauri build hook。

关键行为：

- 通过 OS 运行时目录的双锁（`daemon.lock` / `bootstrap.lock`）和 `endpoint.json` 优先复用已有后台服务，无存活实例时以 detached 模式拉起 `astrcode-http-server --auto-shutdown`，并由 Rust 壳持有 WebSocket `ClientLease`。
- 关闭主窗口默认隐藏到系统托盘继续后台常驻；通过托盘「退出 AstrCode」仅释放本客户端租约，若无其他前台订阅则由托管 daemon 自动关机。
- 前端通过 HTTP API + SSE 与后端通信，并使用 `tauri-plugin-http` 绕过平台 webview 网络栈差异。

依赖边界：workspace 内仅依赖 `astrcode-infra`（启用 `log`、`daemon` feature）解析运行时目录与双锁原语；通过共享后台进程与 HTTP/WS 协议交互。

测试线索：当前该 crate 主要依赖编译检查和桌面集成验证；改 commands 或 sidecar 协议时应同步前端调用方。
