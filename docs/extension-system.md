# AstrCode 扩展系统

> 以当前代码为准（`astrcode-extension-sdk`、`astrcode-s5r-runtime`、
> `astrcode-extension-worker`、`astrcode-extensions`、`astrcode-runtime`、`astrcode-server`）。

---

## 1. 概览

| 层级 | 实现 | 说明 |
|------|------|------|
| **内置扩展** | `astrcode-bundled-extensions` + `astrcode-builtin-extensions` / 各 `astrcode-extension-*` | 进程内 Rust，实现 `Extension` trait，使用与 worker 同源的作用域化宿主 API |
| **磁盘扩展** | s5r 子进程（stdio） | `~/.astrcode/extensions/`、`<project>/.astrcode/extensions/` |
| **远程扩展** | s5r WebSocket（`ws://` / `wss://`） | 全局 `~/.astrcode/config.toml` 的 `[remoteExtensions.<id>]`（不接受项目级 overlay 注入） |
| **MCP 桥接** | `astrcode-extension-mcp` | 本身作为内置扩展实现 `Extension` trait，并将外部 MCP stdio/HTTP server 工具动态发现并暴露为标准工具 |

磁盘与远程扩展共用 **s5r 3.0** 协议：子进程走 stdio 长度前缀帧，远程扩展走 WebSocket（子协议 `astrcode-s5r-v3`）承载同一套 JSON `WireMessage`（非 JSON-RPC）。详见 [s5r-protocol.md](s5r-protocol.md)。

**插件作者入门**：[extension-author-guide.md](extension-author-guide.md)  
**跨插件服务契约**：[architecture/extension-services.md](architecture/extension-services.md)

---

## 2. 代码地图

| 模块 | 职责 |
|------|------|
| `astrcode-extension-sdk::extension` | `Extension` trait、能力、钩子、Registrar |
| `astrcode-extensions::loader` | 发现磁盘 `extension.json`（`DiskExtensionSource`）与全局远程 WebSocket 配置（`RemoteExtensionSource`） |
| `astrcode-extensions::s5r_ext` | `S5rExtension`、stdio / WebSocket Peer 会话、宿主 `invoke` 路由 |
| `astrcode-extensions::host_router` | 唯一 `astrcode.*` 宿主能力实现 |
| `astrcode-extensions::runner` | 统一运行时 manifest、registration 校验、索引发布与生命周期 |
| `astrcode-extensions::extension_manifest` | typed S5R manifest 规范化与能力/feature 校验 |
| `astrcode-extension-sdk::wire` | 稳定错误码（`WireErrorCode`）、宿主操作 catalog 与跨边界命令/会话 DTO |
| `astrcode-s5r-runtime` | S5R 3.0 线缆帧（`wire::frame`）、握手 manifest/协议消息与 hook/plan DTO（`wire`、`s5r`）、`Peer` 状态机、多路复用 I/O driver 与 `s5r-conformance` |
| `astrcode-extension-worker` | `run_stdio` / `run_transport` 与（启用 `ws` feature 后的）`serve_ws` / `serve_ws_listener`，把 SDK `Extension` 适配到 S5R 3.0 线缆与宿主能力 |

参考实现：`crates/astrcode-extensions/tests/s5r-guest/`  
E2E：`cargo test -p astrcode-extensions --test s5r_e2e_test`

Hook 语义矩阵见 [extension-hook-matrix.md](extension-hook-matrix.md)。

---

## 3. 内置扩展（进程内）

bundled 扩展依赖 `astrcode-extension-sdk`，按职责从 `builder`、`extension`、`host`、`tool` 等模块导入进程内作者
接口。身份与 capability 放在 `manifest()`；定义与 handler 在 `register()` 中成对注册；I/O、配置
读取和后台任务从 `start()` 或 handler 发起。生产 context 均由宿主构造，作者只通过 accessor 读取。

### 3.1 最小 manifest / register / start

```rust
use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::{manifest, tool, tool_handler},
    extension::{
        Extension, ExtensionError, ExtensionManifest, ExtensionStartContext, Registrar,
    },
    tool::{ToolPlan, ToolResult},
};

struct PingExtension;

#[async_trait::async_trait]
impl Extension for PingExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest("example-ping")
            .version(env!("CARGO_PKG_VERSION"))
            .description("Minimal bundled extension")
            .build()
    }

    fn register(&self, reg: &mut Registrar) {
        reg.tool(
            tool("ping").description("Return pong").build(),
            tool_handler(
                |_ctx| async { Ok(ToolPlan::default()) },
                |_ctx| async { Ok(ToolResult::success("pong")) },
            ),
        );
    }

    async fn start(&self, _ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        Ok(())
    }
}

pub fn extension() -> Arc<dyn Extension> {
    Arc::new(PingExtension)
}
```

