# 配置指南

> 以当前代码为准（`astrcode-core::config`、`astrcode-storage::config_store`、`astrcode-server` 启动流程）。

AstrCode 使用 **TOML 配置文件 + 环境变量** 管理 LLM、运行时行为、权限与内置扩展参数。所有用户可见字段使用 **camelCase**；未知字段会导致反序列化失败（`deny_unknown_fields`），拼写错误时错误信息会提示可能的 camelCase 写法。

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

以下为接近**内置默认值**的示例（首次运行若不存在 `config.toml` 会自动生成类似内容）：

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
| `activeSmallProfile` | string? | 小模型 profile；与 `activeSmallModel` **同时**设置才生效 |
| `activeSmallModel` | string? | 小模型 id（memory 提取、部分扩展宿主能力） |
| `runtime` | object | 超时、compact、Agent、审批模式、扩展开关，见 §4 |
| `permissions` | object | Tool Gate DSL，见 §5 |
| `profiles` | array | LLM 提供者列表，见 §6 |
| `extensions` | object | 扩展 id → 扩展自定义配置，见 §8 |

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
| `extensionStates` | `{}` | 扩展启停，见 §7 |

---

## 5. `permissions`（Tool Gate）

```toml
[permissions]
deny = [{ tool = "shell", pattern = "rm -rf *" }]
ask = [{ tool = "write", path = "/etc/**" }]
allow = [{ tool = "read" }]
```

| 字段 | 说明 |
|------|------|
| `deny` / `ask` / `allow` | 规则数组，按链优先级评估（实现见 `astrcode-core::permission`） |
| 规则.`tool` | 工具名 |
| 规则.`pattern` | 可选，匹配工具输入 |
| 规则.`path` | 可选，路径相关工具 |

未匹配任何 allow 且非显式 allow 时 **fail-closed**（拒绝）。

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
| `capabilities` | 可选：`supportsPromptCacheKey`、`promptCacheRetention`（`inMemory` / `24h`）、`supportsStreamUsage`、`supportsStrictToolUse` |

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
`read`、`read_tool_result`、`write`、`edit`、`patch`、`glob`、`grep`、`shell`、`shell_poll` 优先保留 strict。
九个 Coding Schema 按稳定顺序参与 Anthropic strict-tool 预算；若与其他 bundled Extension 的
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

按 profile 名的环境变量回退：`openai` → `OPENAI_API_KEY`，`deepseek` → `DEEPSEEK_API_KEY`，`anthropic` → `ANTHROPIC_API_KEY`。

### 6.4 小模型

同时设置 `activeSmallProfile` 与 `activeSmallModel` 时，扩展宿主能力（如 `small_model`）使用独立 provider；否则与主模型相同。

---

## 7. 扩展启停（`runtime.extensionStates`）

| 扩展 ID | 默认 | 说明 |
|---------|------|------|
| `astrcode-coding` | 启用 | workspace 与受监管 shell 工具 |
| `astrcode-agent-tools` | 启用 | 子 Agent 工具 |
| `astrcode-mcp` | 启用 | MCP 客户端 |
| `astrcode-skill` | 启用 | Skill 斜杠命令 |
| `astrcode-session-commands` | 启用 | `/compact`、`/model` 会话斜杠命令 |
| `astrcode-todo-tool` | 启用 | Todo 工具 |
| `astrcode-mode` | 启用 | Code / Plan 模式 |
| `astrcode-ask-user` | 启用 | `askUser` 结构化提问交互 |
| `astrcode-goal` | 启用 | session goal 与自动续跑 |
| `astrcode-web-tools` | 启用 | `web-search` / `fetch-url` |
| `astrcode.memory` | **关闭** | 项目记忆 |
| `astrcode-channels` | **关闭** | Telegram、QQ (OneBot v11) 与 QQ 官方机器人通道 |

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
| `maxContexts` | `10` | 每作用域索引记录上限 |
| `autoExtract` | `true` | Session 启动时自动提取 |
| `autoExtractAfterSave` | `true` | `memory_save` 后后台同步变更 session |
| `maxChangedSessions` | `5` | 单次 pipeline 最多处理 session 数 |
| `minConversationChars` | `200` | 短于此次数的会话跳过提取 |
| `maxContextAgeDays` | `90` | `contexts/` 文件保留天数 |
| `injectProjectMemoriesPerTurn` | `true` | turn 末排名，下轮首包注入 |
| `maxInjectedProjectMemories` | `5` | 每轮最多注入条数 |
| `minProjectMemoryScore` | `0.35` | 注入最低相关分（0–1） |
| `maxInjectedMemoryChars` | `1500` | 注入块总字符上限 |
| `minRecallQueryChars` | `12` | 过短 exchange 跳过 turn 末召回 |

