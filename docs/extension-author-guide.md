# 磁盘扩展作者入门指南

面向通过 **s5r 子进程** 接入 AstrCode 的扩展作者（也说明进程内 bundled 扩展与磁盘 s5r 扩展共享同一套 Rust SDK 契约）。

## 我该用哪个导入入口？

无论进程内 **bundled** Rust 扩展，还是由 `extension.json` 启动的**磁盘 S5R** Rust 扩展，作者契约**统一来自 `astrcode-extension-sdk`**：

| crate / 模块 | 用途 | 作者写法 |
|---|---|---|
| `astrcode_extension_sdk::{builder, extension, host, tool}` | 注册契约、宿主能力客户端与上下文类型 | 实现 `Extension` trait（`manifest()` + `register()` + 可选生命周期/配置回调）；handler 接收宿主管控的 `ToolContext` / `PreToolUseContext` / `CommandContext` 等，`ctx.host()` 返回 owned typed domain clients，返回 `ExtensionError` |
| `astrcode_extension_worker::run_stdio` | 磁盘 S5R 可执行文件入口 | 在 `main()` 中把同一个 `impl Extension` 实例交给 `run_stdio(ext).await`，由 worker runtime 完成 S5R 3.0 握手与事件/调用转发 |
| `astrcode_extension_worker::serve_ws`（需启用 `ws` feature） | 远程 S5R WebSocket 服务入口 | 绑定监听地址并以工厂闭包为每个宿主连接提供独立的 `impl Extension` 生命周期，供 `~/.astrcode/config.toml` 的 `[remoteExtensions.<id>]` 接入 |

同一份 `impl Extension` 代码既可作为进程内插件编译，也可套一层 `astrcode_extension_worker::run_stdio(ext)` 作为独立 S5R 子进程运行，不依赖宿主内部 crate（Python 子进程作者另见 `sdks/python/` 下的 `s5r.Worker`）。

测试入口也保持一致：

- 作者与单元逻辑直接用 `Registrar::new()` 校验声明，用 `astrcode_extension_sdk::testing`（或启用 `astrcode-extension-worker` 的 `testing` feature 后用 `testing::{HostApi, host_from_api, invoke_host}`）注入 mock `HostApi`；
- 协议验收使用 `astrcode_extension_worker::run_transport` 或真实子进程 E2E（`s5r_e2e_test`）。`testing` 模块只在对应 feature 开启时导出，不进入生产依赖。

## 最小示例

```rust
use astrcode_extension_sdk::{
    builder::{manifest, tool, tool_handler},
    extension::{Extension, ExtensionManifest, Registrar},
    tool::{ToolPlan, ToolResult},
};

struct MyExtension;

impl Extension for MyExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest("my-ext").version("0.1.0").build()
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.tool(
            tool("ping")
                .description("Returns pong")
                .parameters(serde_json::json!({ "type": "object" }))
                .build(),
            tool_handler(
                |_ctx| async { Ok(ToolPlan::default()) },
                |_ctx| async { Ok(ToolResult::success("pong")) },
            ),
        );
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = astrcode_extension_worker::run_stdio(MyExtension).await {
        eprintln!("extension failed: {} ({})", e.message, e.code);
        std::process::exit(1);
    }
}
```

`extension.json` 只负责**发现与启动**，工具/钩子定义在 `Extension::manifest` + `Extension::register` 中声明并由 worker runtime 自动生成握手 `InitializeManifest`：

```json
{
  "extension_id": "my-ext",
  "protocol": { "s5r": "3.0" },
  "command": ["./my-ext"]
}
```

## 作为远程 WebSocket S5R 服务运行

启用 `astrcode-extension-worker` 的 `ws` feature 后，同一份 `impl Extension` 代码可以直接作为常驻 WebSocket 服务端运行：

```rust
use std::net::SocketAddr;
use astrcode_extension_worker::{WsServerOptions, serve_ws};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() {
    let addr: SocketAddr = "127.0.0.1:9100".parse().expect("valid bind addr");
    let options = WsServerOptions::default()
        .with_path("/s5r")
        .with_bearer_token(std::env::var("MY_EXT_TOKEN").expect("MY_EXT_TOKEN"));
    let shutdown = CancellationToken::new();

    if let Err(error) = serve_ws(addr, options, shutdown, || MyExtension).await {
        eprintln!("remote worker failed: {} ({})", error.message, error.code);
        std::process::exit(1);
    }
}
```