`Registrar::finish(manifest)` 在宿主安装边界校验局部声明，并返回
`(ExtensionManifest, ExtensionRegistrations)`。runner 再做全局冲突检查并发布不可变 generation；
扩展测试也可直接构造 `Registrar::new()` 调用 `register` 与 `finish` 走同一校验路径。

### 3.2 `ToolContext`

工具 handler 只接收 owned `ToolContext`。字段私有；工具参数统一经 `arguments<T>()` 解码，错误包含
工具名与 serde path。

```rust
use astrcode_extension_sdk::{
    extension::{ExtensionCall, ExtensionError, ToolHandler},
    tool::{ToolContext, ToolExecutionResult, ToolPlan, ToolPlanContext, ToolResult},
};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EchoArgs {
    text: String,
}

struct EchoHandler;

#[async_trait::async_trait]
impl ToolHandler for EchoHandler {
    async fn plan(&self, ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        let _: EchoArgs = ctx.arguments()?;
        Ok(ToolPlan::default())
    }

    async fn execute(&self, ctx: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let args: EchoArgs = ctx.arguments()?;
        let _session_dir = ctx.paths().session_data_dir()?;
        Ok(ToolResult::success(args.text).into())
    }
}
```

`ToolPlanContext` 只暴露最终参数与不可变调用事实，不提供 Host、event、task 或持久化入口。
session 用 plan 完成权限决策并签发 resource lease；`execute` 中的每次 Host 调用再校验该 lease。
因此 closure adapter 也要求同时提供 planner，不存在隐式 trusted/native 入口。

`ctx.extension_id()`、session/turn、working directory、路径 namespace、capability scope 和取消令牌
均来自 runtime attribution。`ToolContext` 不暴露 core `ToolExecutionContext`、裸
`SessionOperations` 或 event sink。

`ToolContext::defer_context(content)` 向当前 session 的活跃 turn 追加一条 user message，
在下一 agent step 边界进入模型上下文；不唤醒 session、不排队也不开新 turn，无活跃 turn 时
返回类型化 `no_active_turn` 错误。与其他 session 输入投递操作一样需要 `session_control`
capability。

### 3.3 公共与专用 context

所有 handler context 都包含同一组公共调用事实；具体 handler 再增加自己的最小输入。

| 范围 | Context | 主要 accessor / 专用事实 |
|------|---------|--------------------------|
| 公共调用 | `ExtensionCallContext` | `extension_id()`、`paths()`、`host()`、`cancellation()` |
| 会话/工作区作用域 | `SessionCallContext` / `WorkspaceCallContext` | 各自提供 `session_id()`/`turn_id()` 与 `working_dir()`（具体工具/命令/Hook context 直接透出对应 accessor） |
| 启动 | `ExtensionStartContext` | `config()`、`startup_working_dir()`、`tasks()`（唯一提供 generation 级后台任务监督的入口；没有隐式 session） |
| 工具 | `ToolContext` | tool name、call id、raw/typed arguments、`model_id()`、available tools |
| 命令 | `CommandContext` / `CommandCompletionContext` | command name、argument、model；补全额外包含 cursor |
| HTTP | `HttpContext` | route、已校验 request、可选 caller extension；`json<T>()` 解码 body |
| 动态发现 | `ToolDiscoveryContext` / `CommandDiscoveryContext` | workspace 与 discovery generation |
| Hook | `PreToolUseContext`、`PostToolUseContext`、`ProviderContext`、`ProviderSettlementContext`、`ProviderRequestErrorContext`、`PromptBuildContext`、`PreCompactContext`、`PostCompactContext`、`ContinueAfterStopContext`、`UserMessageEnvelopeContext`、`LifecycleContext` | `ToolInputTransformHandler` 与 `PreToolUseHandler` 共用只读的 `PreToolUseContext`，但前者只变换输入、后者只做 Allow/Ask/Block 准入；`PreCompact`/`PostCompact` 分离为独立 context 与 handler；其他 context 也只增加所属 hook 的输入 |

`SlashCommand` 是 list、execute、completion 共用的完整声明：参数 schema、idle 要求、completion、priority 和 transport availability 只定义一次。命令名在注册期规范化为小写 `[a-z][a-z0-9_-]*`，输入侧用同一套 trim/去斜杠/小写规则匹配。命令冲突只比较显式 priority，再用来源 ID/name 确定稳定顺序；runtime 不按某个产品 Extension ID 推断“skill”来源或隐式优先级。扩展命令一律由 extension handler 完成；宿主内置会话命令（`/compact`、`/recap`）由 `SessionCommandService` 直接以固定 priority（`100`）合并进命令面并在 session operation gate 内执行（第三方扩展仍可通过更高 priority 覆写）。server 在 dispatch 前统一执行 transport/busy admission。非空 `/name` 始终按命令语法解析；未注册的命令按普通文本透传给模型（与 TUI/前端一致），只有显式命令端点（execute API）返回 UnknownCommand。

