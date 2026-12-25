# 配置指南

> 以当前代码为准（`astrcode-core::config`、`astrcode-storage::config_store`、`astrcode-runtime` 启动流程）。

AstrCode 使用 **TOML 配置文件 + 环境变量** 管理 LLM、运行时行为、权限与内置扩展参数。所有用户可见字段使用 **camelCase**；顶层 `Config`、`ConfigOverlay`、`Profile`、`ModelConfig`、`PermissionsSection` 等结构启用了 `deny_unknown_fields`（拼写错误时错误信息会提示可能的 camelCase 写法），`runtime` 段为兼容演进未开启 `deny_unknown_fields`。

---

## 1. 配置文件一览

| 文件 | 路径 | 结构类型 | 说明 |
|------|------|----------|------|
| 主配置 | `~/.astrcode/config.toml` | [`Config`] | LLM profile、runtime、permissions、`extensions` |
| 项目覆盖 | `<workspace>/.astrcode/config.toml` | [`ConfigOverlay`] | 仅写需覆盖的字段；**服务启动时**按启动工作目录合并进主配置 |
| 全局 MCP | `~/.astrcode/mcp.json` | `mcpServers` | MCP 客户端（与 `config.toml` 分离） |
| 项目 MCP | `<workspace>/.astrcode/mcp.json` | 同上 | 默认**不加载**；设置 `ASTRCODE_ENABLE_PROJECT_MCP=1` 后启用，同名 server 覆盖全局 |
| 上次可用快照 | `~/.astrcode/.last-known-good.toml` | `Config` | 解析成功时自动写入，启动失败时回退 |

[`Config`]: ../crates/astrcode-core/src/config/raw.rs
[`ConfigOverlay`]: ../crates/astrcode-core/src/config/raw.rs

**项目覆盖生效范围**：在 `astrcode-server` / CLI 启动时，对 **启动时的工作目录**（默认 `std::env::current_dir()`）读取 `.astrcode/config.toml` 并合并。之后在其他目录创建的 session 仍使用已合并后的全局有效配置；若需按仓库分别覆盖，请在该仓库目录下启动进程。

**热更新**：设置页/API 更新时，宿主先解析 core 配置，并在当前运行代之外构造发生变化的
Extension 实例；所有候选完成配置校验和 `start()` 后才保存配置并发布新代。任一候选失败时会被
停止并丢弃，磁盘与运行态继续使用上一已提交代。直接修改磁盘文件再触发 reload 时，文件本身已经
是 desired config；候选失败只保留上一运行代，磁盘内容不会被宿主反向覆盖，修正后可再次 reload。
未变化 Extension 的来源指纹与规范化配置完全相同时复用原实例，不会因无关 core 配置更新而重启。

---

## 2. 主配置结构示例

以下为一个带常见字段的完整示例（首次运行若不存在 `config.toml`，程序实际仅写入空骨架 `version = "1"`、`activeProfile = ""`、`activeModel = ""`、`profiles = []`，不会预填任何 provider）：

```toml
version = "1"
activeProfile = "deepseek"
activeModel = "deepseek-v4-flash"

[runtime]
llmConnectTimeoutSecs = 10
llmReadTimeoutSecs = 90
llmMaxRetries = 5
llmRetryBaseDelayMs = 1000
compactAutoEnabled = true
compactThresholdPercent = 83.5
compactKeepRecentTurns = 1
agentMaxDepth = 2
agentToolMaxParallelCalls = 5
approvalMode = "manual"
defaultWithoutProject = false

[permissions]
deny = []
ask = []
allow = []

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

[extensions.astrcode-web-tools.search]
provider = "duckduckgo"
```

默认不内置激活模型，也不写入 profiles；首次启动可以打开 UI，用户再到模型配置中添加 provider/profile 并设为当前模型。Provider 预设由 `/api/config/provider-catalog` 提供。完整默认常量见 [`defaults.rs`](../crates/astrcode-core/src/config/defaults.rs)。

---

## 3. 顶层字段

| 字段 | 类型 | 说明 |
|------|------|------|
| `version` | string | 配置格式版本，当前 `"1"` |
| `activeProfile` | string | 当前 profile 名称 |
| `activeModel` | string | 当前模型 `id`（须存在于该 profile 的 `models`） |
| `runtime` | object | 超时、compact、Agent、审批模式、工作区、扩展开关，见 §4 |
| `permissions` | object | Tool Gate DSL，见 §5 |
| `sandbox` | object | 宿主机 OS 进程/路径/网络沙箱与交互式提权策略，见 §5.1 |
| `profiles` | array | LLM 提供者列表，见 §6 |
| `extensions` | object | 扩展 id → 扩展自定义配置，见 §8 |
| `remoteExtensions` | object | 全局远程 S5R WebSocket 扩展配置（仅全局生效），见 §8.9 |

> 说明：后台辅助模型请按扩展单独配置（例如 `[extensions."astrcode.memory".consolidationModel]` / `profileModel`）。

---

## 4. `runtime` 字段

| 字段 | 默认 | 说明 |
|------|------|------|
| `llmConnectTimeoutSecs` | `10` | LLM 连接超时（秒） |
| `llmReadTimeoutSecs` | `90` | LLM 读取超时（秒） |
| `llmMaxRetries` | `5` | 失败重试次数 |
| `llmRetryBaseDelayMs` | `1000` | 指数退避基础延迟（毫秒） |
| `compactAutoEnabled` | `true` | 上下文占用超阈值时自动 compact |
| `compactThresholdPercent` | `83.5` | 触发自动 compact 的上下文占用百分比 |
| `compactMaxRetryAttempts` | `3` | compact LLM 调用最大重试 |
| `compactMaxOutputTokens` | `20000` | compact 摘要最大输出 token |
| `compactKeepRecentTurns` | `1` | 自动/反应式 compact 保留的最近完整 user turn 数；省略该字段使用默认语义 |
| `compactCircuitBreakerThreshold` | `3` | 连续 compact 失败后暂停自动 compact |
| `compactCircuitBreakerCooldownSecs` | `60` | 熔断冷却时间（秒） |
| `predictiveCompactEnabled` | `false` | 预测性 compact（当前轮可能溢出前提前压缩） |
| `predictiveCompactBaselineGrowthTokens` | `15000` | 预测增长 token 保底值 |
| `postCompactMaxFiles` | `5` | compact 后恢复的文件数上限 |
| `postCompactTokenBudget` | `50000` | 恢复文件总 token 预算 |
| `postCompactMaxTokensPerFile` | `5000` | 单文件恢复 token 上限 |
| `agentMaxDepth` | `2` | 子 Agent 最大嵌套深度（root=0） |
| `agentToolMaxParallelCalls` | `5` | 单轮并行工具调用上限 |
| `allowApiKeyShellCommand` | `false` | 是否允许 `apiKey` 使用 `!command` 从 shell 读取密钥 |
| `approvalMode` | `"manual"` | **全局**审批模式：`"manual"` 需确认；`"yolo"` 跳过 Ask。对所有 session 生效（每轮 turn 从有效配置读取，非「每个 session 单独记忆」）。Web 设置页保存后写入本字段。CLI/TUI 进程内启动时，若未设置此项则**默认 yolo**；`astrcode tui --manual` / `--yolo` 可强制覆盖。HTTP `server` 子命令未设置时仍为 `manual`。 |
| `defaultWithoutProject` | `false` | 新建对话时是否默认无需选择项目目录（直接落入当前生效的无项目默认工作区）。可在设置页「工作区」或通过 `POST /api/config/workspace` 更新。 |
| `defaultWorkspaceDir` | `~/.astrcode/workspace` | 无项目对话（`POST /api/sessions` 省略或留空 `workingDir`）使用的自定义默认工作目录，须为绝对路径或 `~` 前缀路径；留空或省略时自动托管到 `~/.astrcode/workspace`（遵循 `ASTRCODE_HOME_DIR`）并在需要时自动创建，对应会话在前端侧边栏归入 `Conversations` 分组。 |
| `extensionStates` | `{}` | 扩展启停，见 §7 |