每个宿主的 WebSocket 连接（含重载重连）都会调用一次工厂闭包构造独立的 `Extension` 实例，并完整走完 `Initialize -> validate_config/start -> Ready -> stop(Shutdown)`；跨连接共享资源（如连接池）通过外部 `Arc` 捕获进闭包即可。宿主的 `[remoteExtensions.<id>]` 配置见 [configuration.md](configuration.md#89-远程-s5r-扩展remoteextensions)。

## 为什么 manifest 与 handler 要一起注册？

旧写法在 JSON `manifest()` 里写一遍 `tools`，又在 `register_tool("ping", ...)` 注册一遍，名称不一致时**静默失败**（宿主有工具、子进程无 handler）。

现用 `registrar.tool(def, tool_handler(planner, execute))` 或实现 `ToolHandler` trait：**同一次调用**写入定义、纯资源规划器与执行 handler。planner 不是可选兼容钩子；每一次工具调用都固定经过"最终参数 → plan → 权限 → resource lease → execute"。

SDK builder 创建的工具默认不启用 provider strict。只有确认 Schema 满足所有目标 provider 的 strict JSON Schema 子集时才调用 `.strict()`：

```rust
tool("ping")
    .description("Returns pong")
    .parameters(serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    }))
    .strict()
    .build()
```

宿主会将 strict 声明写入 S5R manifest，并在 profile 同时声明 `supportsStrictToolUse` 时为 OpenAI 或 Anthropic 编译对应的 strict Schema；工具定义本身不需要复制两份 provider 专用 Schema。Provider strict 只支持完整 JSON Schema 的子集，而且不同 provider 的子集并不相同；例如 `oneOf`、`patternProperties` 等关键字不能假定跨 provider 可用。显式 strict 但无法安全编译的结构会在发请求前返回带工具名与 Schema 路径的本地错误，避免悄悄削弱扩展作者声明的契约。MCP 工具保持 non-strict；Anthropic 达到单次请求 strict 聚合上限时，溢出工具只在 wire 副本上确定性降级并记录 warning。

## 类型化参数

避免手写 `ctx.raw_arguments()["name"]`：

```rust
use astrcode_extension_sdk::{
    builder::{tool, tool_handler},
    tool::{ToolPlan, ToolResult},
};
use serde::Deserialize;

#[derive(Deserialize)]
struct GreetArgs {
    name: String,
}

registrar.tool(
    tool("greet").description("Greet").parameters(/* JSON Schema */).build(),
    tool_handler(
        |ctx| async move {
            let _: GreetArgs = ctx.arguments()?;
            Ok(ToolPlan::default())
        },
        |ctx| async move {
            let args: GreetArgs = ctx.arguments()?;
            Ok(ToolResult::success(format!("hello, {}!", args.name)))
        },
    ),
);
```

`ctx.arguments::<T>()` 自动结合 `serde_path_to_error` 返回带 JSON 路径和 schema hint 的 `ExtensionError::InvalidInput`。

## 资源规划不是权限检查

planner（`ToolHandler::plan` / `ToolPlanContext`）与 `execute`（`ToolHandler::execute` / `ToolContext`）接收同一份已经完成 JSON repair 的最终参数。`ToolPlanContext` 在类型上不暴露 `Host`、事件发射器、后台任务或持久化入口：planner 只能把参数解释为 `ToolPlan`。路径型资源必须使用 `ResourceAccess::{read_file, search_file, write_file, read_write_file}`，非文件 Host 能力使用 `ToolPlan::host(HostResource::...)`。只有不经过 Host、无法由 lease 强制约束的外部副作用才使用 `ToolPlan::opaque()`；它会要求显式审批，但不会因此获得任意 Host capability。

```rust
use astrcode_extension_sdk::{
    builder::{tool, tool_handler},
    extension::ExtensionCall,
    host::HostWorkspaceWriteRequest,
    tool::{HostResource, ResourceAccess, ToolPlan, ToolResult},
};

#[derive(Deserialize)]
struct SaveArgs {
    path: String,
    content: String,
}

// Extension::manifest() 中声明 .capability(ExtensionCapability::WorkspaceWrite)
registrar.tool(
    tool("save").description("Save text").parameters(/* strict schema */).build(),
    tool_handler(
        |ctx| async move {
            let args: SaveArgs = ctx.arguments()?;
            let path = ctx.working_dir().join(args.path);
            Ok(ToolPlan::new([ResourceAccess::write_file(path)]))
        },
        |ctx| async move {
            let args: SaveArgs = ctx.arguments()?;
            let output = ctx
                .host()
                .workspace()?
                .write(HostWorkspaceWriteRequest {
                    path: args.path,
                    content: args.content,
                    create_dirs: false,
                })
                .await?;
            Ok(ToolResult::success(format!("wrote {} bytes", output.bytes_written)))
        },
    ),
);
```

Host 不信任 planner 的声明：session 用 plan 做权限决策并签发不可由扩展构造的 lease；真正的 workspace/process/network/session/model/event operation 在 HostRouter 再按 lease 校验具体访问。声明不足会在执行边界失败，声明过宽则会触发更宽权限，因此 planner 应精确、确定且无副作用。

各 hook（`PreToolUseHandler`、`PostToolUseHandler`、`ToolInputTransformHandler`、`BeforeProviderRequestHandler`、`AfterProviderResponseHandler`、`ProviderRequestErrorHandler`、`ProviderContributionHandler`、`ContinueAfterStopHandler`、`PromptBuildHandler`、`PreCompactHandler`、`PostCompactHandler`、`LifecycleHandler`）通过各自强类型 context 与 result 枚举注册到 `Registrar`，在 worker 边界自动编解码为 S5R 线缆协议（注意 `PreCompactResult::Block` 在 S5R 上不受支持，worker dispatch 会返回 `Unsupported`）。

## 调用宿主能力

所有 handler 通过 `ctx.host()` 取得请求绑定的 `ExtensionHost`，每个领域 accessor 都会先按 manifest `capability`、当前上下文（session/workspace）与握手操作目录做本地预检：

```rust
use astrcode_extension_sdk::{
    extension::{
        ExtensionCall, ExtensionCapability, ExtensionHttpDispatchRequest, ExtensionHttpMethod,
        ExtensionHttpResponse, ExtensionHttpRoute,
    },
    host::{
        HostNetworkRequest, HostProcessRequest, HostWorkspaceWriteRequest, llm_chat_request,
    },
    llm::LlmMessage,
    wire::session::HostCreateRootSessionRequest,
};

// 当前会话模型（需声明 ExtensionCapability::Model）
let out = ctx.host().models()?.chat(vec![
    LlmMessage::user("summarize this"),
]).await?;

// 显式指定模型与单次输出上限（默认 chat 不覆盖 provider 上限）
let request = llm_chat_request(vec![
    LlmMessage::user("summarize in at most 512 tokens"),
])
.with_model_id("deepseek-chat")
.with_max_output_tokens(512);
let out = ctx.host().models()?.chat_request(request).await?;

// 受限子进程（总超时包含并发排队，相对 cwd 限定工作区内、绝对 cwd 按文件系统解析，需 ProcessSpawn）
let output = ctx.host().process()?.spawn(HostProcessRequest::new("rustc")).await?;

// 受限出站 HTTP(S)（需 NetworkClient）
let response = ctx.host().network()?.send(
    HostNetworkRequest::get("https://example.com")
).await?;
// response.final_url 是完成受限重定向后的地址。

// 创建或精确编辑工作区内的非敏感文件（需 WorkspaceWrite）
let written = ctx.host().workspace()?.write(HostWorkspaceWriteRequest {
    path: "notes/result.txt".into(),
    content: "done".into(),
    create_dirs: true,
}).await?;

// 跨会话检查（需 SessionInspect；返回 SDK 定义的稳定 DTO，不暴露内部 SessionReadModel）
let sessions = ctx.host().session_inspect()?.list().await?;
let model = ctx.host().session_inspect()?
    .read_model(&sessions.sessions[0].session_id)
    .await?;

// 创建归属本扩展的独立 root session（需 InputDelivery；省略 working_dir 时回退到调用上下文工作目录）
let root = ctx.host().session_control()?
    .create_root(HostCreateRootSessionRequest::default())
    .await?;

// 注册公开 JSON 路由（需 PublicHttp）
registrar.http_route(
    ExtensionHttpRoute::public(ExtensionHttpMethod::Post, "/my-plugin/{id}"),
    astrcode_extension_sdk::builder::http_handler(|ctx| async move {
        let request = ctx.request();
        Ok(ExtensionHttpResponse::json(200, serde_json::json!({
            "id": request.path_params.get("id"),
            "body": request.body,
        })))
    }),
);

// 调用另一插件的公开路由（需 PublicHttpDispatch）
let response = ctx.host().extension_http()?.dispatch_public(
    ExtensionHttpDispatchRequest::new(ExtensionHttpMethod::Post, "/other-plugin/run")
        .json_body(serde_json::json!({ "job": 1 }))
).await?;
```

`max_output_tokens` 必须大于 0；Host 把它作为本次 provider request 的上限，provider 仍会将其限制在模型配置的最大输出内。这是模型生成预算，不是 tool result 的字节截断参数。

`create_root` 的 `working_dir` 显式指定时必须是已存在的目录（宿主做 canonicalize 与存在性校验）；该 root session 内的宿主工具将在指定目录运行，**超出 workspace 圈禁**，宿主会记录 `(extension_id, working_dir)` 归因日志。只在确需驱动其它目录的顶层会话时显式指定。

在具有 turn attribution 的 hook 或 tool handler 中，`ModelClient` 使用 Session 为该 turn 固定的 `llm_provider` binding（显式指定模型时通过 `ModelProviderResolver` 解析）；运行中 reload 不会把旧 turn 切到新 provider。只有 startup 或其他明确没有 turn attribution 的调用使用 live fallback。扩展不应缓存或自行解析 provider handle。

`network.client` 的作者 API 以原始字节返回响应 body，S5R 线缆使用 base64。请求的 body 解码后不得超过 10 MiB，`max_bytes` 不得超过 10 MiB，`timeout_ms` 必须位于 `1..=60_000`；`Manual` 不跟随重定向，但仍会返回受 `max_bytes` 限制的原始 3xx 响应 body。同名响应头的重复值不会保留。worker 与 web-tools 共享宿主的全局并发上限，当前协议不提供 extension 级公平配额。进程请求的 `stdin` 以 UTF-8 字节计最多 1 MiB。

`workspace_write`、`process_spawn` 与 `network_client` 都是敏感授权；只在插件确实需要时声明。前者拒绝越界、symlink 和密钥类路径；进程能力只提供 Host-supervised stdin/stdout/stderr pipes，Unix 由 process group、Windows 由 Job Object 管理进程树，不提供 PTY 或 resize，也不是操作系统 sandbox；后者允许访问宿主网络可达的 HTTP(S) 地址。这些能力有并发和 I/O 大小限制，并响应所属调用或会话的生命周期清理。`process.spawn` 和网络请求保留默认总超时；`process.start` 省略 `timeout_ms` 时无总时限，需要固定运行上限的扩展应显式传入。

S5R 同时支持 `public_http` 和按扩展 id 隔离的 `authenticated_http`（兼容保留名称，当前 HTTP 运输不校验 bearer token）；两者都不能注册在 `/api` 下。s5r 工具默认串行；显式声明 `ExecutionMode::Parallel` 时，宿主会在同一 worker 内启用最多 8 个并行调用，并按 request id 隔离 session/working directory 上下文。S5R 3.0 初始化会协商 `nested_invoke_v1`、`model_stream_v1`、`extension_services_v1`、`config_api_v1` 与 `provider_rewrite_v1`；宿主只把归因所需的 `nested_invoke_v1` 设为 required。流式调用在实际使用时检查 `model_stream_v1`；声明插件服务、配置视图/更新或 `provider_request_error` 的 manifest 必须协商对应 feature，否则宿主在发布注册前拒绝加载。只有双方 feature 约束满足后 peer 才进入 Initialized；宿主完成全局注册校验并发送 Activate 后才进入 Ready，之后 `ExtensionStartContext::tasks()` 上登记的后台任务才被唤醒并可使用 `ctx.host()`。嵌套调用通过 `parent_invoke_id` 关联父请求，并继承父请求的取消与授权上下文。`public_http_dispatch` 仍拒绝同步调用自己的公开路由，因为路由和非并行 handler 需要取得顺序执行通道，重入会形成等待环。

完整 wire 名与能力对照见 [extension-system.md](extension-system.md)。

## 错误处理

Handler 返回 `Result<..., ExtensionError>`，`HostError` 与 `WireErrorCode` 跨 S5R 边界无损往返保留 `code` / `message` / `hint` / `retryable` / `details`：

```rust
use astrcode_extension_sdk::extension::ExtensionError;

return Err(ExtensionError::invalid_input(
    "name is required",
    Some("pass {\"name\": \"...\"} in arguments".to_owned()),
));
```

底层宿主错误来自 `ctx.host().*` 时，`HostError` 会通过 `?` 自动转为 `ExtensionError::Host`，并在 worker 边界原样序列化为 `ErrorPayload`。

## 取消

长时间运行的 handler 轮询或等待 `ctx.cancellation()`；后台受管任务监听 `ctx.tasks().cancellation()` 或接收激活后的取消令牌：

- 宿主取消 handler 调用时经 S5R `Cancel` 消息传递；
- 宿主关闭或卸载扩展时，worker runtime 取消 `ExtensionTasks` 并在短暂宽限期后调用 `Extension::stop(ExtensionStopContext)`。

## 工具超时

工具执行策略与发送给模型的 `ToolDefinition` 分离。需要限制 `execute` 阶段时，在 builder 中用 `Duration` 声明预算：

```rust
use std::time::Duration;

tool("deploy")
    .description("Deploy the current release")
    .parameters(serde_json::json!({ "type": "object" }))
    .timeout(Duration::from_secs(600))
    .build()
```

S5R manifest 在线缆边界使用 `timeout_ms`；未声明时沿用 S5R 的 120 秒默认值。bundled 扩展使用同一个 builder，未声明时不增加 tool execute 超时。`plan` 始终受宿主控制面超时约束；审批与 admission 等待不消耗 execute 预算；主 handler 与全部 continuation 共享同一次预算。超时到达后 LLM 会看到带 `timeoutMs` 元数据的结构化错误结果。

## 结果呈现 intent

工具结果可以声明呈现 intent，让前端和 TUI 选用对应的内置渲染（终端、diff、搜索结果、文件读取），而不是落到通用渲染。intent 写在 `ToolResult` 的 metadata 里，不进 LLM prompt，也不影响运行时控制流：

```rust
use astrcode_extension_sdk::tool::{ToolPresentation, ToolResult};

Ok(ToolResult::success(output).with_presentation(ToolPresentation::Terminal))
```

无论 bundled 还是 S5R worker，都直接返回 `ToolResult::with_presentation(...)`（`tool_handler` 会自动透传 `metadata` 到 S5R `ToolOutcome`）。

可选值：`Generic`（默认，等同不声明）、`Terminal`、`Diff`、`Search`、`Read`。无法识别的 intent 字符串按未声明处理，因此旧版本宿主/前端遇到新 intent 时安全回退到通用渲染。声明 intent 只是选择渲染种类；配套的展示字段（如终端渲染读取的 `command`、`exitCode`）仍按对应内置工具的约定放进 metadata，缺失时渲染组件会降级显示。

## 跨插件状态共享与消息元数据

插件不再向宿主事件流发射自定义事件。需要按消息维度持久化扩展数据（例如平台消息 ID 映射、业务标注）或跨插件共享状态时，遵循以下模式：

1. **轻量外键锚点**：从 `TurnEnd` 的 `ExchangeSummary`（`user_message_id` / `assistant_message_id`）、`HostSubmitTurnOutput::Completed`、`ProviderSettlementContext::assistant_message_id()`，或 `session_history` / `session_inspect` 读模型获取宿主稳定的 `(session_id, message_id)`。
2. **插件自有存储**：将领域数据保存在插件私有目录（如 SQLite WAL，建议新建库时启用 `PRAGMA auto_vacuum = INCREMENTAL`），仅保存外键与插件自有字段，不复制会话正文。
3. **版本化服务暴露**：通过 `Registrar::service` 暴露版本化查询接口（如 `channels.message.batch_get@1`、`channels.message.resolve@1`），由调用方经 `ctx.host().services()?.invoke(...)` 拉取。
4. **删除级联清理**：监听 `LifecycleEvent::SessionDeleted`（`HookMode::NonBlocking`），在会话永久删除后清理该 `session_id` 对应的插件私有记录。

## 调试

- **stderr**：宿主会持续 drain 子进程 stderr 并按尾部上限记录；调试时不要向 stdout 写日志，stdout 专用于 S5R 帧。
- **握手失败**：检查 `protocol.s5r` 是否为 `3.0`、`extension_id` 是否符合命名规则，以及 required feature 是否都在双方协商交集中；`extension.json` 的 `extension_id` 必须与 `Extension::manifest().id()` 一致。注册冲突发生在 Initialize 之后、Activate 之前；目录名建议保持一致，宿主不把目录名当作身份来源。
- **工具不出现**：确认 `Registrar::tool()` 已在 `Extension::register()` 调用且 `run_stdio()` 未提前退出。
- **E2E 参考**：`crates/astrcode-extensions/tests/s5r-guest/`

## 测试 S5R Worker Host 传输

启用 `astrcode-extension-worker` 的 `features = ["testing"]`（仅用于测试依赖，不加入生产依赖）时，可用 `host_from_api` / `invoke_host` 构造带 mock `HostApi` 的 `ExtensionHost`，直接搭配 `ToolContextBuilder` 等 SDK 测试 builder 使用：

```rust
use std::sync::Arc;
use astrcode_extension_sdk::{
    extension::ExtensionCapability,
    host::HostOperation,
    llm::LlmMessage,
    testing::ToolContextBuilder,
    wire::{WireErrorCode, protocol::ErrorPayload},
};
use astrcode_extension_worker::testing::{HostApi, host_from_api};
use serde_json::Value;

struct MockHost;
#[async_trait::async_trait]
impl HostApi for MockHost {
    fn host_supports(&self, op: HostOperation) -> bool {
        op == HostOperation::LlmChat
    }

    async fn call(&self, cap: &str, _input: Value) -> Result<Value, ErrorPayload> {
        match cap {
            "astrcode.llm.chat" => Ok(serde_json::json!({
                "content": "mocked",
                "model": "test-model"
            })),
            _ => Err(ErrorPayload::new(WireErrorCode::UnknownCapability, cap)),
        }
    }
}

let host = host_from_api([ExtensionCapability::Model], Arc::new(MockHost), true, true);
let output = host.models()?.chat(vec![LlmMessage::user("hello")]).await?;
```

如果需要端到端验证整条 S5R 3.0 协议与生命周期，也可在测试中使用 `astrcode_extension_worker::run_transport` 对接内存双工帧传输，或直接运行真实子进程 E2E（`s5r_e2e_test`）。

## 进一步阅读

- [s5r-protocol.md](s5r-protocol.md) — 线缆消息与握手方向
- [extension-system.md](extension-system.md) — 宿主加载、能力表、架构

---

## 外置 agent-tool 类插件

内置的 `astrcode-builtin-extensions::agent_tools` 是进程内扩展（`Extension` trait + `ctx.host().session_control()`）。若你要做**磁盘外置**、独立二进制分发的 agent 委派插件，同样实现 `Extension` trait 并用 `astrcode_extension_worker::run_stdio` 承载。

### 先选路径

| 目标 | 推荐 |
|---|---|
| 与内置 agent-tools 完全等价（同步等待子 Agent、`tool_selection` 禁嵌套 agent 等） | 在仓库内新增 `astrcode-builtin-extensions` 模块或独立 `astrcode-extension-*` **bundled** crate |
| 独立安装包、`extension.json` 启动、用户目录分发 | 外置 S5R `Extension` + `astrcode_extension_worker::run_stdio` |
| 仅需「后台派生子 Agent + 完成后通知」 | 外置二进制 **可行**（`wait_for_result: false`） |
| 必须由外置插件**同步等待**长任务结果 | 在 `Extension::start` 中用 `ctx.tasks().spawn(...)` 启动后台任务并通过 `ctx.host().session_control()?` 的 root session 域驱动（见下文）；handler 内 `wait_for_result: true` 仍被宿主拒绝 |

### 目录与安装

用户级：

```text
~/.astrcode/extensions/my-agent-tools/
  extension.json
  my-agent-tools.exe    # Windows；Unix 无 .exe
```

项目级：`<repo>/.astrcode/extensions/my-agent-tools/`（同上）。

`extension.json` 声明发现期身份与启动方式，**不要**在这里重复写 tools 列表。`extension_id` 必须与 `Extension::manifest().id()` 一致：

```json
{
  "extension_id": "my-agent-tools",
  "protocol": { "s5r": "3.0" },
  "command": ["C:/path/to/my-agent-tools.exe"]
}
```

### 独立工程骨架

```text
my-agent-tools/
  Cargo.toml
  src/
    main.rs
    agents.rs      # 扫描 ~/.astrcode/agents、.astrcode/agents/*.md
```

`Cargo.toml`：

```toml
[package]
name = "my-agent-tools"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "my-agent-tools"
path = "src/main.rs"

[dependencies]
astrcode-extension-sdk = { path = "…/astrcode/crates/astrcode-extension-sdk" }
astrcode-extension-worker = { path = "…/astrcode/crates/astrcode-extension-worker" }
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
```

### 必须声明的能力与钩子

```rust
use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        Extension, ExtensionCapability, ExtensionError, PromptBuildContext, PromptBuildHandler,
        PromptContributions, PromptSection, Registrar, prompt_anchors,
    },
};

struct MyAgentExtension;

struct AgentPromptHook;

#[async_trait::async_trait]
impl PromptBuildHandler for AgentPromptHook {
    async fn handle(&self, _ctx: PromptBuildContext) -> Result<PromptContributions, ExtensionError> {
        let agents_md = discover_agents_markdown(); // 自行扫描 .md
        Ok(PromptContributions::from_section(
            PromptSection::new(prompt_anchors::AGENTS_ID, agents_md)
                .with_title("Agents")
                .with_order(prompt_anchors::ORDER_AGENTS),
        ))
    }
}

impl Extension for MyAgentExtension {
    fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
        manifest("my-agent-tools")
            .version("0.1.0")
            .capability(ExtensionCapability::SessionControl)
            .build()
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.on_prompt_build(0, std::sync::Arc::new(AgentPromptHook));
        // 注册 agent tool ...
    }
}
```

`Registrar::on_lifecycle(event, mode, priority, handler)` 仅用于通用生命周期观察/通知事件；所有强类型 hook（`on_tool_input_transform`、`on_pre_tool_use`、`on_post_tool_use`、`on_before_provider_request`、`on_after_provider_response`、`on_provider_contribution`、`on_provider_request_error`、`on_prompt_build`、`on_pre_compact`、`on_post_compact`、`on_continue_after_stop`、`on_user_message_envelope`）必须使用对应的 `on_*` 方法（传给 `on_lifecycle` 会在注册校验期被拒绝）。

### `agent` 工具（核心）

参数 schema 与内置一致（`camelCase`，给 LLM 用）：

```rust
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentArgs {
    prompt: String,
    description: String,
    subagent_type: Option<String>,
    #[serde(default = "default_true")]
    wait_for_result: bool,
}
const fn default_true() -> bool { true }
```

注册（**并行**执行，避免阻塞其它 tool）：

```rust
use astrcode_extension_sdk::{
    builder::{tool, tool_handler},
    tool::{ExecutionMode, HostResource, ToolPlan},
};

registrar.tool(
    tool("agent")
        .description("Delegate to a subagent…")
        .parameters(/* 与内置 AGENT_TOOL_PARAMETERS 相同 */)
        .execution_mode(ExecutionMode::Parallel)
        .build(),
    tool_handler(
        |_ctx| async move { Ok(ToolPlan::host(HostResource::Session)) },
        |ctx| async move {
            let args: AgentArgs = ctx.arguments()?;
            run_agent_via_host(&args, &ctx).await
        },
    ),
);
```

### 通过 `ctx.host()` 派生子会话

`ToolContext` 直接提供宿主管控的调用事实与宿主客户端：

- `ctx.session_id()`：当前 session，必定存在；
- `ctx.call_id()`：宿主归属的当前 tool call id；没有 call id 时为 `None`；
- `ctx.working_dir()`：宿主校验后的工作目录，必定存在；
- `ctx.turn_id()`：当前 tool call 所属 turn 的真实 ID；没有 turn attribution 时为 `None`。

创建子会话并提交后台 turn（**在 handler 内请用异步 `HostSubmitTurnRequest::background`**，避免 peer 死锁）：

```rust
use astrcode_extension_sdk::{
    extension::ExtensionCall,
    wire::session::{
        HostCreateSessionRequest, HostSubmitTurnRequest, SessionToolSelectionDto,
    },
};

let mut create = HostCreateSessionRequest::new(agent_name);
create.system_prompt = Some(system_prompt);
create.model_preference = Some(model);
create.ephemeral = true;
create.tool_selection = Some(SessionToolSelectionDto::all_except(["agent"]));

let created = ctx.host().session_control()?.create_child(create).await?;
let mut submit = HostSubmitTurnRequest::background(created.session_id, args.prompt);
submit.notify_parent_on_complete = Some(format!(
    "Subagent '{}' finished: {}",
    agent_name, args.description
));
let submitted = ctx.host().session_control()?.submit_turn(submit).await?;
```

若用户传 `waitForResult: true`，外置实现应降级为 `false` 并说明"外置插件仅支持后台子 Agent"，或返回 `ExtensionError::invalid_input(...)`；需要同步等待结果的整段 pipeline 改用下文 `Extension::start` 受管后台任务。

`tool_call_id` 由宿主从当前调用上下文写入 create/submit 的内部请求，worker 不能在 wire 请求中指定或伪造。

### 后台任务与外置 agent（`Extension::start` + `ctx.tasks()`）

handler 之外长期驱动宿主的逻辑（轮询循环、外置 agent pipeline）应在 `Extension::manifest()` 中声明 `ExtensionCapability::InputDelivery`，并在 `Extension::start(ctx)` 中用 `ctx.tasks().spawn(...)` 启动：

```rust
use astrcode_extension_sdk::{
    extension::{ExtensionCall, ExtensionError, ExtensionStartContext},
    wire::session::{
        HostCreateRootSessionRequest, HostRootSubmitTurnRequest, HostSessionTargetRequest,
    },
};

// 实现 `start` / `stop` 等异步方法时，需在 `impl Extension` 上标注 `#[async_trait::async_trait]`。
async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
    let host = ctx.host().clone();
    ctx.tasks().spawn("agent-pipeline", async move {
        let Ok(sessions) = host.session_control() else {
            return;
        };
        let Ok(root) = sessions
            .create_root(HostCreateRootSessionRequest {
                working_dir: Some("/path/to/worktree".into()),
                ..Default::default()
            })
            .await
        else {
            return;
        };
        // 默认 wait_for_result: true，同步等待 turn 完成
        let _output = sessions
            .submit_root_turn(HostRootSubmitTurnRequest::new(&root.session_id, "review"))
            .await;
        let _ = sessions
            .dispose_root(HostSessionTargetRequest {
                target_session_id: root.session_id,
            })
            .await;
    });
    Ok(())
}
```

约束与语义：

- `ExtensionStartContext` 及其后台任务由根部 `PeerHandle` 构造，**结构上不带父调用上下文**（`parent_invoke_id == None`）；宿主按 detached context 处理，要求 Session/Workspace 上下文的操作会返回 `context_unavailable`，请通过 `ctx.host().session_control()?` 使用 root session 域方法（`create_root` / `submit_root_turn` / `root_state` / `dispose_root` / `fork_root`）。
- 切勿在 `start()` 返回前直接同步等待 `ctx.host()`：激活尚未完成，只有放进 `ctx.tasks().spawn(...)` 的任务才会在 S5R `Activate` 完成后被唤醒并获准调用 `PeerHandle`。
- 后台 `submit_root_turn` 允许 `wait_for_result: true`（默认值）：后台任务不持有 handler admission permit，不会与被提交 turn 的回调形成互等。**handler 内**的 `submit_turn(wait_for_result: true)` 仍被宿主拒绝。
- 后台无调用上下文，`create_root` 必须显式给出 `working_dir`。
- worker 崩溃后正在跑的 turn 会变孤儿：插件重启后凭 `root_state` 检查自己持有的 root session，再 `dispose_root` 回收；宿主侧不做 GC。
- 每个并发等待中的 turn 占用一个宿主重入槽（上限 8），超出报 `ReentrancyExceeded`。

### 会话状态与扩展事件

会话内的扩展私有状态使用 `ctx.host().session_state()?`：

```rust
use astrcode_extension_sdk::host::{HostSessionStateReadRequest, HostSessionStateWriteRequest};