生产代码不能用 struct literal 构造这些 context；测试在 SDK 依赖启用 `testing` feature 后，
从 `astrcode_extension_sdk::testing` 使用 builder。

### 3.4 类型化 host 与 capability

`ctx.host()` 返回当前调用已绑定的 `ExtensionHost`。领域 accessor 返回 owned client，且都返回
`Result<Client, HostError>`（`models()` 需声明 `ExtensionCapability::Model`，仅调用 `list_models()` 除外）。特别是
`workspace()` 也是 `Result<WorkspaceClient, HostError>`，调用前会区分权限、backend 与 workspace
上下文缺失。

| 入口 | Capability | 调用范围与示例 |
|------|------------|----------------|
| `host.models()?` | `model`（`list_models` 无需 capability） | `list_models()`、`chat()`、`chat_request()`、`chat_events()`、`chat_events_request()`、`chat_collected()`、`chat_collected_request()`；通过 `llm_chat_request(...).with_model(profile, model_id)` / `.with_model_id(...)` / `.with_max_output_tokens(n)` 指定模型与输出预算。 |
| `host.session_control()?` | `session_control` 或 `input_delivery` | `create_root`、`submit_root_turn`、`root_state`、`dispose_root`、`fork_root`、`configure_root_model` 使用 `input_delivery`；子 session 的创建、提交、注入、中断、取消、状态、工具/模型配置、回收与重新激活使用 session-scoped `session_control`。`inject_or_start` 在活跃 turn 注入、idle 开新 turn；`queue_or_start` 在活跃时 FIFO 排队、当前 turn 结束自动开新 turn；`defer_context` 只注入活跃 turn（下一 step 边界吸收），无活跃 turn 返回 `no_active_turn`，不开新 turn。`cancel_turn` 返回 `HostSessionCancelOutput { cancelled }`。 |
| `host.session_history()?` | `session_history` | 当前 session 及其已授权后代的 `list_summaries`、`transcript`、`provider_messages`、`token_usage`、`events_page` 与 `snapshot`。 |
| `host.session_inspect()?` | `session_inspect` | 全局跨 session 只读能力；只授予确需全局观察的扩展。 |
| `host.session_state()?` | 无额外 capability | 读写当前 session 下按 extension id 隔离的私有状态（`astrcode.session.state.{read,write}`）。 |
| `host.storage()?` | 无额外 capability | 读写扩展级持久化 KV 存储（`astrcode.storage.{get,set,delete,list}`）。 |
| `host.services()?` | manifest `service_dependencies` / `allow_service` | 按 `name@major` 调用其他扩展注册的插件服务（`astrcode.service.invoke`）。 |
| `host.tool_results()?` | `tool_result_read` | `read(HostToolResultReadRequest)` 分页读取当前 session 的持久化工具结果；artifact ID 是不含路径语义的 opaque token。 |
| `host.workspace()?` | `workspace_read` / `workspace_write` | 必须有 workspace context；read/list/grep/glob 与 write/edit/apply_patch 分别重新校验所需能力。 |
| `host.process()?` | `process_spawn` | 在受限 workspace cwd 启动 Host-supervised pipes process；不提供 PTY/resize，也不是 OS sandbox。 |
| `host.network()?` | `network_client` | 受限公网 HTTP(S)，拒绝本机、内网和链路本地目标；body 在作者 API 中是原始字节，线缆使用 base64。`max_bytes <= 10 MiB`，`timeout_ms` 为 `1..=60_000`，`Manual` 返回有界 3xx body。 |
| `host.extension_http()?` | `public_http_dispatch` | 调用另一扩展的公开路由；同步自调用被拒绝。 |
| `ctx.paths().session_data_dir()` | 无额外 capability | 需要 session context，目录已按 extension id 隔离（仅进程内可用；S5R worker 使用 `host.session_state()?` / `host.storage()?`）。 |

`HostError` 无损保存 `code`、`message`、`hint`、`retryable` 和 `details`；
`HostError::code_enum()` 将已知 code 解析为 `WireErrorCode`，未知 code 返回 `None`，原始字符串仍
保留在 `HostError::code` 中。

具有 turn attribution 的 hook/tool context 会携带本 turn 固定的 `llm_provider` binding（显式指定其他模型时通过 `ModelProviderResolver` 解析）；
`host.models()` 的 session-scoped 调用始终使用该 binding，即使 live provider 已 reload。只有 startup
或其他明确没有 turn attribution 的调用使用 live fallback。这个约束防止单 turn 内模型漂移，
不表示 core config generation 与 Extension publication 已经原子化。

