# AstrCode 架构设计

Rust 实现的 AI coding agent，由 `crates/` 下 27 个 crate 与 Tauri 桌面壳组成（共 28 个 workspace 成员），按 8 层严格单向依赖组织（由 `scripts/check-deps.py` 校验），支持 TUI、Web 前端、Desktop GUI 和 ACP 四种前端。

核心判断：**EventLog 是事实，SessionReadModel 是投影，Agent 是无状态运行时。**

---

## 1. 架构

### EventLog — append-only 事实层

- 事件不可变，只追加，`seq` 单调递增
- 工具结果超过阈值时持久化到 artifact 文件，日志只留引用，保持轻量
- 会话恢复 = 从 EventLog 重新投影，fork = 从某个 seq 开始重放

### Session — 应用句柄 + 进程内运行时

- `Session` 是持久事实的应用句柄；EventLog 才是唯一事实来源
- 持久层：`SessionEventJournal` 负责 durable 写入，storage 持有 EventLog 的唯一
  `SessionReadModel` 实例
- 瞬态层：`SessionRuntimeState` 持有有序 `SessionEventSink`、file observation store、审批状态和工具快照缓存；工具表由每个 Turn 显式持有不可变快照
- 同一 sid 的所有 `Session` 实例共享同一份 `SessionRuntimeState`；`SessionEventSink` 将已排序事件交给 runtime 注入的 observer
- 不需要"保存 session"——事件已经写回了

### Agent — 无状态运行时

- `TurnLoop`（位于 `astrcode-session/src/turn_runner.rs`）处理完一个回合即丢弃，不持有跨回合状态
- 从 session projection 读取历史，组装本轮工具和扩展，写回新事件，然后消失
- Agent 崩溃不影响会话——事件已持久化，重新投影即可继续
- Agent 循环核心位于 `astrcode-session` crate（`turn_runner.rs` / `turn_stages.rs`），面向 `astrcode-core::runtime_ports` 执行，不耦合 `astrcode-extension-sdk`、`astrcode-runtime` 或 `astrcode-server`

### 事件流路径

Session 持久化、projection 所有权、文件 lease 以及读写应用端口的当前设计见
[Session 持久化与有序事件管线](architecture/session-persistence-and-event-pipeline.md)。

```
Session::emit_durable / Session::emit_live
  → SessionEventSink（同一 session 的 bounded FIFO，durable 支持至多 32 条批合并；best-effort live 旁路直出避免被 fsync 拖慢）
    → durable: SessionEventJournal → projection → fan-out
    → live: 跳过 storage/projection → fan-out
    → RuntimeEventBus（无协议领域事件总线，astrcode-runtime）
      ├── TUI / exec（astrcode-cli 进程内直连 RuntimeNotification）
      ├── ACP（astrcode-server::acp 映射为 SessionUpdate）
      └── HTTP/SSE（astrcode-server::http::stream 映射为 ConversationStreamEnvelopeDto）
```

`RuntimeEventBus` 不写 EventLog，在应用内核（`astrcode-runtime`）中维护每会话 `StreamingSnapshot`、将子会话的进度事件转发给父会话，并广播无协议 `RuntimeNotification`。
HTTP/SSE 订阅发生 broadcast lag 时，主动发送 `ConversationDeltaDto::RehydrateRequired` 并关闭流触发客户端重新拉取 state；TUI 显示 lag 提示，ACP 记录 warning 并继续等待 `completion_rx`。

Conversation snapshot、cursor、SSE replay、前端逐帧归并和虚拟化渲染的完整契约见
[Conversation stream contract](architecture/conversation-stream.md)。

### 事件日志格式

每行一个 JSON 对象（JSONL）。顶层是事件信封，领域事实位于 `payload` 子对象：