**数据目录**（与 config 分离）：

- 用户偏好：`~/.astrcode/extension_data/astrcode.memory/`（`user_pref` 类别）
- 项目记忆：`~/.astrcode/extension_data/astrcode.memory/projects/<project_key>/`

> Breaking change：旧目录 `~/.astrcode/memory/` 和
> `~/.astrcode/projects/<project_key>/extension_data/astrcode.memory/` 不再读取，也不会自动
> 迁移。如需保留旧数据，升级前手动复制到上述新目录。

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
- `/sid`：查看当前聊天 UMO（`platform:instance:direct|group:chatId`）、`chatId`、`senderId` 与绑定的 `sessionId`（未授权聊天被拒绝时日志也会输出 UMO，便于配置白名单）
- `/new`（或 `/reset`）：回收当前绑定会话并开启新会话
- `/status`：查看当前绑定会话的生命周期、执行阶段、排队数与消息数
- `/fork`：分叉当前会话并在新分支上继续对话

> **无头通道审批提示**：AstrCode HTTP `server` 模式下 `runtime.approvalMode` 默认为 `"manual"`；当前通道扩展尚未桥接交互式工具审批弹窗，在通道中使用写入/Shell 等工具建议配合 `permissions.allow` 规则或按需调整 `approvalMode`。

#### HTTP server 远程监听与鉴权

`astrcode server` 和独立 `astrcode-http-server` 默认监听 `127.0.0.1:3847`。本地 loopback 开发（包括 Tauri sidecar）可以不设置 token，保持现有调用方式。

监听非 loopback 地址（例如 `--addr 0.0.0.0:3847` 或设置 `ASTRCODE_HTTP_ADDR=0.0.0.0:3847`）时，必须在启动进程前设置非空的 `ASTRCODE_HTTP_TOKEN`；缺失或格式无效时服务会在初始化和 bind 之前失败关闭。服务只从环境变量读取 secret，不支持把 token 写进 CLI 参数、`config.toml` 或 `run.json`。示例：

```bash
export ASTRCODE_HTTP_TOKEN="$(openssl rand -hex 32)"
cargo run -- server --addr 0.0.0.0:3847
```

设置 token 后，管理 API（`/api/*` 的已注册管理路由）及 `/api/extensions/<id>/*` authenticated 扩展路由均要求 `Authorization: Bearer <token>`。未提供或校验失败会返回 `401 Unauthorized`。扩展的 `AuthenticatedHttp` capability/`TransportFeature::AuthenticatedHttp` 是扩展能力接入门控；实际请求仍由 HTTP server 校验 Bearer token。

扩展 `.public()` 路由由独立的 public HTTP ingress 分发，不要求此 token，即使监听远程地址也一样。不要将敏感操作注册为 public 路由。CORS 只约束浏览器跨域访问，不能替代认证或防止非浏览器客户端访问。

#### 后端 HTTP API（配置与运行时管理）

除编辑 `config.toml` 外，`astrcode-server` 与 `astrcode-channels` 暴露了一组同构 HTTP API 供前端或管理界面调用：