---

## 5. `permissions`（Tool Gate）

```toml
[permissions]
deny = [{ tool = "shell", pattern = "rm -rf" }]
ask = [{ tool = "write", path = "/etc/**" }]
allow = [{ tool = "read" }]
```

| 字段 | 说明 |
|------|------|
| `deny` / `ask` / `allow` | 规则数组，按链优先级评估（实现见 `astrcode-session::permission`） |
| 规则.`tool` | 工具名 |
| 规则.`pattern` | 可选，对序列化后的工具输入 JSON 做**字面子串**匹配（非 glob） |
| 规则.`path` | 可选，对路径型资源做 **glob** 匹配（非法 glob 模式会 fail-closed 拒绝） |

默认权限链顺序：`deny` → `SessionToolSelection` → `YoloMode` → `allow` → `ask` → 敏感文件 / 进程（仅无 OS 沙箱兜底时） / Opaque 资源询问 → `FallbackAllow`。也就是说，默认保持 `sandbox.mode = "full_access"`（未开启 OS 沙箱），行为与原版完全一致；一旦在 `[sandbox]` 或 `/sandbox mode workspace_write` 开启受限 OS 沙箱，`shell`/`shell_poll` 由内核沙箱兜底，不再每次前置弹窗打扰；常规非敏感工具若未命中 `deny`/`ask` 且未触发资源保护策略，默认放行；只有非法 `path` glob 或显式规则才会 fail-closed 拒绝。

### 5.1 `sandbox`（宿主机 OS 沙箱与交互式提权）

AstrCode 内置 Codex 风格的 **OS 级进程与宿主边界沙箱**（`astrcode-core::sandbox` + `astrcode-infra::sandbox` + `HostRouter`），**默认不开启**（`mode = "full_access"`）。显式切到 `"workspace_write"` 或 `"read_only"` 后即进入 **Sandbox-First** 模式：工具直接在受限沙箱内运行，仅在真正触碰沙箱边界时按 `escalation` 策略请求交互式提权并单次重试（纯网络受阻时仅放开本次出站网络，保持文件系统隔离不变）。

```toml
[sandbox]
mode = "full_access" # "full_access"（默认关闭） | "workspace_write" | "read_only"
network = "disabled"
escalation = "on_request"
writableRoots = []
protectedSubpaths = [".git/hooks", ".git/config", ".astrcode"]
deniedReadPaths = ["~/.ssh", "~/.aws", "~/.gnupg", "~/.kube", "~/.astrcode/config.toml"]
failClosed = true
```

| 字段 | 默认 | 说明 |
|------|------|------|
| `mode` | `"full_access"` | 隔离级别：`"full_access"`（默认关闭沙箱隔离，保留原有 `ProcessResourceAskPolicy` 手动确认）、`"workspace_write"`（开启工作区沙箱：仅允许写当前工作区、`writableRoots` 与私有临时目录，保护敏感子路径，并跳过 `shell` 前置弹窗）、`"read_only"`（禁止一切写入） |
| `network` | `"disabled"` | 在受限模式（`workspace_write` / `read_only`）下生效的出站网络策略：`"disabled"`（拦截 `HostRouter` 网络工具并在 Linux/macOS 启用子进程断网）或 `"unrestricted"`；`full_access` 模式下始终放行 |
| `escalation` | `"on_request"` | 沙箱受阻时的提权策略：`"never"`（直接向模型返回 `[SANDBOX_DENIED]`）、`"on_failure"`（先在沙箱内执行，受阻后经审批通道请求单次提权重试——网络受阻仅放开本次网络、文件/进程受阻单次放开 `full_access`）、`"on_request"`（除失败后提权外，也允许声明了 `sandboxPermissions: "require_escalated"` 的工具在执行前主动申请提权） |
| `writableRoots` | `[]` | `workspace_write` 模式下除工作区外额外允许写入的目录（须为绝对路径或 `~` 前缀路径） |
| `protectedSubpaths` | `[".git/hooks", ".git/config", ".astrcode"]` | `workspace_write` 模式下强制只读的工作区相对子路径（防止通过 git hooks 或配置篡改逃逸） |
| `deniedReadPaths` | `["~/.ssh", "~/.aws", "~/.gnupg", "~/.kube", "~/.astrcode/config.toml"]` | 非 `full_access` 模式下禁止读取的宿主机敏感路径（支持 `~` 展开） |
| `failClosed` | `true` | 当宿主机缺少可用 OS 沙箱后端时是否拒绝拉起子进程；设为 `false` 且无后端时回退为非隔离执行并自动恢复手动进程审批 |

**各平台 OS 进程沙箱后端**：