```jsonl
{"seq":0,"id":"evt0","session_id":"abc123","timestamp":"...","payload":{"type":"session_started","working_dir":"/project","model_id":"deepseek-chat","tool_selection":{"mode":"all","except":[]},"initial_system_prompt":{"text":"...","fingerprint":"..."}}}
{"seq":1,"id":"evt1","session_id":"abc123","turn_id":"turn1","timestamp":"...","payload":{"type":"turn_started"}}
{"seq":2,"id":"evt2","session_id":"abc123","turn_id":"turn1","timestamp":"...","payload":{"type":"user_message","message_id":"msg1","text":"explain main.rs","attachments":[]}}
{"seq":3,"id":"evt3","session_id":"abc123","turn_id":"turn1","timestamp":"...","payload":{"type":"assistant_message_completed","message_id":"msg2","text":"..."}}
{"seq":4,"id":"evt4","session_id":"abc123","turn_id":"turn1","timestamp":"...","payload":{"type":"turn_completed","finish_reason":"stop"}}
```

`AssistantTextDelta`、`ToolCallStarted` 等 live 事件只进入进程内和客户端事件流，
不带 `seq`，也不会出现在 JSONL 中。

### Session 树与快照恢复

```
session-A (root)
├── session-B (fork at cursor 42)
│   └── session-D (fork at cursor 15)
└── session-C (fork at cursor 58)
```

每个 fork 创建独立的事件日志。父 session 引用存储在 fork 事件中。

恢复时：`EventLog::open` 单遍完成尾部校验并全量重放事件重建 `SessionReadModel`（无需独立 projection 快照文件）。

---

## 2. Runtime 与 Server 架构

后端拆分为两层职责清晰的 crate：

- **L6 应用内核（`astrcode-runtime`）**：无协议、无传输层依赖的应用内核，承载 `bootstrap`、`RuntimeApp`、`ConfigManager`、`SessionManager`、`TurnScheduler`、`TurnRegistry`、`ChildSessionCoordinator`、`ServerSessionOperations`、`SessionCommandService`、`RuntimeEventBus` 与 `WorkspaceService`，刻意不依赖 `astrcode-protocol`、`astrcode-server` 或 `astrcode-cli`。
- **L7 协议网关（`astrcode-server`）**：在 `astrcode-runtime` 之上提供薄协议适配层（直接复用 `RuntimeApp`），承载 Axum HTTP/SSE（含 SQLite 物化 `SqliteConversationTimeline` 分页读模型与共享 `DaemonCoordinator`）及 ACP v1（stdio 与 WebSocket `/api/acp`）两类传输协议入口。

### 状态分层

| 层 | 位置 | 含义 |
|---|---|---|
| Durable | `EventLog` / `SessionReadModel`（`astrcode-storage` / `astrcode-session-projection`） | 持久化、可重放、进程重启后仍成立 |
| 派生读索引 | SQLite WAL + FTS5 会话索引 / `SqliteConversationTimeline` | 可删除重建的只读查询加速器，严格服从 `confirmed_watermark` |
| 进程内核 | `TurnRegistry` / `SessionManager` / `RuntimeEventBus`（`astrcode-runtime`） | 当前活跃 turn 索引（需 `repair_stale` 对齐）、进程内会话生命周期与流式快照 |

### 输入投递（`TurnScheduler::deliver_input`）

运行中的 session 收到用户文本时，由**调用方**选择 [`InputDelivery`](../crates/astrcode-runtime/src/turn_scheduler.rs) 策略，调度层统一执行：

| 策略 | turn 运行中 | turn 空闲 | 典型入口 |
|---|---|---|---|
| `InjectOnly` | durable `UserInputAccepted`（归属当前 `turn_id`）；下一 agent step 进入 LLM 上下文 | 返回无活跃 turn 错误 | HTTP `POST /api/sessions/{id}/inject`、TUI 流式中提交、扩展 `defer_context` |
| `InjectIfRunningElseStart` | durable `UserInputAccepted`（归属当前 `turn_id`）；下一 agent step 进入 LLM 上下文（steer） | 开新 turn | TUI 空闲提交（`submit_interactive_input`）、`SessionOperations::inject_message`、子 session 完成通知 |
| `QueueIfRunningElseStart` | durable pending FIFO，不打断当前 turn | 开新 turn | HTTP `POST /api/sessions/{id}/prompt`、CLI `exec`、扩展 `queue_or_start` |
| `StartNew` | 拒绝（busy / `TurnAlreadyRunning`） | 开新 turn | ACP `prompt`（`submit_input_with_completion`，busy 返回 ACP 40900）及必须独占 turn 的内部路径 |