工具结果读取要求 session context，不能借 artifact ID 跨 session 访问。`max_bytes` 必须在
`4..=20_000`，默认 20,000；`byte_offset` 是 UTF-8 字节偏移，必须使用上页返回的
`next_byte_offset` 继续读取。Host 只返回完整 UTF-8 字符，调用方不应自行推算下一页游标。

### 3.5 测试入口

```rust
use std::sync::Arc;

use astrcode_extension_sdk::{
    extension::{Extension, ExtensionCall, ExtensionCapability, Registrar},
    host::HostOperation,
    llm::LlmMessage,
    testing::ToolContextBuilder,
    wire::{WireErrorCode, protocol::ErrorPayload},
};
use astrcode_extension_worker::testing::{HostApi, host_from_api};
use serde_json::Value;

struct FakeHost;

#[async_trait::async_trait]
impl HostApi for FakeHost {
    fn host_supports(&self, op: HostOperation) -> bool {
        op == HostOperation::LlmChat
    }

    async fn call(&self, cap: &str, _input: Value) -> Result<Value, ErrorPayload> {
        match cap {
            "astrcode.llm.chat" => Ok(serde_json::json!({
                "content": "hello",
                "model": "test-model",
            })),
            _ => Err(ErrorPayload::new(WireErrorCode::UnknownCapability, cap)),
        }
    }
}

#[tokio::test]
async fn bundled_extension_uses_the_real_authoring_boundaries() {
    let mut registrar = Registrar::new();
    PingExtension.register(&mut registrar);
    let (manifest, _registrations) = registrar
        .finish(PingExtension.manifest())
        .unwrap();
    assert_eq!(manifest.id(), "example-ping");

    let host = host_from_api([ExtensionCapability::Model], Arc::new(FakeHost), true, true);
    let ctx = ToolContextBuilder::new("example-ping", "ping")
        .workspace("/workspace")
        .host(host)
        .build();
    let output = ctx
        .host()
        .models()
        .unwrap()
        .chat(vec![LlmMessage::user("ping")])
        .await
        .unwrap();

    assert_eq!(output.content, "hello");
}
```

`ToolContextBuilder`、`CommandContextBuilder` 和 `HookContextBuilder` 默认提供确定性测试上下文（session `"test-session"`、workspace `"."`），但不授予任何 capability 也不提供可用 host backend；`HttpContextBuilder` 默认不带 session/workspace；测试需通过 `.capability(...)` / `.host(...)` 显式注入所需宿主响应。

### 3.6 当前 bundled 扩展（13 个）

| 扩展 ID | Crate | 默认 | 说明 |
|---------|-------|------|------|
| `astrcode-coding` | `astrcode-extension-coding` | 启用 | `read`、`read_tool_result`、`write`、`edit`、`patch`、`glob`、`grep`、`shell`、`shell_poll`、`shell_session` |
| `astrcode-lsp` | `astrcode-extension-lsp` | 启用 | `lsp`（语义定义/引用/悬停/符号/诊断） |
| `astrcode-agent-tools` | `astrcode-builtin-extensions`（`agent_tools`） | 启用 | 子 Agent 委派与发现（支持 `forkContext`、`worktree`、`outputSchema`） |
| `astrcode-mcp` | `astrcode-extension-mcp` | 启用 | MCP 客户端（stdio/HTTP + `tool_search_tool` 延迟发现） |
| `astrcode-skill` | `astrcode-builtin-extensions`（`skill`） | 启用 | `SKILL.md` 发现、`Skill` 加载与动态斜杠命令 |
| `astrcode-todo-tool` | `astrcode-builtin-extensions`（`todo_tool`） | 启用 | Todo 进度追踪工具与提醒 |
| `astrcode-mode` | `astrcode-extension-mode` | 启用 | Code / Plan 模式切换、Plan 工件与权限门控 |
| `astrcode-goal` | `astrcode-builtin-extensions`（`goal`） | 启用 | Codex-style session goal 与 `ContinueAfterStop` 自动续跑 |
| `astrcode.memory` | `astrcode-extension-memory` | **关闭** | 多用户 SQLite 长期记忆底座、多视图混合检索、`memory.*@1` 服务与 6 页签 Workbench 控制台 |
| `astrcode-channels` | `astrcode-extension-channels` | **关闭** | Telegram、QQ（OneBot v11）与 QQ 官方机器人通道桥接及 Workbench 面板 |
| `astrcode-sandbox` | `astrcode-extension-sandbox` | **关闭** | 「沙箱与权限」全页交互式 Workbench（统一 OS 沙箱、审批模式与容器管理）、容器沙箱工具（`sandbox_exec`/`sandbox_python`/`sandbox_files`）、`sandbox.*@1` 服务与 `/sandbox` 命令 |
| `astrcode-web-tools` | `astrcode-extension-web-tools` | 启用 | `web-search` / `fetch-url` 内置 Web 工具 |
| `astrcode-future-tasks` | `astrcode-extension-future-tasks` | 启用 | 定时/一次性 Future Tasks SQLite 调度器、`future_task` 工具与 PrimaryNav Workbench 面板 |