| 平台 | 内核机制 | 文件系统写隔离 | 受保护子路径只读 | 子进程敏感路径读拦截 | 子进程网络隔离 |
|------|----------|----------------|------------------|----------------------|----------------|
| macOS | Seatbelt（`sandbox-exec`） | 支持 | 支持 | 支持 | 支持 |
| Linux / WSL2 | bubblewrap（`bwrap`） | 支持 | 支持 | 支持（空 tmpfs / `/dev/null` 末层遮蔽） | 支持（`--unshare-net`） |
| Windows | Restricted Token（`WRITE_RESTRICTED`）+ 每工作区 Capability SID ACL + Job Object | 支持（注：受限 token 需保留 `Everyone` 以允许 `\Device\Null` 与 `.NET CLR` 初始化；宿主外显式配置 `Everyone` 可写的目录需靠容器沙箱强隔离） | 支持（显式 Deny ACE，覆盖 `Everyone`） | `HostRouter::workspace` 工具层强制拦截；子进程读拦截上报 `enforces_denied_reads = false`（需容器沙箱） | `HostRouter::network` 强制拦截；子进程原生 socket 需配合容器沙箱（`astrcode-sandbox`） |

> **会话级动态覆盖与全局持久化控制**：除直接编辑 `config.toml` 外，授权扩展（声明 `sandbox_control` 能力）既可通过 `astrcode.sandbox.set_policy` 或 `/sandbox` 命令在单会话内临时切换 `mode` / `network` / `escalation` / `extra_writable_roots`（或 `reset` 恢复默认），也可通过 `astrcode.sandbox.update_config` 原子更新并持久化全局 `[sandbox]` 与 `runtime.approvalMode`（即时热生效、不重启扩展）；持久 `shell_session` 会按策略指纹隔离，策略变更后自动失效重建。

---

## 6. Profile 与模型

### 6.1 Profile

| 字段 | 说明 |
|------|------|
| `name` | 唯一标识，供 `activeProfile` 引用 |
| `providerKind` | 展示/分组用 provider 家族，如 `openai`、`anthropic`、`deepseek` |
| `wireFormat` | 实际协议格式：`openai_chat_completions`、`openai_responses`、`anthropic_messages` |
| `authScheme` | API key 鉴权方式：`bearer`、`x_api_key`、`none` |
| `baseUrl` | API 根 URL；Anthropic 若 URL 无 `/v1` 段会自动补全 |
| `apiKey` | 见 §6.3；可省略，则按 profile 名回退已知环境变量 |
| `models` | 模型列表 |
| `capabilities` | 可选：`supportsPromptCacheKey`（官方 `api.openai.com` 默认 `true`）、`promptCacheRetention`（Anthropic 默认 5m，可选 `1h`；OpenAI 可选 `in_memory` / `24h`）、`supportsStreamUsage`、`supportsStrictToolUse` |

`supportsStrictToolUse` 控制是否把工具自身的 `strict` 声明发送给 provider。旧配置缺少该字段时按
`false` 处理；OpenAI-compatible 网关需确认兼容后显式开启。第一方 bundled Extension 工具默认
声明 `strict`（MCP 暂不声明）。发送前会从工具的自然参数契约编译 provider 专用 Schema：

- OpenAI：递归关闭额外属性，并把可选字段转换为 required + nullable；
- Anthropic：递归关闭额外属性，移除其 strict 子集不支持、但仍由执行器校验的约束关键字；
- 无法安全编译的 Schema 在网络请求前返回带工具名和 Schema 路径的错误。

OpenAI strict 可能因此为原本可选的字段返回 `null`。工具注册表会依据原始 Schema，只把“原本
可选且原始类型不接受 null”的对象属性还原为缺省；显式 nullable、required null 和数组中的合法
null 不会被吞掉。执行器看到的仍是原始工具契约。

Anthropic 还限制单次请求中的 strict 工具、可选参数和 union 数量。超过硬上限时，wire 副本按
Bundled → Extension 的顺序尽可能保留 strict，并在必要时把部分 optional 编译
为 nullable union；仍无法容纳的工具仅在该次 Anthropic 请求中降级为非 strict，并输出包含工具
名的 warning。Bundled composition catalog 把 Coding Extension 放在其他第一方工具之前，因而
`read`、`read_tool_result`、`write`、`edit`、`patch`、`glob`、`grep`、`shell`、`shell_poll`、`shell_session` 优先保留 strict。
十个 Coding Schema 按稳定顺序参与 Anthropic strict-tool 预算；若与其他 bundled Extension 的
schema 合计超过 provider 容量，wire compiler 只对本次请求中靠后的超限项做确定性降级，注册表中的
原始 strict 定义不会被修改。不要通过提高本地上限或把可选字段强制改成非 nullable required 来
伪装全部工具均可 strict：前者会被 provider 拒绝，后者会改变模型可见的工具语义。

该开关只表示 provider 支持 OpenAI / Anthropic 的**逐工具** strict 契约，不代表所有厂商的等价
能力都能复用同一字段：

| Provider | 官方约束方式 | 当前处理 |
|----------|--------------|----------|
| OpenAI | `tools[].function.strict`（Chat）或 `tools[].strict`（Responses） | 官方 preset 开启 |
| Anthropic | `tools[].strict`，且有单次请求聚合上限 | 官方 preset 开启；超限按上述规则确定性降级 |
| DeepSeek | `/beta` 端点，且本次请求的全部函数都必须为 strict | 默认关闭，不能仅切换该开关 |
| Qwen、Ark、Zhipu | 当前 preset 未确认与逐工具 strict 契约一致 | 默认关闭 |

无法解析且不能安全修复的 provider 工具参数不会被替换成空对象执行；运行时会保留原始参数并生成
配对的错误结果，让模型重新生成符合 Schema 的调用。

### 6.2 模型

| 字段 | 说明 |
|------|------|
| `id` | 模型标识 |
| `maxTokens` | 最大输出 token（缺省解析为 `8192`） |
| `contextLimit` | 上下文窗口（缺省 `65536`） |
| `modelOptions.thinking` | 推荐的统一推理配置：`enabled`、可选 `effort`、可选 `budgetTokens` |
| `thinkingCapability` | 自定义模型的显式能力声明；内置已知模型通常无需填写 |

不写 `modelOptions.thinking` 表示沿用模型默认行为；显式 `{ enabled = false }` 表示要求
provider 关闭 Thinking。部分模型（例如 OpenAI Responses 的 o 系列）无法显式关闭，此时设置页
不会提供“关闭”选项，HTTP 更新会拒绝该配置，手写配置会在解析时输出能力告警。

```toml
# OpenAI Responses：使用推理强度
modelOptions = { thinking = { enabled = true, effort = "medium" } }

# Anthropic 旧版 extended thinking：使用 token 预算
modelOptions = { thinking = { enabled = true, budgetTokens = 4096 } }

# DeepSeek / Zhipu Chat Completions：仅开关
modelOptions = { thinking = { enabled = true } }
```