Turn 结束后，调度层按 FIFO 顺序自动消费下一条排队输入（与 HTTP 连发 `prompt` 的 queue 语义一致）。

### 启动顺序

```
astrcode_runtime::bootstrap_with
  → ConfigManager + SessionManager + ChildSessionCoordinator + TurnScheduler + TurnRegistry
  → RuntimeEventBus + ExtensionRunner + HostRouter 延迟绑定
  → ServerRuntime → RuntimeApp::new(runtime)
```

### 命令路径

- **写**：TUI/exec（进程内直调）、HTTP POST 或 ACP → `SessionCommandService`（`astrcode-runtime`，内部经每会话 `SessionOperationGuard` 串行门控）
- **Turn**：`start_turn` → `start_execution`；HTTP 连发 prompt → `deliver_input(QueueIfRunningElseStart)`；mid-turn 补充 → `deliver_input(InjectOnly / InjectIfRunningElseStart)`；ACP → `submit_input_with_completion`（独占 turn）
- **读（HTTP）**：`ServerRuntime::session_manager()` / `event_store()` / `SqliteConversationTimeline` → `astrcode-protocol` DTO

---

## 3. Compact 设计

### 结构化输出 contract

Compact 是一个**严格的 XML contract**：

- 模型必须返回 `<summary>` 块（可选 `<analysis>` scratchpad），包含 9 个固定段标题（Primary Request、Files、Errors 等），缺一则拒绝
- 输出有 token 上限（`COMPACT_OUTPUT_TOKEN_CAP`）
- 解析器容忍外层 markdown fence、大小写不敏感的 XML tag，但不容忍 `<summary>` 结构缺失

### 同步 LLM 调用与缓存前缀复用

`astrcode-session::compaction::pipeline` 是 manual、auto、reactive 三个入口共用的唯一
同步状态机：

- 主路径通过闭包调用 `LlmProvider::generate_request` 时保留主对话活跃工具定义与 `LlmCachePolicy::ConversationPrefix`（`durable_prefix_len`），最大化复用 provider KV cache；仅在遭遇 PTL（ContextWindowExceeded）降级路径时切换为纯文本历史并去掉工具定义
- 闭包传入 `compact_messages_with_fallback`，`astrcode-context` 本身不持有 provider 引用，保持模型切换时的无状态设计
- compact prompt 禁止工具调用，如果模型尝试调用工具则解析失败，触发 contract repair 重试

### 三入口 + 熔断 + 安全持久化

- manual、auto 和 reactive 统一走同一个 pipeline：先发 `PreCompact`，随后重读
  `SessionReadModel` 并冻结 `ContextSnapshot`；auto 入口先执行零 LLM 的单调 `micro_compact_watermark` 工具结果头尾剪枝，再门控是否进入 LLM compact
- LLM 失败时降级到确定性模板；fallback 成功仍是一次成功 compact
- provider、流收集或 contract repair 失败时使用确定性 fallback；明确的 skip 条件不伪装成成功
- **压缩熔断器**（`CompactCircuitBreaker`）：LLM 连续失败达到阈值后，在冷却期内将 auto compact 降级为 `use_llm = false` 确定性压缩（而非跳过压缩），冷却后通过 `HalfOpen` 单次探测恢复
- **前缀校验**：`TranscriptRewritten` 携带冻结时的 `source_seq + source_fingerprint`；
  projection 在 append 前重算前缀指纹，冲突时拒绝事件，同时保留 source seq 后的并发 tail
- **durable 边界**：rewrite 在同一 session lane 内按 append → fsync → projection/observer
  publish 提交；模糊 fsync 失败保留 sticky `DurabilityUncertain` 并阻断后续
  mutation。下一次 operation admission 只用该错误携带的 exact seq 尝试一次恢复；
  reopen 与 cold read 必须在任何 replay/restore 前固定文件长度并真实 fsync EventLog；
  scan 只读该 confirmed prefix，失败时不暴露 projection 或 summary。
  `PostCompact` 和成功响应只发生在本次调用观察到确认之后（`compaction/persistence.rs` 仅追加并 fsync `TranscriptRewritten`，不额外生成 checkpoint 文件）