let state = ctx.host().session_state()?;
state
    .write(HostSessionStateWriteRequest {
        key: "last-run".into(),
        content: "complete".into(),
    })
    .await?;
let current = state
    .read(HostSessionStateReadRequest {
        key: "last-run".into(),
    })
    .await?;
```

key 只接受 1–128 个 ASCII 字母、数字、`_`、`.`、`-`，且不能是 `.` 或 `..`；缺失值通过 `state.content == None` 表达，state value 以 UTF-8 字节计最多 1 MiB。

### Agent 定义文件从哪来？

内置扩展通过 SDK 的宿主路径 API 扫描 `~/.claude/agents`、`~/.astrcode/agents` 以及对应的项目目录。Agent frontmatter 支持 `tools` 白名单和 `disallowedTools` 黑名单；省略两者时继承父 session 的工具边界，两者同时存在时黑名单优先。各内置 Agent 的附加限制定义在各自 Markdown frontmatter 中：`explore` 使用只读白名单，`reviewer` 额外获得仅用于检查和验证的 `Bash`，`execute` 通过 `disallowedTools: Task` 禁止递归委派；Claude 名称 `Task` 会被规范化为 AstrCode 工具名 `agent`。最终有效工具集仍会与整条父 session 边界取交集，不能通过 Agent 配置扩大权限。自定义 Agent 若省略两者则不会附加隐藏限制。

外置二进制可：

- 在插件内自行扫描 `.md` + 解析 frontmatter，或
- 把若干内置 agent 编进 `include_str!`（参考 `crates/astrcode-builtin-extensions/src/agent_tools/builtin_agents/`）。

### 与 AstrCode 的衔接（数据流）

```mermaid
sequenceDiagram
    participant Host as AstrCode 宿主
    participant Ext as 外置 Extension 子进程 (run_stdio)
    Host->>Ext: handler.invoke(tool: agent)
    Ext->>Host: astrcode.session.control.create
    Ext->>Host: astrcode.session.control.submit_turn
    Host-->>Ext: HandlerResult
    Ext-->>Host: ToolOutcome
    Note over Host: prompt_build 钩子注入 Agents 列表