内置能力按 `providerKind + wireFormat + model id` 解析。自定义或兼容网关若不在内置目录中，可在
模型上声明 `thinkingCapability`：

```toml
thinkingCapability = { wireMapping = "open_ai_chat", allowedEffort = [], canDisable = true }
```

`wireMapping` 可为 `open_ai_responses`、`anthropic_adaptive`、`anthropic_budget`、
`open_ai_chat`；`allowedEffort = []` 表示仅支持开关，省略表示允许 provider 自定义强度；
`budgetMin` / `budgetMax` 约束预算范围；`canDisable` 缺省为 `true`。
`wireMapping` 仅属于持久化配置和 provider 编码边界，不会通过设置页 API 暴露给客户端。

### 6.3 API Key 解析

| 写法 | 行为 |
|------|------|
| `"env:VAR_NAME"` | 读取环境变量，缺失则启动解析失败 |
| `"!command"` | 执行 shell，stdout（trim）为 key；需 `runtime.allowApiKeyShellCommand = true` |
| 全大写 `VAR_NAME` | 尝试作环境变量；未设置则 **警告** 并把字符串当作明文 key |
| 其他字符串 | 明文 key（不推荐提交到仓库） |

省略 `apiKey`（且 `authScheme != "none"`）时，按 `name` / `providerKind` / `baseUrl` host 自动回退已知环境变量：`openai` → `OPENAI_API_KEY`，`deepseek` → `DEEPSEEK_API_KEY`，`anthropic`（及 `anthropic_messages` wireFormat）→ `ANTHROPIC_API_KEY`，`qwen` → `DASHSCOPE_API_KEY` / `QWEN_API_KEY`，`ark` → `ARK_API_KEY` / `VOLCENGINE_API_KEY`，`zhipu` / `zai` → `ZHIPU_API_KEY` / `BIGMODEL_API_KEY`。

---

## 7. 扩展启停（`runtime.extensionStates`）

全部 13 个第一方内置扩展的默认开关如下（与 `BUNDLED_EXTENSION_CATALOG` 及 [`extension-system.md`](extension-system.md) 一致；`/compact` 与 `/recap` 为宿主内置会话命令，不再由单独扩展承载）：

| 扩展 ID | 默认 | 说明 |
|---------|------|------|
| `astrcode-coding` | 启用 | workspace 文件读写、搜索与受监管/持久 shell 工具 |
| `astrcode-lsp` | 启用 | stdio LSP 语义导航与诊断（`lsp`） |
| `astrcode-agent-tools` | 启用 | 子 Agent 工具（`agent`） |
| `astrcode-mcp` | 启用 | MCP 客户端与 `tool_search_tool` |
| `astrcode-skill` | 启用 | `SKILL.md` 发现、`Skill` 工具与动态斜杠命令 |
| `astrcode-todo-tool` | 启用 | Todo 进度追踪工具（`todoWrite`） |
| `astrcode-mode` | 启用 | Code / Plan 模式切换与只读门控 |
| `astrcode-goal` | 启用 | session goal 与自动续跑 |
| `astrcode-web-tools` | 启用 | `web-search` / `fetch-url` |
| `astrcode-future-tasks` | 启用 | 定时（5 字段 cron）与一次性 Future Tasks 调度器 |
| `astrcode.memory` | **关闭** | 多用户 SQLite 持久化记忆底座与 `memory.*@1` 服务 |
| `astrcode-channels` | **关闭** | Telegram、QQ（OneBot v11）与 QQ 官方机器人通道 |
| `astrcode-sandbox` | **关闭** | 容器沙箱工具（`sandbox_exec` / `sandbox_python` / `sandbox_files`）、`sandbox.*@1` 服务、`/sandbox` 命令与 Workbench 面板 |

```toml
[runtime.extensionStates]
"astrcode.memory" = true
"astrcode-mode" = false
```

显式 `false` / `true` 覆盖默认策略。与 [`extension-system.md`](extension-system.md) 中的内置扩展表一致。

---

## 8. `extensions` 段（按扩展 id）

键为扩展 ID，值为扩展自行反序列化的配置值（`ExtensionStartContext::config().deserialize()`）。TOML 中无法表达 `null`，需要“未设置”语义时请省略字段。

### 8.1 `astrcode-coding`

| 字段 | 默认 | 说明 |
|------|------|------|
| `shellTimeoutSecs` | 未设置（无总时限） | `shell` 未显式提供 `timeout` 时使用；显式配置范围 1–600 秒，热更新只影响后续调用 |

```toml
[extensions.astrcode-coding]
shellTimeoutSecs = 180
```

### 8.2 `astrcode.memory`

| 字段 | 默认 | 说明 |
|------|------|------|
| `autoExtract` | `true` | 是否启用后台增量巩固提取 |
| `autoExtractAfterSave` | `true` | `memory_save` 后是否触发增量同步 |
| `maxChangedSessions` | `5` | 单轮扫描最多处理的变更 session 数 |
| `minConversationChars` | `200` | 短于此次数的增量片段跳过提取 |
| `maxContextAgeDays` | `90` | 经历记录基础半衰期/归档参考天数 |
| `injectProjectMemoriesPerTurn` | `true` | 是否在每轮请求前实时注入相关记忆 |
| `minProjectMemoryScore` | `0.35` | 召回最低相关分阈值（0–1） |
| `minRecallQueryChars` | `12` | 过短输入跳过自动召回 |
| `profileBudgetChars` | `2000` | 常驻画像编译块字符预算（>= 200） |
| `autoRecallMaxItems` | `3` | 单轮自动召回条数上限（>= 1） |
| `autoRecallMaxChars` | `500` | 单轮自动召回字符上限（>= 80） |
| `consolidationTurnThreshold` | `6` | 触发增量巩固的新增轮次阈值（>= 1） |
| `consolidationIdleSecs` | `60` | 触发增量巩固前的空闲宽限秒数 |
| `includeChannelSessions` | `true` | 是否纳入 `astrcode-channels` 渠道会话进行巩固 |
| `exportMarkdownView` | `false` | 是否额外导出只读 Markdown 视图（`MEMORY.md`、`projects/<key>/MEMORY.md`、`exports/<ns>.md`） |
| `consolidationModel` | 复用会话模型 | 后台巩固辅助模型：`{ profileName?, modelId?, fallbackToSessionModel = true }` |
| `profileModel` | 跟随 `consolidationModel` | 深度画像重塑模型：`{ profileName?, modelId?, fallbackToSessionModel = true }` |
| `embedding` | `{ mode = "auto" }` | 向量后端：`mode`（`"auto" \| "api" \| "local" \| "none"`）、`apiBaseUrl?`、`apiKey?`、`apiKeyEnv?`、`apiModel?`、`apiChunkChars = 1200`（>= 64）、`localModelDir?`、`localDownloadBaseUrl`（默认 HuggingFace `potion-multilingual-128M`） |
| `serviceAccessPolicy` | 预授权 `astrcode-channels` | 跨插件 `memory.*@1` 命名空间授权规则数组：`[{ extensionId, namespacePattern, allowRead, allowWrite }]`（默认授予 `astrcode-channels` 写 `owner`、读写 `group:*` 与 `person:*`） |