`CompactStrategy` 是调用链唯一传递的策略事实，trigger 与 manual 的
`keep_recent_turns` 均由它派生。turn id 只来自 hook call context，不再沿多个函数重复转手。

### Post-compact 保留上下文

Compact 后由各扩展（如 `astrcode-extension-coding`、`astrcode-todo-tool`、`astrcode-mode`、`astrcode-agent-tools`）在 `PreCompact` 钩子中按需贡献 `CompactRetainedContext`（文件或说明笔记），再由 `astrcode-context::compaction::post_compact` 按数量与 token 预算裁剪并渲染为 `<post_compact_context>` 块注入到新上下文。

### Incremental compact

已有摘要时，compact 不是从零重写，而是 merge 模式：保留旧摘要，只合并新信息。

---

## 4. Prompt 工程

### 动态 Section 组装与结构化分层

System prompt 由 `PromptSection` 动态组装（定义在 `astrcode-core`，组装在 `astrcode-context::prompt_engine`），不再依赖固定枚举或渲染后再按文本标题反解析：

```
稳定前缀 (System 消息 1, PromptCacheTier::Stable):
  core:identity (100) → core:system (200) → core:task_guidelines (300) → core:communication (400)

动态后缀 (System 消息 2, PromptCacheTier::Dynamic):
  core:environment (1000) → core:user_rules (1100) → core:project_rules (1200)
  → core:tool_summary (1300) → builtin:skills (1500) → builtin:agents (1600)
  → 外部扩展默认位 (1650) → core:additional_instructions (1700)
```

- **结构化持久化**：组装产物为 `RenderedSystemPrompt { stable, dynamic }`，`PersistedSystemPrompt` 与 `ContextSnapshot` 直接持有这两段并输出 `Vec<LlmMessage>`；`fingerprint` 由 `prompt` 确定性派生，不再冗余存储。
- **跨层隔离与缓存保护**：合并按 `(tier, id)` 隔离，支持同层 `Replace`（空正文即撤回）与 `Append`，排序按 `(order, id)` 确定性升序。跨进程外部扩展（s5r）在宿主边界被禁止写入 `core:` 保留命名空间，且 `Stable` 自动钳制为 `Dynamic`，从结构上保护跨会话 KV cache 稳定前缀。
- **运行期冻结**：首轮助手响应后 `prompt_locked` 锁死 system prompt，子目录规则文件首次触达时以 `<system-reminder>` 追加到工具结果而不改 token 0；compact、换模型或改工具边界后自动解锁刷新。普通 turn 和 compact 共享同一套结构化分段。

### 用户定制

- `~/.astrcode/IDENTITY.md` 覆盖默认 `core:identity`
- 项目目录下 `AGENTS.md` / `CLAUDE.md` 作为 `core:project_rules`（从 working_dir 向上查找，深层覆盖浅层）
- 扩展通过 `PromptBuild` 钩子返回 `PromptContributions { sections: Vec<PromptSection> }`，按公开锚点 `prompt_anchors::ORDER_*` 自由定位自定义 section
- 新 session 在写入第一条事件前完成工具快照和 prompt 组装，`SessionStarted` 携带初始 prompt；构建失败不会留下半初始化日志

### 设计取舍

借鉴了 Claude Code 的 prompt 结构，但刻意保持精简。对 MoE 稀疏模型（如 GLM），过长的 system prompt 会稀释专家路由效率，因此每个 section 都是简短的规则列表而非长篇叙述。

---

## 5. 工具设计

### 分层工具而非全 bash

Coding Extension 注册 10 个第一方工具（`read` / `read_tool_result` / `write` / `edit` / `patch` / `glob` / `grep` / `shell` / `shell_poll` / `shell_session`）：

- **为什么不全用 bash**：Codex 可以全 bash 是因为模型足够强。对能力较弱的模型，结构化工具（edit 的 oldStr/newStr 精确替换、patch 的 unified diff）比让模型写 shell 命令更可靠
- edit 支持 `edits` 数组做原子多编辑，先全部验证再一次性写回
- 每个工具声明 `ExecutionMode`：只读工具（`read` / `read_tool_result` / `glob` / `grep`）标记为 Parallel，写入和进程工具（`write` / `edit` / `patch` / `shell` / `shell_poll` / `shell_session`）标记为 Sequential