通过 `config.toml` 的 `runtime.extensionStates` 覆盖默认开关。配置示例见 [configuration.md](configuration.md#83-astrcode-web-tools)。

## 4. 磁盘 s5r 扩展

### 4.1 目录布局

```
~/.astrcode/extensions/my-ext/
  extension.json
  my-ext-binary

<project>/.astrcode/extensions/my-ext/
  extension.json
  ...
```

### 4.2 extension.json

| 字段 | 必填 | 说明 |
|------|------|------|
| `extension_id` | 是 | 启动进程前确定的权威扩展 ID；Host 在 Initialize 中指定，Worker 必须确认一致 |
| `protocol.s5r` | 是 | `"3.0"` |
| `command` | 是 | 字符串数组：`[可执行文件, ...参数]` |
| `env` | 否 | 额外环境变量 |

```json
{
  "extension_id": "my-extension",
  "protocol": { "s5r": "3.0" },
  "command": ["./my-extension"]
}
```

### 4.3 握手与调用

1. 宿主启动子进程后发送 `Initialize`，声明预期扩展 ID、feature 与完整 Host operation 支持目录
2. `astrcode_extension_worker::run_stdio(ext)` 编译 `Extension` 与 `Registrar` 注册结果，返回 Worker 身份、协商 feature 和严格类型的 `InitializeManifest`
3. 宿主完成 Registrar 校验及跨扩展冲突检查后发送 `Activate`；worker 调用 `Extension::validate_config` 与 `Extension::start` 后回复 Ready，随后激活 `ctx.tasks().spawn(...)` 中的受管后台任务
4. Ready 后宿主经 `handler.invoke` 调用工具 / 命令 / 钩子，子进程经 `ctx.host()` 调用 `astrcode.*` 宿主能力

S5R 消息和 host-operation DTO 的字段默认使用 `snake_case`（唯一例外是 `HostLlmChatRequest` 使用 `camelCase`）。面向 HTTP/前端的 DTO
可在其独立边界使用 `camelCase`，不得把该命名约定随意带回 S5R payload。

宿主只把 `nested_invoke_v1` 列为 required，因为 handler invoke 的归因依赖
`parent_invoke_id`；其余 4 个可选 feature（`model_stream_v1`、`extension_services_v1`、`config_api_v1`、`provider_rewrite_v1`）在双方支持时按需协商。
未协商 `model_stream_v1` 的流式调用返回 `unsupported_feature`；声明插件服务、配置视图/更新或 `provider_request_error` 却未协商对应 feature 的 manifest 在发布注册前被拒绝。在 handler 作用域内发起的
嵌套 invoke 会携带父请求 ID，宿主据此恢复该请求自己的 session、working directory、
取消令牌和授权上下文。未完成激活、feature 交集不满足任一方 required 集合、或携带
未知父请求的调用都会在边界拒绝。
handler 自行创建的脱离 Tokio task 不会持有请求级会话/工作区上下文；长期后台任务应通过
`ExtensionStartContext::tasks().spawn(...)` 启动，在激活完成后通过 `ctx.host()` 发起
detached root-scoped 宿主调用。

## 4.4 远程 WebSocket s5r 扩展

除磁盘子进程外，宿主还可通过 `RemoteExtensionSource` 从全局 `~/.astrcode/config.toml` 的
`[remoteExtensions.<extension_id>]` 发现远程 S5R WebSocket 扩展（配置细节见
[configuration.md](configuration.md#89-远程-s5r-扩展remoteextensions)）：

- 仅全局 `config.toml` 生效，项目级 `ConfigOverlay` 拒绝 `remoteExtensions`，防止打开不可信仓库时被静默注入远程扩展；
- `extension_id` 权威身份来自配置 key，启停开关沿用 `runtime.extensionStates`，业务配置沿用 `[extensions.<id>]`；
- 与磁盘扩展共享同一套 `S5rExtension` / `S5rV3Session`、capability 校验（同样禁止 `workspace_sensitive_paths`）与 `runtime_failure()` 监督模型：网络意外断开或 30 s WebSocket Ping 保活超时后标记为 `Failed`，在用户重载扩展或更新配置后重新建立连接。

---

## 5. 宿主能力

见 `HostRouter`；除默认免 capability 操作与服务权限操作外，子进程 invoke 的操作均以
`astrcode.` 开头，且 manifest 中已声明对应 capability。

宿主从唯一的 `HOST_OPERATION_SPECS` 生成握手支持目录，并用同一目录查找、授权和选择类型化能力域；
LLM、session、context、storage、workspace、tool_result、process、network、service 与公开扩展 HTTP 各自持有窄后端并实现行为，
`HostRouter` 仅负责解析、授权和分发。

握手目录不按 Worker manifest、当前 backend 或调用上下文过滤，只说明当前 Host 版本实现该
operation。`host_supports == true` 不是授权或可用性承诺；每次调用仍按 manifest capability、
可信 `InvokeContext` 和 backend 状态逐层检查。

默认可用、无需 `ExtensionCapability`（共 8 项）：

| API | 说明 |
|------|------|
| `astrcode.session.state.read` / `write` | 读写当前 session 下按 extension id 隔离的私有状态。 |
| `astrcode.storage.get` / `set` / `delete` / `list` | 读写扩展全局数据目录下的持久化 KV 存储。 |
| `astrcode.llm.list_models` | 列出当前宿主配置的模型列表。 |
| `astrcode.service.invoke` | 调用跨扩展版本化服务（由 manifest 的 `service_dependencies` / `allow_service` 鉴权，不使用 `ExtensionCapability`）。 |

`session_state` 与 `storage` 不是有效 `ExtensionCapability`，插件不要在 manifest 中声明它们。

须在 manifest 声明后才可调用（18 种 `ExtensionCapability`）：

安装并启用扩展表示宿主接受其 manifest 中声明的能力；运行时不允许扩展再动态提升能力。
因此第三方扩展启用前必须审查 `session_inspect`、`session_control`、`network_client`、
`process_spawn` 与 workspace 写能力，其中 `session_inspect` 是明确的全局读取权限。

| Manifest capability | API | 说明 |
|------|------|------|
| `model` | `astrcode.llm.chat` | 调用当前会话模型或经 `ModelProviderResolver` 解析的显式配置模型（支持单次与流式）。 |
| `session_history` | `astrcode.session.history.*` / `astrcode.session.read_events` | 列出当前 session lineage 的稳定摘要，读取 transcript、provider messages、token usage、snapshot 或按游标读取 durable events；仅在 session-scoped 调用上下文中可用，不能读取无关顶层 session。 |
| `input_delivery` | `astrcode.session.root.*` | 创建、提交、查询、回收（`dispose`）、配置模型（`configure_model`）与分叉（`fork`）extension-owned 顶层 session；`root.create` 可选定制 `system_prompt` / `model_preference`（经 `ModelProviderResolver` 解析，`"inherit"` 与空串视为未指定）/ `tool_selection`（仅收窄）；`root.fork` 把本扩展拥有的顶层会话或当前调用上下文会话分叉为归属本扩展的新 root。用于 channel 等进程级入口，不授予任意 session 控制。 |
| `session_control` | `astrcode.session.control.*` | 创建、配置工具与模型（`configure_tools` / `configure_model`）、提交、注入（`inject_or_start`）、FIFO 排队（`queue_or_start`）、仅活跃 turn 注入（`defer_context`，无活跃 turn 返回 `no_active_turn`）、中断、取消、查询执行状态或回收子会话。中断并提交在 session delivery gate 内切换 turn。 |
| `session_inspect` | `astrcode.session.inspect.*` | 宿主级全局读取权限：跨 session lineage 列出所有宿主可见会话，读取快照、完整投影或 provider 可见消息。只应授予需要全局观察或后台接续会话的扩展。 |
| `public_http` | 公开路由注册 | 注册 JSON HTTP 路由；禁止占用 `/api` 命名空间。 |
| `authenticated_http` | 管理路由注册 | 注册按扩展 id 隔离的管理面 JSON HTTP 路由；名称为兼容保留，当前 HTTP 运输不校验 bearer token。 |
| `public_http_dispatch` | `astrcode.extension.http.public` | 从插件内部调用另一插件的公开路由；同步自调用会被拒绝以避免 s5r 重入死锁。 |
| `provider_request` | Provider 与 user-message hooks | 读取或改写 provider 请求（`BeforeProviderRequest`、`ProviderContribution`、`ProviderRequestError`）、观察 provider 响应（`AfterProviderResponse`），并变换 durable user-message envelope；after-response 返回值不会改写 turn。 |
| `tool_intercept` | Blocking tool transform/admission 与 post-tool hooks | `ToolInputTransform` 先按确定顺序折叠输入；Session normalize 后，全部 `PreToolUse` handler 在同一 canonical arguments 与 `plan.resources()` 上聚合 Ask 或返回 Block；`PostToolUse` 处理结果。 |
| `turn_continuation_control` | Continue-after-stop hook | 决定 LLM 自然停止后是否继续一个 agent step。 |
| `live_conversation` | 实时对话事件流订阅能力 | 声明扩展对 live conversation 交互/实时流语义的访问意图。 |
| `tool_result_read` | `astrcode.tool_result.read` | 读取当前 session 拥有的 opaque 工具结果 artifact；按 `4..=20_000` UTF-8 字节分页，并使用响应中的 `next_byte_offset` 续读。 |
| `workspace_read` | `astrcode.workspace.read/list/grep/glob` | 有界读取、目录遍历、正则搜索和 glob；相对路径限定工作区内并拒绝 symlink 组件，绝对路径按文件系统解析；均拒绝 `..` 穿越与密钥类路径，默认忽略 `.git`/`node_modules`。 |
| `workspace_write` | `astrcode.workspace.write` / `edit` / `apply_patch` | 创建、替换、精确编辑或应用 unified diff patch 到非敏感文件；相对路径限定工作区内并拒绝 symlink 组件，绝对路径按文件系统解析；写入目标为 symlink 时拒绝；均拒绝 `..` 穿越与密钥类路径。 |
| `workspace_sensitive_paths` | 敏感路径绕过（随 resource lease 生效） | 宿主信任特权：在已批准 tool plan（resource lease）的执行期间允许读写密钥类路径（`.env`、`.git`、credentials 等）。仅第一方 bundled 扩展可声明；磁盘 s5r manifest 声明该 capability 会被直接拒绝加载。 |
| `process_spawn` | `astrcode.process.*` | 运行并管理受监管的 stdin/stdout/stderr pipes process；cwd 默认工作区，可传绝对路径（按文件系统解析）或相对路径（限定工作区内）。并发、总时长、stdin 和输出均受限；Unix 用 process group、Windows 用 Job Object 管理完整进程树；不提供 PTY 或 resize operation。 |
| `network_client` | `astrcode.network.client` | 向公网发起 HTTP(S) 请求。worker 与进程内扩展共用同一个宿主出站网络服务；统一拒绝本机、内网、链路本地地址及解析到这些地址的域名。作者 API 接收原始响应字节，线缆使用 base64；`max_bytes <= 10 MiB`，`timeout_ms` 为 `1..=60_000`，`Manual` 不跟随重定向但返回有界 3xx body。同名响应头不保留重复值，并通过 `final_url` 返回最终地址。并发、总时长和重定向次数均受限；并发上限全局共享，当前不承诺 extension 级公平配额。 |

`workspace_write`、`process_spawn` 与 `network_client` 均为敏感授权。`process_spawn` 是进程执行授权，不是操作系统级沙箱；它只提供 Host-supervised pipes，Unix descendant-tree 已有真实回归，Windows Job Object 的真实 Windows CI 仍待验收。`network_client` 仅提供受限公网访问，
不用于调用宿主本机或内网服务。只应给确实需要这些权限的插件声明相应 capability。
Rust worker 与 bundled 扩展共用相同的类型化领域方法，例如
`ctx.host().process()?.spawn(...)` 与 `ctx.host().network()?.send(...)`。通用 raw invoke 仅保留在
启用 `testing` feature 后的 `astrcode_extension_worker::testing::invoke_host` transport seam，
不属于默认生产 API。

`session_inspect.read_model` 不会直接暴露核心的 `SessionReadModel`。宿主在
`host_router::session_inspect` 边界显式映射到 `sdk::wire` DTO，内部 enum 的调整不会静默改变
插件线缆契约。

HTTP 路由由 `Registrar::http_route(route, http_handler(...))` 同时写入握手 manifest 与
handler 注册表。宿主在安装时校验 scope capability、路径格式、全局公开路由冲突和
每路由请求体上限（默认 64 KiB，最高 1 MiB）；handler 响应体与执行时间同样有界。

宿主也会在启动扩展前校验 hook 注册与 capability 声明是否一致。扩展事件、
compact、provider、blocking tool intercept、continue-after-stop 等敏感注册缺少对应
capability 时会直接拒绝加载。生命周期事件中只有 `TurnStart` 和
`UserPromptSubmit` 可以使用 Blocking；session（含永久删除后触发的 `SessionDeleted`）、step 和结束类事件可选择同步等待但
fail-open 的 Advisory，或由宿主管理生命周期的 NonBlocking 通知。
磁盘 s5r manifest 的每个 hook 可声明可选 `priority`（非负整数，缺省 0，负数在
manifest 归一化边界拒绝）；宿主按与 bundled 注册 API 相同的降序稳定顺序调度，
同优先级保持注册顺序。tool hook（`tool_input_transform` / `pre_tool_use` /
`post_tool_use`）还可声明可选 `tools`（精确工具名列表），把 hook 限定到指定工具；
缺省匹配全部工具。线缆类型按 hook 家族区分 payload，其他事件在类型上没有
`tools` 字段，家族外字段在反序列化期即被拒绝。
Rust worker 通过 `Registrar` 注册可选工具限定与非负优先级，如
`registrar.on_pre_tool_use_for(ToolHookTarget::names(["shell"]), 5, handler)`；
Python SDK 的 `Worker.hook` 与各 `on_*` 注册方法接受 keyword-only `priority` 与
`tools` 参数。

所有来源最终都解析成 runner 内唯一的 `ResolvedExtensionManifest`。索引、快照、
能力检查和冲突检查只读取这份运行时清单，不再分别维护扩展实例、注册记录和任务表。
`start()` 中登记的后台任务会保持 suspended；单个注册在索引发布后激活，loader
批量同步则在整批成功 registration 都可见后统一激活。启动失败或超时的任务不会被
轮询，宿主会直接丢弃任务并执行启动回滚。

来源同步分为 discovery 与 load 两阶段。每个候选携带稳定的 `source_key` 和内容
fingerprint 以及无需启动进程即可读取的权威 extension ID；reconcile 直接保留未变化的运行实例，
禁用候选不会启动子进程。替换候选只在旧 generation retirement 与 must-finish barrier 完成后
启动并初始化；Worker 在响应前校验 Host 指定的 ID，Host 也复核响应身份。加载器只加载新增或变更候选，并停止
已经消失的来源。磁盘来源的 fingerprint 覆盖 `extension.json`、显式路径命令程序及
命令中引用的本地文件，因此普通 reload 不会启动未变化的 s5r 子进程。增量完成后 runner 会
恢复来源顺序，再统一激活新任务，handler 优先级与全量加载保持一致。

### 跨插件数据共享边界

扩展不再向内核事件流发射自定义事件。插件的领域扩展数据（如频道平台消息 ID 映射、记忆数据）应保存在插件自有存储中，并以宿主透传的 `(session_id, message_id)` 为外键关联、通过版本化插件服务（`Registrar::service` / `host.services()`）或扩展 HTTP 路由按需暴露，同时监听 `LifecycleEvent::SessionDeleted` 完成会话级联清理。

---

## 6. 磁盘扩展编写入口

Rust 磁盘扩展直接实现 `astrcode_extension_sdk::extension::Extension`（使用标准 `Registrar`、
`builder::*` 与类型化 `ToolContext` / `ctx.host()`），再在 `main()` 中调用
`astrcode_extension_worker::run_stdio(ext)` 启动，可同一套代码同时支持进程内与 S5R 子进程部署，
参考 `tests/s5r-guest/src/main.rs` 与 `s5r_e2e_test.rs`。Python 磁盘扩展继续使用 `sdks/python`
下的 `s5r.Worker`。

**agent-tool 类外置插件**（子 Agent 委派）：见 [extension-author-guide.md — 外置 agent-tool](extension-author-guide.md#外置-agent-tool-类插件)。

### ContinueAfterStop 预算

`ContinueAfterStop` 是 blocking-only decision hook，注册时可声明
`ContinueAfterStopOptions`。默认不做 host 级次数限制，是否继续主要交给 handler
自己的状态机决定；需要 host 代为限制时声明 `ContinueAfterStopOptions::limited(n)`，
需要明确表达无限续跑时声明 `ContinueAfterStopOptions::unlimited()`。

磁盘 s5r 扩展的握手 manifest 可在 `continue_after_stop` hook 的 `options.max_per_turn` 上携带数字字段；缺省表示不限制，`-1` 也表示无限续跑，非负数表示每 turn 上限。宿主调用 hook 时会在 input 中传入 `continuations_this_turn`，表示当前 turn 已经发生的自动续跑次数。

### Typed decision hooks 与两阶段贡献

进程内扩展与磁盘 S5R 扩展均可注册以下固定 Blocking 强类型决策/贡献钩子（不接收 `HookMode`，宿主按优先级同步等待）：

| Hook | 用途 |
|------|------|
| `on_continue_after_stop(priority, options, handler)` | LLM 自然停止后决定是否继续下一个 agent step。 |
| `on_user_message_envelope(priority, handler)` | 用户消息写入 durable transcript 前的改写或阻断（支持进程内与 S5R worker）。 |
| `on_provider_request_error(priority, options, handler)` | 输出前 provider 失败的扩展级重试决策（S5R 需协商 `provider_rewrite_v1`）。 |
| `on_provider_contribution(priority, handler)` | 两阶段瞬态消息贡献（`prepare` 注入、`acknowledge` 在助手消息提交后结算，保持系统提示词 KV cache 稳定）。 |

协议细节见 [s5r-protocol.md](s5r-protocol.md)。