**数据目录**（与 config 分离）：

- 唯一权威存储：`~/.astrcode/extension_data/astrcode.memory/memory.db`（单文件 SQLite）。
- 本地向量模型缓存（启用 `local` / `auto` 且下载后）：`~/.astrcode/extension_data/astrcode.memory/models/potion-multilingual-128m/`。

### 8.3 `astrcode-web-tools`

| 工具 | 名称 |
|------|------|
| 网页搜索 | `web-search` |
| URL 抓取 | `fetch-url` |

**`search`**

| 字段 | 默认 | 说明 |
|------|------|------|
| `provider` | `duckduckgo` | `duckduckgo` / `brave` / `serper` / `deepseek` |
| `braveApiKey` / `braveApiKeyEnv` | — | Brave 密钥或环境变量名 |
| `serperApiKey` / `serperApiKeyEnv` | — | Serper 同上 |
| `deepseekApiKey` / `deepseekApiKeyEnv` | 环境变量 `DEEPSEEK_API_KEY` | DeepSeek 搜索密钥或环境变量名，显式密钥优先 |
| `defaultMaxResults` | `5` | 默认条数 |
| `requestTimeoutSecs` | `30` | 请求超时 |

选用 `provider = "deepseek"` 时，`web-search` 通过独立搜索 API 获取标题、链接和摘要，可搭配任意聊天模型。缺少密钥时工具会报错。成功返回非空结果的请求按次计费。[DeepSeek 官方说明](https://api-docs.deepseek.com/zh-cn/guides/search/)

**`fetch`**

| 字段 | 默认 | 说明 |
|------|------|------|
| `requestTimeoutSecs` | `60` | 请求超时 |
| `maxContentBytes` | `10485760` | 响应体上限 |
| `maxOutputChars` | `100000` | 返回给模型的字符上限 |
| `summarizerMaxOutputTokens` | `4096` | 小模型摘要请求的输出 token 上限；实际值仍受模型能力上限约束 |
| `userAgent` | AstrCode 默认 UA | HTTP User-Agent |
| `cacheTtlSecs` | `900` | 缓存 TTL |
| `cacheMaxEntries` | `64` | 缓存条目数 |
| `cacheMaxBytes` | `52428800` | 缓存总字节 |
| `maxRedirects` | `10` | 最大重定向 |

`fetch-url` 阻止 localhost 与私网地址（SSRF 防护）。

缓存命中会复用首次请求的最终 URL，并按最终来源重新应用预批准规则；例如，`github.com/anthropics` 重定向至同域 `/login` 时，后续命中缓存不会误把 `/login` 当作预批准文档。

### 8.4 `astrcode-channels`

`astrcode-channels` 默认关闭，需在 `[runtime.extensionStates]` 中启用 `"astrcode-channels" = true`。当前支持 **Telegram Bot**、**QQ（OneBot v11：NapCat / Lagrange / LLOneBot）** 与 **QQ 官方机器人（官机：`q.qq.com`）**。通道创建的顶层 session 绑定扩展启动时的宿主 workspace，通道配置不能覆盖该路径。

#### Telegram

```toml
[extensions.astrcode-channels.telegram]
enabled = true
botTokenEnv = "TELEGRAM_BOT_TOKEN"
allowedChatIds = ["123456789"]
allowedOrigins = []
allowAllChats = false
groupRequireMention = true
wakePrefixes = []
registerCommands = false
streaming = false
sendTyping = true
requestTimeoutSecs = 30
pollTimeoutSecs = 25
maxReplyChars = 3500
```

未设置 `allowAllChats = true` 时应配置 `allowedChatIds` 或 `allowedOrigins`（UMO）白名单。`botToken` 可直接写 token（支持 `env:VAR`），更推荐 `botTokenEnv`。

#### QQ（OneBot v11）

支持 **反向 WebSocket（`reverseWs`，推荐默认）** 与 **正向 WebSocket（`forwardWs`）**。

**反向 WebSocket（AstrCode 监听端口，NapCat / Lagrange 主动连入，如 `ws://127.0.0.1:6199/ws`）：**

```toml
[extensions.astrcode-channels.qq]
enabled = true
instanceId = "default"
mode = "reverseWs"
listenHost = "127.0.0.1"
listenPort = 6199
wsPath = "/ws"
accessTokenEnv = "QQ_ONEBOT_TOKEN"
allowedUserIds = ["123456789"]
allowedGroupIds = []
allowedOrigins = []
allowAllPrivate = false
allowAllGroups = false
groupRequireMention = true
wakePrefixes = []
replyWithQuote = true
replyWithAtInGroup = true
actionTimeoutSecs = 30
reconnectIntervalSecs = 5
maxReplyChars = 3000
chunkDelayMs = 600
```

**正向 WebSocket（AstrCode 主动连接 NapCat / Lagrange WebSocket 服务端）：**

```toml
[extensions.astrcode-channels.qq]
enabled = true
mode = "forwardWs"
wsUrl = "ws://127.0.0.1:3001"
accessTokenEnv = "QQ_ONEBOT_TOKEN"
allowedUserIds = ["123456789"]
```

主要字段说明：

| 字段 | 默认 | 说明 |
|------|------|------|
| `mode` | `"reverseWs"` | `"reverseWs"`（反向 WS 服务端）或 `"forwardWs"`（正向 WS 客户端） |
| `listenHost` / `listenPort` / `wsPath` | `"127.0.0.1"` / `6199` / `"/ws"` | `reverseWs` 监听地址、端口与路径 |
| `wsUrl` | — | `forwardWs` 连接目标（`ws://` 或 `wss://`） |
| `accessToken` / `accessTokenEnv` | — | OneBot WS 鉴权 token（支持 `Authorization: Bearer` 与 `?access_token=`） |
| `allowedUserIds` / `allowedGroupIds` / `allowedOrigins` | `[]` | 私聊 QQ 号、群号或 UMO（`qq:default:direct:<qq>` / `qq:default:group:<群号>`）白名单 |
| `allowAllPrivate` / `allowAllGroups` | `false` | 是否放行全部私聊/群聊（未开启时默认 fail-closed） |
| `groupRequireMention` / `wakePrefixes` | `true` / `[]` | 群聊默认需 `@机器人` 触发；`wakePrefixes` 可配置额外唤醒前缀 |
| `replyWithQuote` / `replyWithAtInGroup` | `true` / `true` | 首段回复是否引用原消息、群聊首段是否 `@提问者` |
| `maxReplyChars` / `chunkDelayMs` | `3000` / `600` | 单段最大字符数（自动闭合 Markdown 代码块）与分段间隔毫秒数 |

#### QQ 官方机器人（官机：`qqOfficial`）

对接 QQ 开放平台官方机器人 API，支持 **HTTP Webhook 回调（`webhook`，默认）** 与 **WebSocket Gateway 长连接（`websocket`）**，覆盖 QQ 单聊（C2C）、QQ 群 `@机器人`、QQ 频道（`@机器人`/私域全部消息）与频道私信四个场景。

**Webhook 模式（推荐，配合公网 HTTPS 反代或内网穿透将回调转发到本地监听端口）：**

```toml
[extensions.astrcode-channels.qqOfficial]
enabled = true
instanceId = "default"
mode = "webhook"
appId = "102000001"
clientSecretEnv = "QQ_OFFICIAL_SECRET"
sandbox = false
listenHost = "127.0.0.1"
listenPort = 6196
webhookPath = "/qq/webhook"
enableGroupC2c = true
enablePublicGuild = true
enablePrivateGuild = false
enableGuildDm = false
allowedUserIds = []
allowedGroupIds = []
allowedChannelIds = []
allowedOrigins = []
allowAllPrivate = false
allowAllGroups = false
allowAllGuilds = false
groupRequireMention = true
wakePrefixes = []
requestTimeoutSecs = 30
reconnectIntervalSecs = 5
maxReplyChars = 2000
chunkDelayMs = 600
```

**WebSocket Gateway 模式（免公网地址，需官机应用具备网关接入能力）：**

```toml
[extensions.astrcode-channels.qqOfficial]
enabled = true
mode = "websocket"
appId = "102000001"
clientSecretEnv = "QQ_OFFICIAL_SECRET"
allowAllPrivate = true
```

主要字段说明：

| 字段 | 默认 | 说明 |
|------|------|------|
| `mode` | `"webhook"` | `"webhook"`（接收 QQ 开放平台 Ed25519 签名回调）或 `"websocket"`（主动连官方 Gateway） |
| `appId` / `appIdEnv` | — | QQ 开放平台机器人 AppID（或环境变量名） |
| `clientSecret` / `clientSecretEnv` | — | QQ 开放平台机器人 AppSecret（支持 `env:VAR`；同时用于 OAuth 取 token 与 Webhook Ed25519 签名校验） |
| `sandbox` | `false` | 是否请求 `sandbox.api.sgroup.qq.com` 沙箱环境 |
| `listenHost` / `listenPort` / `webhookPath` | `"127.0.0.1"` / `6196` / `"/qq/webhook"` | `webhook` 模式本地 HTTP 监听地址与路径 |
| `enableGroupC2c` / `enablePublicGuild` / `enablePrivateGuild` / `enableGuildDm` | `true` / `true` / `false` / `false` | 订阅的官方 Intents（仅启用的 Intent 可在 WS 鉴权通过） |
| `allowedUserIds` / `allowedGroupIds` / `allowedChannelIds` / `allowedOrigins` | `[]` | 单聊 `user_openid`、群 `group_openid`、子频道 `channel_id` 或 UMO（`qq_official:default:direct\|group\|channel\|guild_dm:<id>`）白名单 |
| `allowAllPrivate` / `allowAllGroups` / `allowAllGuilds` | `false` | 是否放行全部单聊/群聊/频道（默认 fail-closed） |
| `groupRequireMention` / `wakePrefixes` | `true` / `[]` | 群/频道默认需 `@机器人` 触发；`wakePrefixes` 可配置额外唤醒前缀 |
| `maxReplyChars` / `chunkDelayMs` | `2000` / `600` | 单段最大字符数与分段间隔毫秒数 |

> **官机平台限制提示**：QQ 官方机器人单聊/群聊采用 OpenID 体系（可先设白名单测试，或从被拒绝日志及 `/sid` 命令中查看实际 `openid` 与 UMO）；被动回复需在 5 分钟内携带原消息 `msg_id` 发出且同一 `msg_id` 的 `msg_seq` 需递增；未向 QQ 开放平台申请 URL/白名单权限的官机若发送纯文本链接可能会被平台拦截。

#### 内置通道命令

- `/help`（或 `/start`）：显示使用说明与可用命令
- `/sid`：查看当前聊天 UMO（`platform:instance:direct|group|channel|guild_dm:chatId`）、`chatId`、`senderId` 与绑定的 `sessionId`（未授权聊天被拒绝时日志也会输出 UMO，便于配置白名单）
- `/new`（或 `/reset`）：回收当前绑定会话并开启新会话
- `/status`：查看当前绑定会话的生命周期、执行阶段、排队数与消息数
- `/fork`：分叉当前会话并在新分支上继续对话

> **无头通道审批提示**：AstrCode HTTP `server` 模式下 `runtime.approvalMode` 默认为 `"manual"`；当前通道扩展尚未桥接交互式工具审批弹窗，在通道中使用写入/Shell 等工具建议配合 `permissions.allow` 规则或按需调整 `approvalMode`。

#### 后端 HTTP API（配置与运行时管理）

除编辑 `config.toml` 外，`astrcode-server` 与 `astrcode-channels` 暴露了一组同构 HTTP API 供前端或管理界面调用：

- **统一扩展配置管理（`astrcode-server`）**
  - `GET /api/extensions/{extension_id}/config`（如 `GET /api/extensions/astrcode-channels/config`）：获取指定扩展的脱敏配置视图（不返回明文 `botToken`、`accessToken`、`clientSecret`，仅返回 `has*` 标志与 `*Env` 字段；同样适用于 `astrcode-coding`、`astrcode.memory`、`astrcode-web-tools`）。
  - `POST /api/extensions/{extension_id}/config`（如 `POST /api/extensions/astrcode-channels/config`）：支持部分更新顶层 `enabled` 与子段配置（如 `telegram` / `qq` / `qqOfficial`）；空字符串或未提交的密钥保持原值，传入 `clearBotToken` / `clearAccessToken` / `clearClientSecret: true` 可清除内联密钥；提交前自动通过 `validate_config` 校验并热重载扩展。
- **扩展运行态与操作（`astrcode-channels`，`AuthenticatedHttp` 命名空间 `/api/extensions/astrcode-channels/*`）**
  - `GET /api/extensions/astrcode-channels/status`：返回各通道实时状态（`disabled` / `starting` / `listening` / `polling` / `connected` / `reconnecting` / `error`）、入站/出站/拒绝计数、`lastError`、QQ OneBot 活跃连接数与 `connectedSelfIds`、QQ 官机 Webhook 地址与 `botId` 等。
  - `GET /api/extensions/astrcode-channels/sessions`：列出持久化在 `channel-sessions.json` 中的 UMO → `sessionId` 映射（含解析出的 `platform`、`instanceId`、`chatKind`、`chatId`）。
  - `POST /api/extensions/astrcode-channels/sessions/unbind`：解除指定 `(accountScope, umo)` 的会话绑定（可选 `disposeSession: true` 同步回收对应根会话）。
  - `GET /api/extensions/astrcode-channels/rejected` / `DELETE /api/extensions/astrcode-channels/rejected`：查看或清空最近 50 条未授权来源记录（按 UMO 去重计数，包含 `senderId`、`chatId` 与脱敏消息预览，便于一键加入白名单）。
  - `POST /api/extensions/astrcode-channels/test`：按 `"telegram"` / `"qq"` / `"qqOfficial"` 探测凭据与连通性（支持传入未保存的表单草稿字段覆盖测试；返回 `{ ok, channel, message, details }`，错误日志已过滤密钥）。

### 8.5 `astrcode-lsp`

通过 `[extensions.astrcode-lsp.servers.<lang>]` 覆盖内置语言服务器（默认内置 `rust`、`typescript`、`javascript`、`python`、`go`、`cpp`）或新增自定义语言服务器：

```toml
[extensions.astrcode-lsp.servers.rust]
command = "rust-analyzer"
args = []
extensions = ["rs"]
```

| 字段 | 必填 | 说明 |
|------|------|------|
| `command` | 是 | 非空可执行文件名或路径 |
| `args` | 否（默认 `[]`） | 启动参数数组 |
| `extensions` | 否（默认 `[]`） | 关联的文件扩展名（不含点号） |

### 8.6 `astrcode-sandbox`

`astrcode-sandbox` 为纯 SDK 内置容器沙箱扩展，**默认关闭**，需在 `[runtime.extensionStates]` 中启用 `"astrcode-sandbox" = true`。采用工具级双世界分流（不改动宿主机 `read`/`write`/`shell`）：

- **模型工具（`strict: true`）**：`sandbox_exec`、`sandbox_python`、`sandbox_files`（`read` / `write` / `list`），在会话绑定的隔离容器内运行并在会话退出/删除时自动清理；
- **斜杠命令**：`/sandbox [status]`、`/sandbox mode <read_only|workspace_write|full_access>`、`/sandbox network <disabled|unrestricted>`、`/sandbox escalation <never|on_failure|on_request>`、`/sandbox reset`、`/sandbox container status|destroy`；
- **可复用生态服务**：`sandbox.status@1`、`sandbox.session.bind@1`、`sandbox.container.ensure@1`、`sandbox.container.exec@1`、`sandbox.container.files@1`、`sandbox.container.destroy@1`；
- **Workbench 面板与配置 API**：启用后在侧边栏提供「沙箱与权限」全页交互式 Webview（取代旧版设置→权限页），统一管理一键安全预设、全局 `[sandbox]` + `runtime.approvalMode` 持久化（`POST /api/extensions/astrcode-sandbox/global-config`）、当前会话实时覆写（`POST /api/extensions/astrcode-sandbox/session-policy`）、容器后端连通性检测（`GET /api/extensions/astrcode-sandbox/health`）及活跃容器清理（`POST /api/extensions/astrcode-sandbox/containers/destroy`）；容器扩展配置通过标准插件配置接口 `GET`/`POST /api/extensions/astrcode-sandbox/config` 管理（`shipyard.token` 自动脱敏，传 `clearToken = true` 可清除内联密钥）。

```toml
[runtime.extensionStates]
"astrcode-sandbox" = true

[extensions.astrcode-sandbox]
backend = "docker" # "none" | "docker" | "shipyard"

[extensions.astrcode-sandbox.docker]
binary = "docker"
image = "python:3.12-slim"
memoryMb = 512
cpuCount = 1.0
pidsLimit = 256
networkDisabled = true
mountWorkspace = false
containerWorkdir = "/workspace"
ttlSecs = 1800
timeoutSecs = 60

[extensions.astrcode-sandbox.shipyard]
baseUrl = "http://127.0.0.1:8123"
tokenEnv = "SHIPYARD_TOKEN"
bayProfile = "python-default"
ttlSecs = 1800
timeoutSecs = 60
```

| 字段 | 默认 | 说明 |
|------|------|------|
| `backend` | `"none"` | 容器后端：`"none"`（仅启用 `/sandbox` 与宿主机 OS 沙箱控制面，不启动容器）、`"docker"`（本地 Docker/Podman CLI）、`"shipyard"`（远程 AstrBot Shipyard Bay HTTP API） |
| `docker.binary` / `docker.image` | `"docker"` / `"python:3.12-slim"` | 容器 CLI 路径与镜像名（启动时默认附加 `--cap-drop=ALL`、`--security-opt=no-new-privileges`、`--init`） |
| `docker.memoryMb` / `docker.cpuCount` / `docker.pidsLimit` | `512` / `1.0` / `256` | 容器资源硬限（内存 64–65536 MiB、CPU 0.1–64.0、PID 16–8192） |
| `docker.networkDisabled` | `true` | 是否附加 `--network=none` 禁用容器出站网络 |
| `docker.mountWorkspace` | `false` | 是否把宿主机工作区 bind-mount 进 `containerWorkdir`（默认隔离不挂载） |
| `docker.containerWorkdir` | `"/workspace"` | 容器内默认工作目录（规范化 POSIX 绝对路径，禁止 `..`） |
| `docker.ttlSecs` / `docker.timeoutSecs` | `1800` / `60` | 容器空闲回收 TTL（30–86400 秒，后台每 60 秒自动巡检回收）与单次命令超时（1–600 秒） |
| `shipyard.baseUrl` | 省略 | Shipyard Bay 服务 HTTP/HTTPS 根地址（`backend = "shipyard"` 时必填） |
| `shipyard.token` / `shipyard.tokenEnv` | 省略 | Bearer 鉴权密钥或环境变量名（`config_view` 自动脱敏，推荐使用 `tokenEnv`） |
| `shipyard.bayProfile` | `"python-default"` | 创建 Bay 时请求的运行时 profile |
| `shipyard.ttlSecs` / `shipyard.timeoutSecs` | `1800` / `60` | Bay 空闲 TTL（30–86400 秒）与单次命令超时（1–600 秒） |

### 8.7 `astrcode-future-tasks` 与其他无配置内置扩展

`astrcode-future-tasks`（数据保存在 `~/.astrcode/extension_data/astrcode-future-tasks/future_tasks.db`）以及 `astrcode-agent-tools`、`astrcode-mcp`、`astrcode-skill`、`astrcode-todo-tool`、`astrcode-mode`、`astrcode-goal` 不接受 `[extensions.<id>]` 下的配置字段，写入任何非空字段都会在配置校验期被拒绝。

### 8.8 MCP（**不在** `extensions` 内）

MCP 服务器仅通过 `mcp.json` 配置，由 `astrcode-mcp` 扩展加载。全局配置 `~/.astrcode/mcp.json` 默认启用；项目级配置 `<workspace>/.astrcode/mcp.json` 默认关闭，需显式设置环境变量 `ASTRCODE_ENABLE_PROJECT_MCP=1` 后才会加载。

**Stdio：**

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/allowed/path"],
      "env": {},
      "cwd": "."
    }
  }
}
```

**HTTP：**

```json
{
  "mcpServers": {
    "remote": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer TOKEN" }
    }
  }
}
```

`type` 省略时视为 `stdio`。项目级 `cwd` 必须在 workspace 内，否则该 server 被跳过并写入诊断信息。

### 8.9 远程 S5R 扩展（`remoteExtensions`）

在**全局** `~/.astrcode/config.toml` 的 `[remoteExtensions.<extension_id>]` 下声明通过 WebSocket 接入的远程 S5R 3.0 扩展（不接受项目级 `<workspace>/.astrcode/config.toml` 覆盖，避免不可信仓库静默注入远程服务）：

```toml
[remoteExtensions."my-remote-ext"]
url = "wss://plugin.example.com/s5r"
bearerToken = "env:MY_REMOTE_EXT_TOKEN"
connectTimeoutSecs = 10
allowInsecureWs = false