### 工具管线

- `ToolPipeline` 管理完整的 预处理 → 声明 → 执行 → 提交 流程
- 实际固定顺序：JSON 解析与无损修复（`finish_reason == Length` 时禁用修复防截断执行）→ 可见性校验 → `ToolInputTransform` 折叠 → `normalize_final_arguments` → Parallel 同 step 去重 → **`Tool::plan`（无副作用资源规划）** → **`PreToolUse`（在冻结的 canonical arguments + `plan.resources()` 上聚合 Ask / 短路 Block）** → 核心 `PermissionChain` → 整批持久化 `ToolCallRequested` → 签发 `ResourceLease` 并执行 → **`PostToolUse`** → 图片外置 blob 与大结果落盘 artifact → 持久化 `ToolCallSettled`
- 并行执行用 `JoinSet` 做水位控制（上限由配置 `agent.toolMaxParallelCalls` 决定，至少为 1），一个任务完成立即补位
- 非图片工具结果超过单条阈值（`TOOL_RESULT_INLINE_LIMIT_BYTES = 30_000` 字节）时自动持久化为 session-scoped artifact（`<16 KiB` 明文、`>=16 KiB` zstd），内联仅保留 2,000 字符头尾预览与 `read_tool_result` 引用提示

### Turn 固定工具快照

- 工具目录属于 `Session` 运行时，不属于插件宿主或独立 kernel。每个 turn 在准备阶段解析一次 `Arc<ToolRegistry>`，prompt、provider schema 和工具执行共同持有这一个不可变快照。
- 快照缓存键包含 extension runtime generation、working directory、session 工具选择和各 tool pack 的配置版本；配置发生 A→B→A 变化时仍会产生新版本，不依赖 server 手工广播失效。
- 同一 session 的并发未命中通过 single-flight 合并，只构建一次目录。完整目录可稳定复用；部分目录只缓存 30 秒，随后自动重试发现。
- 插件动态发现超时不会丢弃静态工具或其他插件工具，而是返回 `Partial` catalog 和结构化 diagnostics。
- 插件注册/重载期间 runtime 标记为 `Updating`。Session 在 30 秒稳定预算内使用 5–100ms 封顶退避重试，只有稳定 generation 前后相同时才发布缓存。

### Session 工具选择

- 工具选择是可重放的 session 事实：`SessionStarted.tool_selection` 提供初值，`SessionToolsConfigured` 更新后续 turn 的边界。子 session 每轮会与当前父链重新取交集，因此父会话收紧边界后不会留下权限更宽的后代。
- 根 session 可选择“全部但排除”或“仅指定名称”；子 session 的选择始终与父边界取交集，不能通过插件调用扩大祖先权限。
- 活跃 turn 保留已经固定的 registry；新选择只影响后续 turn。
- HTTP 使用 `PUT /api/sessions/{id}/tools`，扩展使用 `astrcode.session.control.configure_tools`。边界 DTO 显式映射到内部策略，不直接暴露内部 enum 作为线缆契约。

---

## 6. 扩展 / Hook 系统

### 生命周期钩子

扩展订阅 agent 生命周期事件；控制型 hook 可以拦截或修改操作，通知型 hook 只观察：

- `ToolInputTransform` — 在规范化前按确定顺序变换工具参数
- `PreToolUse` — 在最终参数上聚合 Ask / Block 准入决策
- `PostToolUse` — 检查、修改或阻止工具结果
- `BeforeProviderRequest` / `AfterProviderResponse` — 修改消息或阻止 LLM 调用
- `PreCompact` / `PostCompact` — 注入 compact 指令
- `PromptBuild` — 贡献 system prompt 片段
- `TurnStart` / `TurnEnd` / `UserPromptSubmit` — 会话级生命周期

### 三种钩子模式

- **Blocking**：同步执行，可返回所属 hook 明确定义的控制结果
- **NonBlocking**：即发即弃，使用快照上下文，不阻塞主流程
- **Advisory**：结果仅记录日志，不强制执行