- **配置管理（`astrcode-server`）**
  - `GET /api/config`：响应新增 `channels` 字段（`ChannelsConfigViewDto`），返回扩展开关及各通道脱敏视图（不包含明文 `botToken`、`accessToken`、`clientSecret`，仅返回 `hasBotToken` / `hasAccessToken` / `hasClientSecret` 等状态标志与 `*Env` 字段）。
  - `GET /api/config/channels`：单独获取当前 `channels` 脱敏配置视图。
  - `POST /api/config/channels`：支持部分更新顶层 `enabled`（对应 `runtime.extensionStates["astrcode-channels"]`）与任意单个或多个子通道（`telegram` / `qq` / `qqOfficial`）；空字符串或未提交的密钥保持原值，传入 `clearBotToken` / `clearAccessToken` / `clearClientSecret: true` 可清除内联密钥；提交前自动通过 `validate_config` 校验并热重载扩展。
- **扩展运行态与操作（`astrcode-channels`，`AuthenticatedHttp` 命名空间 `/api/extensions/astrcode-channels/*`）**
  - `GET /api/extensions/astrcode-channels/status`：返回各通道实时状态（`disabled` / `starting` / `listening` / `polling` / `connected` / `reconnecting` / `error`）、入站/出站/拒绝计数、`lastError`、QQ OneBot 活跃连接数与 `connectedSelfIds`、QQ 官机 Webhook 地址与 `botId` 等。
  - `GET /api/extensions/astrcode-channels/sessions`：列出持久化在 `channel-sessions.json` 中的 UMO → `sessionId` 映射（含解析出的 `platform`、`instanceId`、`chatKind`、`chatId`）。
  - `POST /api/extensions/astrcode-channels/sessions/unbind`：解除指定 `(accountScope, umo)` 的会话绑定（可选 `disposeSession: true` 同步回收对应根会话）。
  - `GET /api/extensions/astrcode-channels/rejected` / `DELETE /api/extensions/astrcode-channels/rejected`：查看或清空最近 50 条未授权来源记录（按 UMO 去重计数，包含 `senderId`、`chatId` 与脱敏消息预览，便于一键加入白名单）。
  - `POST /api/extensions/astrcode-channels/test`：按 `"telegram"` / `"qq"` / `"qqOfficial"` 探测凭据与连通性（支持传入未保存的表单草稿字段覆盖测试；返回 `{ ok, channel, message, details }`，错误日志已过滤密钥）。

### 8.5 MCP（**不在** `extensions` 内）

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
| `activeProfile` / `activeModel` / `activeSmall*` | 替换 |
| `profiles` | **整体替换**列表（非按 name 合并） |
| `runtime` | **按字段**合并；`extensionStates` 同 key 覆盖 |
| `permissions` | **整体替换** |
| `extensions` | 同扩展 id：双方均为 object 时**递归合并**配置字段；类型冲突时以覆盖层为准；异 id 保留 |

---

## 10. 解析与校验

- `Config::effective_from()` 要求 `activeProfile` / `activeModel` 存在且可解析 API key。
- 配置文件含未知字段 → **加载失败**（不自动覆盖你的文件）；修正字段名或删除废弃键后重试。成功加载时可能回写 `config.toml` 以补齐新版本字段（不删除已有自定义段）。
- 解析失败时服务尝试 `.last-known-good.toml`；仍失败则使用 dummy LLM（HTTP 仍可用，但无法对话直至修复配置）。

实现入口：[`effective.rs`](../crates/astrcode-core/src/config/effective.rs)、启动 [`bootstrap/mod.rs`](../crates/astrcode-server/src/bootstrap/mod.rs)。

---

## 11. 相关文档

- [扩展系统](extension-system.md)
- [s5r 协议](s5r-protocol.md)（磁盘扩展）
- [扩展作者指南](extension-author-guide.md)