[remoteExtensions."my-remote-ext".headers]
X-Tenant = "team-a"

# 启停复用 runtime.extensionStates（缺省为 true）
[runtime.extensionStates]
"my-remote-ext" = true

# 扩展自身业务配置继续复用 extensions.<id>，通过 S5R Activate.config 下发
[extensions."my-remote-ext"]
mode = "strict"
```

| 字段 | 必填 | 默认 | 说明 |
|------|------|------|------|
| `url` | 是 | — | `ws://` 或 `wss://` 端点地址，禁止内嵌 `user:pass@` userinfo；非 loopback 主机默认必须使用 `wss://` |
| `bearerToken` | 否 | 未设置 | Bearer 鉴权令牌，支持 `env:VAR_NAME` 引用环境变量；不能与 `headers.Authorization` 同时设置 |
| `connectTimeoutSecs` | 否 | `10` | WebSocket 握手超时时间（秒），范围 `1..=120` |
| `allowInsecureWs` | 否 | `false` | 显式设为 `true` 后才允许向非 loopback（非 `localhost` / `127.0.0.1` / `::1`）地址发起明文 `ws://` 连接 |
| `headers` | 否 | `{}` | 附加到握手请求的自定义 HTTP 头，值支持 `env:VAR_NAME`；禁止覆盖 `Host`、`Upgrade`、`Connection`、`Sec-WebSocket-*` |