通用生命周期事件中只有 `TurnStart` 和 `UserPromptSubmit` 允许 Blocking。
Session、Step 和结束类事件已发生或正在收尾，注册为 Blocking 会被宿主拒绝。

### 快捷键与状态栏注册

扩展通过 `Registrar` 注册交互能力：

- **Keybinding 注册** — `Registrar::keybinding()` 注册快捷键（如 `Shift+Tab`），绑定到扩展命令
- **StatusItem 注册** — `Registrar::status_item()` 贡献状态栏条目，运行时通过 `StatusItemUpdate` 通知动态更新

这些能力随 `ExtensionCommandList` 通知下发到客户端，TUI 和前端均可渲染。

### 延迟绑定

`ExtensionRunner` 在 runtime 完全启动前先构造空实例，等 `SessionManager`、`TurnScheduler` 与存储就绪后再注入 `SessionOperations` 与 `HostRouter`。子 agent 嵌套深度通过 `collect_parent_chain` 动态校验 `effective.agent.max_depth`。

Session 只面向 `astrcode-core::runtime_ports` 的窄端口执行（与 `astrcode-extension-sdk` 解耦）：runtime publication、tool catalog、prompt contribution、turn hooks、turn extension view 和 session operations。工具与 prompt 通过 generation 组成一致快照；hooks 是实时策略面，故意不随工具快照固定，重载后的安全/审批策略可以立即作用于活跃 turn。

### 插件化模式系统

Mode 扩展通过 `Registrar` 注册 `/mode` 斜杠命令、`Shift+Tab` 快捷键、Plan 视图和 `PreToolUse` / `ProviderContribution` 钩子。核心系统不硬编码业务逻辑，所有第一方工具与交互能力均通过扩展注册。

### 当前状态

内部插件实现统一依赖 `astrcode-extension-sdk`（4 个轻量纯 SDK 内置扩展 `agent_tools` / `goal` / `skill` / `todo_tool` 合并在 `astrcode-builtin-extensions`，其余 8 个独立 crate `channels` / `coding` / `future-tasks` / `lsp` / `mcp` / `memory` / `mode` / `web-tools` 统一由 `astrcode-bundled-extensions` 组合注册）；外置扩展通过 S5R 3.0 子进程加载，并在 typed `InitializeManifest` 中声明所需宿主能力。

---

## 7. 前后端分离

借鉴 OpenCode 的架构：

- **应用内核与协议网关**：`astrcode-runtime` 提供无传输层应用内核，`astrcode-server` 在其上提供 HTTP/SSE API（Axum）与 ACP v1（stdio / WebSocket `/api/acp`）协议网关
- **前端**：可以是 TUI（`astrcode-cli` 进程内直连）、Web 浏览器、Desktop GUI（Tauri + React）或 ACP 客户端
- HTTP 模块已拆分为 `http/` 子模块：`routes/`（REST 路由）、`projection/`（事件投影）、`conversation_timeline/`（SQLite WAL 物化分页读模型）、`stream/`（SSE 与游标回放）、`daemon.rs`（共享后台租约）与 `auth.rs`（loopback `Host` 校验）
- 路由：sessions CRUD、prompt 提交、compact、abort、fork、SSE 事件流、workspace 读写、扩展配置与管理面
- SSE 流携带 `cursor`（event seq），客户端断连后可从 cursor 恢复
- broadcast channel 溢出时发送 `RehydrateRequired` delta 并关闭流，通知客户端重新拉取 state
- 前端在动画帧边界无损归并流式 delta；缓冲达到数量或文本预算时提前 flush，不丢事件
- Settings、Plugins 和 Markdown parser 按行为边界延迟加载，聊天主路径保持轻量

### 传输层