```

宿主加载：磁盘扩展源读取 `extension.json` → 启动子进程 → `Initialize` 交换 manifest → `S5rExtension::register` 把 tools/hooks 注册进 `ExtensionRunner`，之后与内置扩展一样参与 `pre_tool_use` / `prompt_build` / LLM tool 调用。

### 参考代码

| 用途 | 位置 |
|---|---|
| 内置 agent 完整逻辑（进程内） | `crates/astrcode-builtin-extensions/src/agent_tools/` |
| s5r Rust 子进程写法 | `crates/astrcode-extensions/tests/s5r-guest/src/main.rs` |
| E2E | `cargo test -p astrcode-extensions --test s5r_e2e_test` |

### 本地调试

```bash
# 1. 编译插件
cargo build --release

# 2. 放到扩展目录并写 extension.json

# 3. 启动 AstrCode 后看日志；插件调试输出写 stderr，不要写 stdout
RUST_LOG=astrcode_extensions=debug astrcode ...
```

若工具未出现：检查 `extension_id`、握手是否成功、是否声明所需 capability、handler 是否在 `Extension::register()` 中注册。

## Plugin services

Declare Required/Optional dependencies with `builder::manifest(...)` and register implementations with `Registrar::service("example.lookup@1", handler)`. Registration validates literal keys; callers use `ServiceKey::new("example.lookup", 1)?` or parse `"example.lookup@1"`. A dependency also grants permission to call that exact service. Use `manifest(...).allow_service(key)` for permission without an activation dependency. Duplicate providers are blocked rather than selected by load order.

A `ServiceHandler` receives `ServiceContext` and JSON input and returns JSON or `HostError`. Read the direct caller with `caller_extension_id()` and scoped facts with `working_dir()` and `session_id()`. Implement the same input validation as any other external boundary. Do not read identity or workspace authority from business input. Obtain provider-owned host capabilities through `ExtensionCall::host()`.

Both in-process extensions and Rust S5R workers call `ctx.host().services()?.invoke(&key, input).await`. Python exposes `ServiceKey`, `DependencyKind`, `worker.service(key)` (including decorator form), `worker.dependency(...)`, `worker.allow_service(...)`, and `HostClient.services().invoke(key, input)`. Python worker background handles also expose `services()`, with the instance's detached scope.

Tools must declare `HostResource::ExtensionService` plus any resources needed by the provider's nested host operations. Service permission does not expand an approved tool resource lease. Do not call services synchronously inside `Extension::start` or Python `on_activate`: Required dependencies are resolved before initialization, but the service call surface opens only after the candidate batch commits. Optional dependencies can return `backend_unavailable`; handle that result to degrade locally.

Workers using services require `extension_services_v1`; older workers without service declarations continue to load. See [the service design](architecture/extension-services.md) for lifecycle, snapshot and wire compatibility rules.