> 说明：`bearerToken` 与 `headers` 中的 `env:VAR_NAME` 延迟到加载**已启用**扩展时解析；已禁用的远程扩展不会发起网络连接，也不会因缺少环境变量阻塞其他配置加载。远程连接断开或保活超时后，扩展会标记为 `Failed`，执行扩展重载即可重新建连。

---

## 9. 项目级覆盖（`ConfigOverlay`）

`<workspace>/.astrcode/config.toml` **只需包含要改的字段**：

```toml
activeProfile = "openai"
activeModel = "gpt-4.1"

[runtime]
llmMaxRetries = 5

[runtime.extensionStates]
"astrcode.memory" = true

[extensions.astrcode-web-tools.search]
provider = "brave"
braveApiKeyEnv = "BRAVE_API_KEY"
```

| 覆盖字段 | 合并方式 |
|----------|----------|
| `activeProfile` / `activeModel` | 替换 |
| `profiles` | **整体替换**列表（非按 name 合并） |
| `runtime` | **按字段**合并；`extensionStates` 同 key 覆盖 |
| `permissions` | **整体替换** |
| `sandbox` | **按字段**合并（未指定的字段继承全局 `[sandbox]`） |
| `extensions` | 同扩展 id：双方均为 object 时**递归合并**配置字段；类型冲突时以覆盖层为准；异 id 保留 |