- **进程内直连（`astrcode-cli`）**：`tui` 与 `exec` 模式通过 `InProcessRuntime` 直接在同进程内驱动 `RuntimeApp` 的 `SessionCommandService` 并订阅 `RuntimeEventBus` 广播通道，无需独立 RPC 客户端 crate 或跨进程序列化，且不依赖 `astrcode-extension-sdk`
- **`astrcode-protocol`**：HTTP/SSE 与前端共享 wire DTO 独立 crate（通过 `ts-rs` 生成 TypeScript 绑定）
- **外部协议入口（`astrcode-server`）**：提供 HTTP/SSE 与 WebSocket ACP（`GET /api/acp`，由 `astrcode server` 与桌面端 sidecar `astrcode-http-server` 共同暴露）以及独立 ACP stdio（`astrcode acp`）；ACP v1 支持会话全生命周期（`new`/`list`/`load`/`resume`/`close`/`delete`）、模式与模型配置（`set_mode`/`set_config_option`）、图片与内嵌资源输入、工具权限交互（`session/request_permission`）及流式增量更新（`ToolCall`/`Plan`/`UsageUpdate`/`AvailableCommandsUpdate`/`SessionInfoUpdate`/按客户端能力协商的 `Notice` 与 `CompactionUpdate`）

### Desktop GUI (Tauri) 与共享后台服务（Daemon）

- **共享后台服务与多前台订阅**：桌面端、Web 浏览器多标签页、外部 ACP 客户端、Eval 与 CLI 共用按数据目录作用域隔离的本地后台服务（OS 临时运行时目录下的 `daemon.lock` + `bootstrap.lock` + 原子 `endpoint.json`）
- **优先连接再启动 + 连接租约自动关闭**：客户端先探测 `daemon.lock` 与 `endpoint.json` 并尝试复用已有服务，仅无存活实例时经 `bootstrap.lock` 双检锁拉起 detached 后台 `astrcode-http-server --auto-shutdown`；每个前台客户端通过 WebSocket `/api/daemon/lease`（以及 SSE `/api/sessions/{id}/stream`、WebSocket `/api/acp`）持有连接级租约，最后一个客户端断开并越过空闲宽限期后服务端自动原子关机；显式 `astrcode server` / `astrcode daemon start` 则以 `Pinned` 模式常驻后台
- **跨平台系统后台可见**：Tauri v2 启用系统托盘（Windows 系统托盘、macOS 菜单栏、Linux AppIndicator），关闭主窗口默认隐藏到托盘继续后台常驻，托盘菜单实时显示连接状态与退出/停服入口；CLI 提供 `astrcode daemon {status,start,stop,install,uninstall}` 管理用户级后台服务（Linux `systemd --user`、macOS `LaunchAgent`、Windows `HKCU\...\Run`）
- **通信方式**：HTTP API + SSE + WebSocket（`/api/daemon/lease`、`/api/acp`，loopback `Host` 头校验防 DNS Rebinding），前端统一通过 WebView `fetch` 经受控 Tauri origin CORS 访问本地 `127.0.0.1` 服务
- **技术栈**：Tauri v2 + React 19 + TypeScript + Tailwind CSS v4
- **状态管理**：Zustand

---

## 8. 运行模式

### Code 模式（默认）

- 完整工具访问权限
- 支持文件读写、编辑、shell 执行
- 适合实际编码任务

### Plan 模式

- 专用 Plan 管理工具
- 计划持久化到 `<session>/extension_data/astrcode-mode/plan/plan.md`
- 适合复杂任务的前期规划

两种模式均通过 Mode 扩展插件实现

---

## 9. 关键设计决策

### Session-First 事件溯源

Session 是唯一的持久事实来源。所有状态变化都以不可变事件形式写入 JSONL。恢复时从事件重放重建状态，支持 fork/branch/replay。Agent 是临时的——从 Session 事件重建，处理后写回事件，可随时丢弃和重建。

### Extension-First 架构

核心只保留必须通用的机制（agent loop、hooks、context compaction、权限与资源 lease）。所有工具，包括第一方 coding 工具，都通过扩展接入；Host 只提供受能力与 lease 约束的 workspace/process 等基础能力。Mode 系统和 coding 工具都验证了这一边界。

### 工具-First 而非 extension-First

工具是运行时基础能力，extension、SDK、MCP 都只是 tool source。所有工具走同一条执行路径，确保可观测性和统一调度。

### 前后端分离

前端不负责业务逻辑，只负责交互和渲染。后端通过 HTTP/SSE 提供标准化 API，支持多种前端形态（TUI/GUI/Headless）。