---

## 10. 解析与校验

- `Config::effective_from()`：当 `activeProfile` 与 `activeModel` 均为空时解析为 `LlmSettings::unconfigured()`（服务正常启动，待用户在 UI 或配置文件中配置模型）；否则要求对应的 profile/model 存在且在 `authScheme != "none"` 时可解析 API key。
- 配置文件含未知字段 → **加载失败**（不会覆盖你的文件）；修正字段名或删除废弃键后重试。`load()` 仅在 `config.toml` 不存在时生成空骨架，不会主动改写已有 `config.toml`（成功解析后会写入 `~/.astrcode/.last-known-good.toml`）。
- 解析失败时服务尝试回退到 `.last-known-good.toml`；仍失败则回退到未配置模型状态（`LlmSettings::unconfigured()`，HTTP/UI 仍可用，修复配置后热重载即可对话）。

实现入口：[`effective.rs`](../crates/astrcode-core/src/config/effective.rs)、[`resolve.rs`](../crates/astrcode-core/src/config/resolve.rs)、运行时引导 [`bootstrap.rs`](../crates/astrcode-runtime/src/bootstrap.rs) 与 [`config_resolve.rs`](../crates/astrcode-runtime/src/bootstrap/config_resolve.rs)。

---

## 11. 相关文档

- [扩展系统](extension-system.md)
- [s5r 协议](s5r-protocol.md)（磁盘扩展）
- [扩展作者指南](extension-author-guide.md)
