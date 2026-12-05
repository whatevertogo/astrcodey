# Personal Agent 多用户可复用记忆基础设施设计

> 状态：设计草案（Architecture RFC）  
> 目标模块：`crates/astrcode-extension-memory`（演进为多用户、可复用的记忆基础设施 Provider + 默认个人/项目记忆扩展）  
> 读者：项目维护者（架构评审与产品对齐）& AI Agent（后续分阶段落地实现的唯一设计参考）

---

## 1. 背景与定位演进

当前的 `astrcode-extension-memory` 是一套面向 Coding Agent 的极简 Markdown 记忆插件（`user_pref` + `projects/<working_dir>`）。随着 `astrcode` 通过 `astrcode-extension-channels` 接入 QQ、QQ Official、Telegram 等个人消息通道（已引入 UMO 概念），记忆系统需要从**“单项目小规模代码备忘录”**进化为**“面向 Personal Agent 的多用户、可复用长期记忆基础设施”**。

### 1.1 现有实现的 5 个结构性瓶颈

对照现有代码，旧架构无法直接支撑 Personal Agent 场景：

1. **渠道会话被完全过滤，长会话无法沉淀**：
   - `astrcode-extension-channels` 创建的根会话均带有 `source_extension: Some("astrcode.channels")`（见 `crates/astrcode-extensions/src/host_router/session/root.rs`）。
   - 现有 `crates/astrcode-extension-memory/src/pipeline.rs` 硬过滤了 `s.source_extension.is_some()` 并跳过 `current_session_id`，且仅在 `SessionStart` / `memory_save` 后触发。IM 场景中单个会话往往持续数周，后台提取永远不会运行。
2. **作用域模型无法表达多用户与群聊隔离**：
   - 现有 `crates/astrcode-extension-memory/src/scope.rs` 只有全局 `user_pref` 和按 `working_dir` 划分的 `project`，无法隔离私聊、群聊、不同联系人与不同业务插件。
3. **中文检索弱、短实体误匹配、过度个性化误注入（Over-Personalization）**：
   - `crates/astrcode-extension-memory/src/index.rs` 依赖 `split_whitespace()` 与 `w.len() > 2`，中文几乎失效且丢失 `ai`/`ts`/`go`/`db` 等短技术词；
   - 实体匹配使用无词边界的 `query_lower.contains(entity)`，短实体（如 `io`/`ci`/`rs`）会被子串误触发；
   - 缺少 IDF、停用词、背景显著性校验与会话冷却，且在 `TurnEnd` 用上一轮对话预计算、下一轮注入，换话题即错位误注入，连续轮次会重复注入相同内容。
4. **多文件双写漂移 & 覆写脆弱**：
   - 记忆分散在 `MEMORY.md`、`memory_index.json`、`entities_index.json`、`contexts/*.md`，无事务保证（如 `trim_to_max` 只删索引不删 `MEMORY.md` 和实体引用）；每次查询都现读磁盘 JSON；更新靠脆弱的 `replaces` 子串匹配。
5. **黑盒运维与不可复用**：
   - 现有 WebUI（`crates/astrcode-extension-memory/ui/app.js`）只有配置开关表单，无法查看/编辑记忆、回滚画像或调试召回；
   - 跨插件仅暴露了只读的 `memory.entries.list@1`，后续编写群聊记忆、陪伴记忆等插件时无法复用底座能力。

### 1.2 核心设计目标

| 维度 | 目标 |
| :--- | :--- |
| **可复用基础设施** | `astrcode.memory` 通过 `docs/architecture/extension-services.md` 定义的 Plugin Services（`memory.*@1`）对外提供多租户记忆底座；上层插件（群聊记忆、私聊陪伴、领域知识、Python/Rust worker）无需重复造轮子 |
| **多用户强隔离** | 以 `namespace` + `subject_id` / `actor_id` 实现个人、多联系人、群聊、代码项目与第三方插件的硬隔离，防止群聊/他人消息污染主人私有画像 |
| **端侧单进程高性能** | 零外部数据库服务；单文件 SQLite（`rusqlite` bundled）作唯一权威真相源，活跃视图加载进内存实现百微秒级检索，彻底解决“滞后一轮召回” |
| **全对象完整覆盖** | 统一承载并清晰分层：`Soul`（人设/关系）、`Profile`（结构化画像 + 安全域红线 + 快照回滚）、`Semantic`（槽位事实）、`Episodic`（时间线 + 原文指针）、`Reflective`（行为教训）、`Memo`（跨会话约定） |
| **双路线 Embedding** | 同时支持 **外部/本地 Embedding API** 与 **纯 Rust 本地静态量化模型（`potion-multilingual-128M`）**，按 `model_id` 隔离向量，无向量时无缝降级为 `BM25 + u32 CJK Bigram + 轻量双时态图谱` |
| **可控成本与可观测** | 后台巩固默认复用当前会话模型、推荐指定轻量辅助模型（WebUI 可选）；提供记忆管理、画像对比回滚、原文追溯与召回调试台 |

---

## 2. 总体架构：三层分离与双角色定位

设计上严格遵守仓内插件边界（内置扩展仅依赖 `astrcode-extension-sdk` 与外部 crate，跨扩展通过版本化 Plugin Services 协作，不互相依赖实现 crate）：

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│  上层场景消费者（通过 Plugin Services 复用，不重复造存储/索引/召回）               │
│  ┌─────────────────────┐  ┌─────────────────────┐  ┌──────────────────────┐  │
│  │ astrcode.memory     │  │ 未来：群聊记忆插件    │  │ 未来：个人陪伴/日程/  │  │
│  │ 内置默认场景策略     │  │ (group:<umo>)       │  │ Python 自定义插件     │  │
│  │ (Owner + Project)   │  │ 按发言人归属与防注入 │  │ (person:* / custom:*)│  │
│  └──────────┬──────────┘  └──────────┬──────────┘  └──────────┬───────────┘  │
└─────────────┼────────────────────────┼────────────────────────┼──────────────┘
              │                        │ host.services().invoke("memory.*@1")
              ▼                        ▼                        ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│  跨插件服务网关（Plugin Services: memory.*@1） + 命名空间访问控制              │
│  · 身份只认 ServiceContext（绝不信任业务 JSON 中的 caller）                    │
│  · 读写授权分离：默认独占 custom:<ext_id>:*，共享域需显式授权                  │
└──────────────────────────────────────┬───────────────────────────────────────┘
                                       ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│                   astrcode.memory 通用多租户记忆内核引擎                       │
│                                                                              │
│  ┌─────────────────────────────┐      ┌────────────────────────────────────┐ │
│  │ 单文件 SQLite 权威存储       │◄────►│ 进程内多视图索引（按 namespace 懒加载）│ │
│  │ · memories (三形态+生命周期) │ 写穿 │ · BM25 倒排（代码标识符 + 中英停用词） │ │
│  │ · memory_vectors (按model隔离)│ 事务 │ · 紧凑 u32 中文双字倒排（零堆分配）   │ │
│  │ · graph_nodes / graph_edges │      │ · 连续内存向量空间（按 model_id）    │ │
│  │ · soul_docs / profile_snaps │      │ · 双时态轻量图谱邻接表 + Hub 名单    │ │
│  │ · memos / cursors / trash   │      │ · 按人串联的 Episodic 时间线索引     │ │
│  └──────────────┬──────────────┘      └───────────┬──────────────┬─────────┘ │
│                 │                                 │              │           │
│  ┌──────────────▼──────────────┐  ┌───────────────▼────┐  ┌──────▼─────────┐ │
│  │ 巩固与生命周期通道            │  │ 常驻上下文编译器    │  │ 双模式召回引擎  │ │
│  │ · 增量游标 / PreCompact 触发 │  │ · Soul > 安全红线 > │  │ · 自动注入：当轮│ │
│  │ · 辅助轻量模型路由（可配）    │  │   Profile > Memo > │  │   实时 + 6道门控│ │
│  │ · 软偏好状态机 + 同轮拒存    │  │   可查询目录        │  │ · 显式搜索：四路│ │
│  │ · 衰减/强化 + 快照回滚       │  │ · 指纹冻结保KV Cache│  │   RRF + 原文回溯│ │
│  └─────────────────────────────┘  └────────────────────┘  └────────────────┘ │
│                                                                              │
│  ┌────────────────────────────────────────────────────────────────────────┐  │
│  │ 可插拔 Embedding 引擎：API (OpenAI兼容/Ollama) │ 本地 potion-i8 │ 无向量降级│  │
│  └────────────────────────────────────────────────────────────────────────┘  │
└──────────────────────────────────────┬───────────────────────────────────────┘
                                       │ 自托管 HTTP API (astrcode.api)
                                       ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│  Workbench 记忆控制台（记忆/画像/Soul/Memo 管理 · 快照回滚 · 模型配置 · 召回调试台）│
└──────────────────────────────────────────────────────────────────────────────┘
```

### 为什么把“内核”和“场景策略”分开？

- **对人好理解**：写一个“群聊记忆插件”时，你只需要决定“群聊里什么时候记、怎么分发言人、怎么拼进群聊 Prompt”，而**不需要**再写一遍 SQLite 表、中文分词、向量缓存、图谱 PPR、防误注入门控、回收站和 WebUI 管理页。
- **对架构好维护**：所有记忆数据落在同一个受控引擎中，用户在 Workbench 控制台一个地方就能统一审阅、删除、导出、调试自己所有场景的记忆。

---

## 3. 核心领域模型

### 3.1 多用户与多作用域模型（Namespace & Identity）

所有记忆、画像、Soul、Memo、图谱边与增量游标都严格归属于一个 `namespace`：

| Namespace 格式 | 语义 | 典型写入方 | 隔离与安全边界 |
| :--- | :--- | :--- | :--- |
| `owner` | 主人跨端全局私域（CLI / 桌面 / 私聊共享） | `astrcode.memory`、授权个人插件 | 最高信任度；**严禁群聊自动写入** |
| `person:<person_id>` | 多用户场景下某个独立联系人的私聊域 | 私聊/多用户记忆插件 | 彼此完全隔离；不同用户互不可见 |
| `group:<origin_key>` | 某个群聊/频道的公共记忆域（如 UMO 哈希/规范键） | 群聊记忆插件 | 每条记录附带 `actor_id`（发言人）；召回强制包裹 `UNTRUSTED DATA` |
| `project:<project_key>` | 代码工作区级工程上下文与架构决策 | `astrcode.memory` | 按 `working_dir` 关联；在写代码时与 `owner` 叠加召回 |
| `custom:<ext_id>:<name>` | 第三方插件私有记忆空间（如 NPC、项目看板） | 对应 `<ext_id>` | 默认仅创建插件自身可读写，零冲突 |

**单次会话如何同时读取多个 Namespace（Read Overlay）？**

一次对话通常有一个**主写入域**和若干**只读叠加域**，例如：
- 在本地代码仓库写代码：读写 `owner`（个人偏好/红线）+ 读写 `project:<key>`（工程决策）；
- 主人在 QQ 私聊：读写 `owner`；
- 某群聊：只读写 `group:<umo>`（不读取 `owner` 私有敏感信息，避免在群里泄露主人隐私！）。

**多用户图谱实体命名空间规则（避坑不变式）**：
- 节点主键仅在“指代当前域主体/说话人本人（如 `我`、`主人`、等于当前 `subject_id`）”时绑定 `subject_id`；
- 所有**第三方人物**（如“朋友周明远”“同事小李”）和通用实体（地点、宠物、项目、技术栈）在同 `namespace` 内共享实体键，避免出现“记录 A 把周明远绑在 owner 下、记录 B 当成普通实体，导致两跳图谱断裂”的 bug。

### 3.2 六类一等记忆对象

把不同生命周期、不同信任级别的对象显式拆开，避免全堆成一锅纯文本：

| 对象类型 | 定位 | 典型例子 | 注入方式 | 更新与失效机制 |
| :--- | :--- | :--- | :--- | :--- |
| **`Soul`** | 助理人格、称呼与边界设定 | 名字、对用户的称呼、语气风格、回复原则 | `PromptBuild` 首位（session 冻结） | 仅显式工具或 WebUI 修改；禁止闲聊自动覆盖 |
| **`Profile`** | 结构化深度用户画像 | 身份背景、安全红线（过敏/禁忌）、稳定偏好、核心关系 | `PromptBuild` 核心区（预算配额 + 冻结） | 由 `Semantic` 聚合 + 定期深度整理；带**证据链**与**快照回滚** |
| **`Semantic`** | 带规范槽位键的长期事实 | `health.allergy.peanut`、`pref.coffee`、`coding.test_cmd` | 常驻编译来源 + 自动/显式召回 | 同 `(namespace, subject_id, memory_key)` **同事务覆写**，旧值标 `invalid_at` |
| **`Episodic`** | 带时间/地点/人物锚点的经历 | “2026-11-20 和小王讨论架构迁移并决定用 SQLite” | 按需自动/显式召回（时间线串联） | 带 **Index-to-Raw 原文指针**；随时间衰减、被访问强化、低活冷归档 |
| **`Reflective`** | Agent 自我总结的行为教训 | “排查报错时主人希望先给根因再给改动方案” | 严格门控的自动召回 / 画像参考 | 长文本（>180 字）施加更高阈值与 5 倍冷却，防唠叨 |
| **`Memo`** | 跨会话约定、承诺与待办备忘 | “下周五前提醒确认服务器续费”“下次继续重构 router” | 临期/高优项进 `PromptBuild` 轻量区；全量可查 | 独立状态机：`open -> done / snoozed / archived` |

---

## 4. 存储与进程内多视图索引

### 4.1 为什么采用单文件 SQLite + 内存多视图索引

对于 Personal Agent 常见的几百到数千条活跃记忆，引入独立向量库（Qdrant/Chroma/LanceDB）或图数据库（Neo4j）会带来额外的子进程、跨平台打包、同步不一致和冷启动开销。仓库根 `Cargo.toml` 已经包含 `rusqlite`（`bundled`），完全可以在单进程内实现：
- **单文件权威存储**：`<extension_global_data_dir>/memory.db`（WAL 模式、`foreign_keys = ON`、`busy_timeout`），写入、槽位覆写、图谱边关闭、向量更新全部在**同一 SQLite 事务**内完成，彻底消灭多文件双写漂移。
- **进程内多视图索引**：按 `namespace` 懒加载活跃记录到内存（带可配 LRU 上限），写操作采用**事务提交后同步写穿更新内存视图**，查询全在内存中完成（桌面端百微秒级）。
- **零原文重复拷贝（Index-to-Raw）**：`Episodic` 和 `Profile` 证据链只存 `(source_session_id, source_seq_from, source_seq_to)`（对应 `SessionInspectSequencedMessage.updated_seq`），按需通过宿主 `SessionInspect` 回溯原话——既消除摘要幻觉，又根治数据库膨胀。
- **`MEMORY.md` 定位降级**：不再作为权威读写源，改为可选的**单向只读导出视图**（供用户浏览或备份）；首次启动检测到旧版 `MEMORY.md` + `memory_index.json` + `entities_index.json` 时自动执行一次性无损迁移并备份旧文件。

### 4.2 SQLite 核心 Schema（供实现直接参照）

```sql
-- 1. 元信息与迁移版本
CREATE TABLE schema_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- 2. 作用域注册表（多用户 / 群聊 / 项目 / 插件私有域）
CREATE TABLE namespaces (
    namespace        TEXT PRIMARY KEY,   -- e.g. 'owner', 'group:<umo>', 'project:<key>', 'custom:<ext>:<name>'
    kind             TEXT NOT NULL,      -- 'owner' | 'person' | 'group' | 'project' | 'custom'
    owner_extension  TEXT NOT NULL,      -- 创建/归属扩展 ID，默认 'astrcode.memory'
    display_name     TEXT NOT NULL DEFAULT '',
    trust_level      TEXT NOT NULL DEFAULT 'trusted', -- 'trusted' | 'untrusted' (群聊默认 untrusted)
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL
);

-- 3. 会话与作用域绑定表（渠道/上层插件把 session_id 映射到 namespace 与参与者）
CREATE TABLE session_bindings (
    session_id       TEXT PRIMARY KEY,
    namespace        TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    overlay_scopes   TEXT NOT NULL DEFAULT '[]', -- JSON array of extra read namespaces
    chat_kind        TEXT NOT NULL DEFAULT 'direct', -- 'direct' | 'group' | 'channel' | 'workspace'
    primary_subject  TEXT NOT NULL DEFAULT 'owner',
    bound_by         TEXT NOT NULL,      -- 绑定扩展 ID
    updated_at       TEXT NOT NULL
);

-- 4. 核心记忆主表（Semantic / Episodic / Reflective）
CREATE TABLE memories (
    id                TEXT PRIMARY KEY,  -- UUID v7/v4
    namespace         TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    kind              TEXT NOT NULL,     -- 'semantic' | 'episodic' | 'reflective'
    domain            TEXT NOT NULL DEFAULT 'general',
                                         -- 安全域: 'health' | 'constraint'
                                         -- 常规域: 'identity' | 'preference' | 'relationship' | 'project_ctx' | 'decision' | 'general'
    subject_id        TEXT NOT NULL DEFAULT 'owner', -- 这条记忆关于谁
    actor_id          TEXT,              -- 谁说的（群聊关键字段）
    memory_key        TEXT,              -- Semantic 槽位键，如 'health.allergy.peanut' / 'coding.test_cmd'
    content           TEXT NOT NULL,
    importance        INTEGER NOT NULL DEFAULT 5, -- 1..=10
    confidence        REAL NOT NULL DEFAULT 0.8,  -- 0.0..=1.0
    source            TEXT NOT NULL,     -- 'manual' | 'explicit_chat' | 'consolidated' | 'service'
    status            TEXT NOT NULL DEFAULT 'usable',
                                         -- 'pending' | 'usable' | 'paused' | 'rejected' | 'archived' | 'deleted'
    evidence_count    INTEGER NOT NULL DEFAULT 1,
    evidence_refs     TEXT NOT NULL DEFAULT '[]', -- JSON: [{"sessionId":"...","seqFrom":1,"seqTo":4,"date":"..."}]
    rejected_fingerprints TEXT NOT NULL DEFAULT '[]', -- 被否决证据摘要，防后台重跑复活
    valid_from        TEXT NOT NULL,     -- 事实生效时间 (RFC3339)
    invalid_at        TEXT,              -- 被覆写/遗忘时间，NULL 表示当前有效
    occurred_at       TEXT,              -- Episodic 事件实际发生时间
    recorded_at       TEXT NOT NULL,     -- 入库时间
    updated_at        TEXT NOT NULL,
    last_accessed_at  TEXT,              -- 仅用于衰减/强化，严禁进入 Prefix Cache 指纹
    access_count      INTEGER NOT NULL DEFAULT 0,
    half_life_days    REAL NOT NULL DEFAULT 30.0,
    source_session_id TEXT,              -- Index-to-Raw 主原文指针
    source_seq_from   INTEGER,
    source_seq_to     INTEGER
);

-- 同一 (namespace, subject_id, memory_key) 下同时最多只有一条活跃 Semantic 记录
CREATE UNIQUE INDEX idx_memories_active_slot
    ON memories(namespace, subject_id, memory_key)
    WHERE kind = 'semantic' AND memory_key IS NOT NULL AND invalid_at IS NULL AND status IN ('usable', 'paused');

CREATE INDEX idx_memories_ns_status ON memories(namespace, status, invalid_at);
CREATE INDEX idx_memories_ns_occurred ON memories(namespace, subject_id, occurred_at);

-- 5. 向量表（按 model_id 严格隔离，支持双路线切换与异步回填）
CREATE TABLE memory_vectors (
    memory_id   TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    model_id    TEXT NOT NULL,           -- e.g. 'local:potion-multilingual-128m-i8-v2' 或 'api:BAAI/bge-m3'
    dims        INTEGER NOT NULL,
    vector_blob BLOB NOT NULL,           -- little-endian f32 或归一化向量字节
    updated_at  TEXT NOT NULL,
    PRIMARY KEY (memory_id, model_id)
);

-- 6. 轻量双时态知识图谱
CREATE TABLE graph_nodes (
    id          TEXT PRIMARY KEY,        -- 规范哈希键（跨类型归一，第三方人物不绑 subject_id）
    namespace   TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    node_type   TEXT NOT NULL,           -- 'person' | 'pet' | 'place' | 'preference' | 'project' | 'code_symbol' | 'entity'
    name        TEXT NOT NULL,           -- 展示名
    norm_name   TEXT NOT NULL,           -- 归一化匹配名
    subject_id  TEXT,                    -- 仅说话人本人节点非空
    updated_at  TEXT NOT NULL
);

CREATE INDEX idx_graph_nodes_ns_norm ON graph_nodes(namespace, norm_name);

CREATE TABLE graph_edges (
    id               TEXT PRIMARY KEY,
    namespace        TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    source_node_id   TEXT NOT NULL REFERENCES graph_nodes(id) ON DELETE CASCADE,
    target_node_id   TEXT NOT NULL REFERENCES graph_nodes(id) ON DELETE CASCADE,
    relation         TEXT NOT NULL,      -- 'likes_food' | 'friend' | 'co_occurs' | 'mentions' | ...
    edge_kind        TEXT NOT NULL,      -- 'explicit' (1.0) | 'anchor' (0.85) | 'co_occurs' (0.35)
    weight           REAL NOT NULL,      -- kind_coeff * clamp(importance/10.0, 0.2, 1.0)
    confidence       REAL NOT NULL DEFAULT 1.0,
    source_memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    valid_from       TEXT NOT NULL,
    invalid_at       TEXT,               -- 关联 memory 失效/删除时同事务关闭
    recorded_at      TEXT NOT NULL
);

CREATE INDEX idx_graph_edges_src ON graph_edges(namespace, source_node_id) WHERE invalid_at IS NULL;
CREATE INDEX idx_graph_edges_mem ON graph_edges(source_memory_id);

-- 7. Soul 设定（每个 namespace 一份版本化结构文档）
CREATE TABLE soul_docs (
    namespace   TEXT PRIMARY KEY REFERENCES namespaces(namespace) ON DELETE CASCADE,
    revision    INTEGER NOT NULL DEFAULT 1,
    content     TEXT NOT NULL,           -- Markdown 或结构化 JSON（名字、称呼、风格、边界）
    updated_by  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

-- 8. 结构化画像与历史快照（支持回滚最近 N 版）
CREATE TABLE profile_snapshots (
    id              TEXT PRIMARY KEY,
    namespace       TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    version         INTEGER NOT NULL,
    fingerprint     TEXT NOT NULL,       -- 排除 last_accessed_at 的内容指纹
    structured_json TEXT NOT NULL,       -- 分域结构化画像 + 证据链引用
    rendered_prompt TEXT NOT NULL,       -- 编译好的常驻块缓存（含可查询目录）
    reason          TEXT NOT NULL,       -- 'daily_rebuild' | 'manual_edit' | 'rollback' | 'slot_update'
    created_at      TEXT NOT NULL,
    UNIQUE (namespace, version)
);

-- 9. 跨会话备忘与约定（Memo）
CREATE TABLE memos (
    id                TEXT PRIMARY KEY,
    namespace         TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    title             TEXT NOT NULL,
    detail            TEXT NOT NULL DEFAULT '',
    status            TEXT NOT NULL DEFAULT 'open', -- 'open' | 'done' | 'snoozed' | 'archived'
    priority          INTEGER NOT NULL DEFAULT 5,
    due_at            TEXT,
    source_session_id TEXT,
    source_seq_from   INTEGER,
    source_seq_to     INTEGER,
    created_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL
);

CREATE INDEX idx_memos_ns_status ON memos(namespace, status, due_at);

-- 10. 增量巩固水位线 + 同轮拒存表
CREATE TABLE consolidation_cursors (
    session_id            TEXT NOT NULL,
    namespace             TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    last_consolidated_seq INTEGER NOT NULL DEFAULT 0,
    last_consolidated_at  TEXT NOT NULL,
    PRIMARY KEY (session_id, namespace)
);

CREATE TABLE suppressed_turns (
    session_id   TEXT NOT NULL,
    seq_from     INTEGER NOT NULL,
    seq_to       INTEGER NOT NULL,
    reason       TEXT NOT NULL,          -- 'user_do_not_remember' | 'meta_command'
    created_at   TEXT NOT NULL,
    PRIMARY KEY (session_id, seq_from)
);

-- 11. 软删除撤销栈（保留最近 N 次删除批次，支持跨重启 Undo）
CREATE TABLE deletion_batches (
    batch_id    TEXT PRIMARY KEY,
    namespace   TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    memory_ids  TEXT NOT NULL,           -- JSON array of memory IDs
    summary     TEXT NOT NULL,
    created_at  TEXT NOT NULL
);
```

### 4.3 进程内多视图索引（百微秒检索的底座）

每个活跃 `namespace` 在内存中维护一个 `NamespaceIndex`（通过密集整数槽位 `slot: u32` 索引，避免热路径反复哈希查 `Uuid`）：

1. **`slot_notes: Vec<IndexedMemory>`**：只存 `status == Usable && invalid_at.is_none()` 的可召回记录元数据与紧凑文本视图；
2. **BM25 倒排（`bm25_postings` + 文档长度 + 词表 DF）**：
   - 统一词法器：ASCII 按标识符拆分（`snake_case`、`camelCase`、路径斜杠、点号），**保留 2 字符高信息量技术缩写**（`ai`/`ui`/`go`/`ts`/`db`/`rs`/`ci`/`io`），过滤中英文封闭类虚词/停用词；
   - 已知人名、槽位实体通过二字前缀桶 `known_phrases_by_prefix2` 保持完整短语，不被切碎。
3. **紧凑 `u32` 中文双字倒排（`cjk2_postings: HashMap<u32, Vec<(u32, u16)>>`）**：
   - 将相邻两个 BMP 汉字打包进单个 `u32`：`((prev_han as u32) << 16) | (cur_han as u32)`，跳过双停用字对，**零堆分配、不依赖外部中文分词词典**；
   - 查询期复用线程本地代次计数缓冲 `Cjk2Scratch`（每次查询 `query_gen += 1`，`O(1)` 清空），用 `select_nth_unstable_by` 取 Top-64，避免全量排序与临时 `HashMap` 分配。
4. **连续内存向量空间（`VectorSpace`）**：
   - 仅加载当前激活 `model_id` 的向量，存为连续 `Vec<f32>` + `slot -> vec_offset` 映射，余弦点积连续访存极快；
   - 未完成新模型回填的记录平滑回退到词法+图谱路径，不阻塞检索。
5. **轻量双时态图谱邻接表（`GraphView`）**：
   - 存储 `node_id -> Vec<ActiveEdge>` 与 `active_out_degree`；
   - 预计算 Hub 节点集合（活跃出度超过阈值或命中率过高的大泛词节点，如“用户/主人/项目名”），在种子匹配和 PPR 游走中直接跳过。

---

## 5. 双路线可插拔 Embedding 架构

用户明确要求**外部 API 与本地静态模型两者都支持**。为避免业务层被单一模型绑死，检索引擎只面向统一的 `EmbeddingBackend` trait 编程：

```rust
pub(crate) trait EmbeddingBackend: Send + Sync {
    /// 全局唯一模型标识，用于 memory_vectors 隔离（含版本与维度）
    fn model_id(&self) -> &str;
    fn dims(&self) -> usize;
    fn embed_query<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Vec<f32>, EmbeddingError>>;
    fn embed_passages<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbeddingError>>;
}
```

### 5.1 三种模式与自动降级链

| 模式 | 实现方式 | 优势 | 适用场景 |
| :--- | :--- | :--- | :--- |
| **`api`（Embedding Provider API）** | 支持任意 OpenAI 兼容 `/v1/embeddings`（含硅基流动免费 `BAAI/bge-m3`、Jina、OpenAI）与本地 Ollama；支持长文本分块均值池化、Key 轮转与 429 退避 | 零包体膨胀、跨平台零底层维护、中文长语义精度最高 | 已配云端 API Key 或本机跑 Ollama 的用户 |
| **`local`（纯 Rust 本地静态量化模型）** | 内置支持 `minishlab/potion-multilingual-128M`（500,353 词 × 256 维），运行时纯 Rust 查表 + IDF 加权池化 + L2 归一化，零 Python 依赖 | 零 API Key、100% 离线隐私、百微秒级检索延迟 | 无网络/重视隐私/不愿配置额外 Embedding API 的用户 |
| **`none`（零向量降级）** | 仅跑 `BM25 + u32 CJK2 + 轻量图谱` | 开箱零配置、零额外内存 | 初次安装或资源受限环境 |

> 配置支持 `embedding.mode = "auto" | "api" | "local" | "none"`：选择 `auto` 时按 `api（已配置） -> local（已就绪） -> none` 自动回落。

### 5.2 本地 `potion-multilingual-128M` 端侧部署关键设计（规避隐蔽内存坑）

完整吸收端侧实践中的两颗关键排雷设计，并适配 `astrcode` 的跨平台（Windows + macOS + Linux）要求：

1. **流式逐行对称 int8 量化缓存（`potion-i8.cache`，~124 MB）**：
   - 不直接全量加载 489 MB 的 F32 `model.safetensors`；导入/下载后流式逐行量化（每行保存 `f32 scale = max_abs / 127.0` + 256 个 `i8`）。
   - 文件头强制带**魔数 + 严格格式版本号（v2）+ 头/中/尾各 4 KB 采样 SHA-256 校验**；版本号不匹配时拒绝加载并显式报错或重建，绝不静默回退掩盖损坏。
2. **只读 CSR Radix Trie 分词缓存（`potion-tok.cache`，~12.6 MB）**：
   - 规避直接加载 18 MB `tokenizer.json` 导致 666 MiB 启动峰值内存和 400ms 冷启动的问题；
   - 离线/首次构建时用流式 `serde::de::Visitor` 单遍扫描 `vocab`，按排序 BFS 压缩为只读 CSR Radix Trie + 完整 `f64` 得分表 + `normalizer / pre_tokenizer / added_tokens` 元数据；
   - 运行时直接在只读映射字节上执行精确 `f64` Viterbi 切分（支持 `fuse_unk`、`byte_fallback` 与特殊词元），加载耗时压到数毫秒级。
3. **跨平台只读内存映射与按需资产下载**：
   - **不打进 `astrcode` 主二进制**；资产放在 `<extension_global_data_dir>/models/potion-multilingual-128m/`，由用户在 Workbench UI 一键下载（或离线导入）并做完整校验。
   - **跨平台 mmap**：使用跨平台只读内存映射（如 `memmap2` 或平台分支：Unix `mmap + MADV_RANDOM`、Windows `CreateFileMappingW + MapViewOfFile`），确保只按需换入查到的词表页，低常驻 RSS。

### 5.3 模型切换与后台回填

因为 `memory_vectors` 以 `(memory_id, model_id)` 为复合主键：
- 切换 Embedding 模型后，不会删除旧模型向量，也绝不会把不同空间的向量混算余弦；
- 后台 worker 按批次异步为活跃记录计算新 `model_id` 向量并在 Workbench 显示进度；未补齐期间的记录仍可通过 BM25 / CJK2 / 图谱正常被召回。

---

## 6. 常驻编译、当轮实时召回与防误注入门控

### 6.1 常驻区（`PromptBuild`）：结构清晰 + 保 Prefix Cache

常驻块按**严格优先级**拼装，并在**会话边界冻结**（沿用并增强现有 `SessionPrefsCache`）：

```text
<memory>
[1] Soul（助理人设、称呼与交互边界）
[2] Core Constraints & Safety（安全域硬红线：health 过敏/病史、constraint 行为禁令 —— 永不混聚、保底配额）
[3] User Profile（结构化用户画像：身份、稳定偏好、重要关系 —— 聚类/去重压缩）
[4] Active Memos（临期或高优先级未完成约定，最多 N 条）
[5] Queryable Catalog（## 可查询目录：当前库中可主动检索的主题、人物、项目、槽位前缀与历史时间跨度）
[6] Tool Usage Hints（极简工具提示：memory_search / memory_trace_raw / memory_save / memory_memo）
</memory>
```

**关键工程红线**：
- **两阶段软配额（默认总预算 2000 字，可配）**：
  - 第一阶段保底配额：Soul + 安全域红线 + 核心身份（如 600 字）、常规画像（800 字）、关系与高优备忘（400 字）、可查询目录（200 字）；
  - 第二阶段回收未用完的预算，按综合优先级 `importance_weight × source_weight × freshness × reinforcement` 补齐。
- **防话题扎堆压缩**：
  - 启用向量时：在非安全域内运行**防链式漂移的凝聚聚类**（新成员与簇内任意已有成员的最低余弦须 `>= 0.72 × min_sim`；`potion` 空间 `min_sim = 0.56`，高维 API 模型可配 `0.65`），选平均相似度最高的 Medoid 作主句，附属碎片做词集合 Jaccard 去重拼接；
  - 无向量时：按词法 + CJK2 Jaccard 阈值合并近义碎片。
- **严格保护 LLM Prefix Cache**：
  - 同优先级条目排序末尾必须拼上确定性的 `id` 升序比较，杜绝 `HashMap` 迭代顺序漂移；
  - `ProfileFingerprint` 仅覆盖参与常驻渲染的字段，**严格排除 `last_accessed_at`、`access_count`、`half_life_days`**；
  - 会话启动时按 `(session_id, compact_epoch)` 冻结一份快照；除非发生上下文压缩（`PostCompact`）或用户显式要求刷新，整个会话内 System Prompt 一字不变。

### 6.2 自动召回 vs 显式搜索：彻底分流

两类检索目标完全相反，必须彻底分离打分与阈值：

| 维度 | 自动召回（`mode = "auto"`） | 显式搜索（`mode = "explicit"`） |
| :--- | :--- | :--- |
| **触发点** | `ProviderContribution::prepare`（**当轮收到最新 user message 时即时触发**，替代旧版 `TurnEnd` 滞后一轮） | Agent 主动调用 `memory_search` 工具或上层插件显式查询 |
| **核心目标** | **克制、低误注入**（宁可不带，绝不乱翻旧账） | **高召回、证据完整**（多给几条让模型自己甄别） |
| **默认预算** | `<= 3 条` / `<= 500 字`（可配） | 最多 `32 条`（按工具参数 clamp） |
| **防重机制** | 经 `ProviderContribution::acknowledge` 记录本 session 已注入 ID，冷却期内不重复注入；`PostCompact` 后清空 | 不做冷却拦截，全量按需返回 |

> **如何避免同一轮多次 tool-call 重复注入？**  
> 在 `ProviderContribution::prepare` 中计算 `turn_anchor`（本轮最新 user message 序号/内容哈希），仅对尚未注入该锚点且不在本 session 冷却表中的候选生成 `PreparedProviderContribution`。在 `ProviderContribution::acknowledge` 提交成功后，才把命中的 `memory_id` 记入本 session 已注入集合与冷却时间戳；若发生上下文压缩，在 `PostCompact`（`Registrar::on_post_compact`）中清空该 session 的已注入集合。

### 6.3 自动召回的 6 道防误注入门控

任何候选记忆必须闯过全部门控才会注入当前轮上下文：

1. **查询门控与跳过规则**：剥离时间戳/渠道前缀；过短文本、纯寒暄（“好的/哈哈/收到”）、纯斜杠命令、心跳探测、以及记忆元指令（“查看/删除记忆”）直接跳过检索。
2. **停用词 + 查询 IDF 覆盖率门槛**：过滤中英文封闭类虚词、系词与高频通用词；词法准入要求命中词覆盖足够的查询 IDF 信息量且最高命中词 IDF 达标，杜绝“朋友/压力/代码/文件”这类高频泛词凑数放行。
3. **向量背景显著性 Margin + 硬限定词校验**（启用向量时）：
   - 计算当前查询与库中候选尾部中位数的背景相似度 `bg_sim`；
   - 有词法锚点时要求 `sem_score - bg_sim >= 0.035`，纯向量无锚点时要求 `>= 0.06`；
   - 若用户问句包含引号短语、数字规格、文件路径或非句首专有名词等硬限定词，纯向量通路在缺失核心限定词时不得单独放行。
4. **词边界实体匹配 + Hub 抑制**：
   - 首尾为 ASCII 字母数字的实体名强制校验左右非字母数字边界，中文保持子串匹配；
   - 跳过高出度 Hub 节点与泛词节点。
5. **MMR 多样性 + 场景冲突 + 冷却控制**：
   - 打包进 500 字前做轻量 MMR 重排（有向量用余弦，无向量用词法/CJK2 Jaccard），防止 3 个名额全被近义碎片占满；
   - 当用户发出的明显是即时工具/文件/设备命令且不含“记得/上次/以前/习惯”等历史线索词时，拦截 `Episodic` 经历，仅允许命中相关 `Semantic`/`Reflective`；
   - 已送达记忆在同会话内进入冷却（默认同会话不重注或按时间/轮次冷却）；长篇 `Reflective`（>180 字）施加更高门槛与 5 倍冷却。
6. **防提示注入边界包装（尤其针对群聊与外部来源）**：
   - 注入到消息流的内容显式标记来源域和 `UNTRUSTED DATA` 语义边界，防止群聊中恶意构造的话术变成越权指令。

### 6.4 显式搜索：四信号分数感知 RRF + 轻量双时态图谱 PPR + 时间意图重排

- **四路融合（`RRF_K = 45`）**：
  - BM25 词法（权重 `1.45` + 归一化得分与精确词组覆盖率）
  - 语义向量（权重 `0.95`，未启用向量时按其余三路重归一）
  - 紧凑 `u32` 中文双字倒排（权重 `0.55`）
  - 轻量双时态知识图谱 2-hop 加权 PPR（权重 `0.35`）
- **轻量双时态图谱 3 条核心不变式**：
  1. **三档边权投影**：巩固模型三元组显式边（`1.0 × salience`）、主事实/地点/代码符号锚点边（`0.85 × salience`，含确定性规则补全，无三元组也能连通）、同条记忆内 2–5 实体两两共现边（`0.35 × salience`，绕开“用户”超级节点实现实体直连），其中 `salience = clamp(importance / 10.0, 0.2, 1.0)`。
  2. **Hub 抑制与回流衰减**：种子匹配与游走跳过 Topic/泛指词/高出度 Hub 节点；种子记忆自身产生的回流乘以 `0.25` 衰减，把分留给真正的第二跳新证据。
  3. **总有效出边权重归一化（防两跳饿死）**：
     ```rust
     let weight_sum: f32 = active_edges.iter().map(|e| e.weight).sum();
     let contrib = (mass * decay / weight_sum) * edge.weight * edge.confidence;
     ```
     保证每个节点总流出概率守恒，既保住显式边相对共现边约 3 倍的优势，又不会因为调低噪声边权重把合法两跳证据压到阈值以下。
- **轻量多语种时间意图重排**：规则识别“昨天/上周/上个月/去年/最近一次/最早/之前”等时间窗与序关系词，对命中的 `occurred_at` / `recorded_at` 做加权微调。
- **原文回溯工具（`memory_trace_raw`）**：Agent 看到某条 `Episodic` 摘要需要确认原话细节时，直接传入 `memory_id`，引擎根据 `(source_session_id, source_seq_from, source_seq_to)` 调宿主 `SessionInspect` 取回前后若干轮原话，彻底消除总结幻觉。

---

## 7. 增量巩固、辅助模型路由与记忆治理

### 7.1 增量游标巩固（彻底解决长会话与渠道会话）

不再依赖“等会话结束、下次 `SessionStart` 扫别人”，改为**基于 `consolidation_cursors` 的增量水位线巩固**：

1. **纳入来源可配置**：
   - 默认纳入：主界面会话 + `astrcode.channels` 渠道会话（通过 `session_bindings` 映射到对应 `namespace`）；
   - 默认排除：`parent_session_id.is_some()` 的内部子 Agent 会话、以及记忆插件自身调用的模型请求。
2. **四种触发时机**：
   - **轮次/字符阈值**：某会话自 `last_consolidated_seq` 以来新增有效对话达到阈值（如 6 轮或 1200 字）且空闲超过宽限期（如 60 秒）；
   - **`PreCompact` 压缩前**（关键保障）：长会话触发上下文压缩前，优先把未巩固区间归档，防止重要事实随压缩丢失；
   - **显式触发**：用户调用 `memory_save` 或说显式沉淀短语（如“记住这个/沉淀一下本次对话”）；
   - **定时深度维护（可选）**：每日空闲时段执行一次深度画像整理（带快照备份）+ 衰减归档体检。
3. **只读增量切片**：每次只从 `SessionInspect` 读取 `updated_seq > last_consolidated_seq` 的新消息（跳过 `suppressed_turns` 中的拒存区间和失败/中止消息），巩固成功落库后再原子推进 `last_consolidated_seq`。

### 7.2 后台辅助模型路由（默认复用 + 推荐轻量模型 + WebUI 可配）

SDK 的 `HostLlmChatRequest`（`crates/astrcode-extension-sdk/src/wire/host/llm.rs`）已原生支持 `profile_name: Option<String>` 与 `model_id: Option<String>`，且提供 `astrcode.llm.list_models`：

- **默认行为**：`consolidationModel` 与 `profileModel` 均为空（`None`）→ 直接复用当前会话/宿主默认模型，开箱零配置。
- **推荐配置**：在配置与 WebUI 中显式给出提示，推荐选择速度更快、单价更低的轻量模型（如 flash / mini / haiku / 本地小模型）专跑后台抽取、三元组提取与画像压缩，避免消耗昂贵主模型额度。
- **独立可配**：
  - `consolidationModel`：日常增量抽取与槽位冲突判断；
  - `profileModel`（可选，留空则跟随 `consolidationModel`）：定期深度画像重塑。
- **容错与并发保护**：内置信号量限制并发后台 LLM 请求（默认 `max_concurrent_llm_jobs = 2`）；若指定的辅助模型被移除或不可用，按配置决定是记录告警并暂停巩固，还是回退到默认模型（默认显式告警 + 可选 `fallbackToSessionModel: true`）。

### 7.3 记忆生命周期与边界治理

1. **软偏好状态机（区分“用户明说”与“系统猜测”）**：
   - 用户显式保存（工具调用 / 明确说“我喜欢 X / 记住 X”）→ 直接 `status = 'usable'`；
   - 后台从日常对话归纳出的推断性偏好 → 先落为 `status = 'pending'`（不进常驻、不自动注入）；当后续不同会话/日期再次出现独立证据使 `evidence_count >= 2` 时自动升格为 `usable`；
   - 用户口头否决或在 WebUI 驳回 → `status = 'rejected'`，同时将旧证据指纹写入 `rejected_fingerprints`，后台重跑时命中即丢弃，**杜绝已否决记忆复活**；
   - 支持 `paused`（临时挂起不删除）。
2. **同轮拒存传播**：
   - 当检测到用户明确表达拒存意图（如“别记住这件事”“这段不用记”）时，把本轮用户消息与紧随其后的助手复述一并写入 `suppressed_turns`，防止助手回复中复述的敏感内容被后台提取。
3. **动态衰减与访问强化**：
   - `Semantic` 安全域（`health`、`constraint`）与置顶项**永不衰减**；
   - 常规 `Episodic` / `Preference` 带 `half_life_days`：每次有效召回（显式召回强化系数高于自动召回）适度延长有效半衰期（带上限倍数，如 `3x`）；长期无访问且低于归档阈值的陈旧经历转入 `archived`（退出内存热索引与自动召回，但显式搜索和原文追溯仍可查）。
4. **安全网（快照回滚 & 撤销删除）**：
   - 画像每次深度重塑前写入 `profile_snapshots`（默认保留最近 5 版），WebUI 和工具支持一键回滚到任意版本；
   - 删除默认走软删除并记录 `deletion_batches`（保留最近 10 批），支持跨重启一键撤销（Undo）。

---

## 8. 可复用基础设施：Plugin Services 契约设计

严格遵循 `docs/architecture/extension-services.md`：所有服务为版本化 unary JSON 契约，Rust 内置扩展、Rust worker、Python worker 均可以完全一致的方式通过 `service_dependencies` 消费。

### 8.1 权限与隔离约定

- **调用方归属只来自宿主 `ServiceContext`**，业务请求 JSON 中严禁接受伪造的 `caller_extension` 字段；
- **命名空间授权矩阵**：
  - `custom:<caller_ext_id>:*`：调用方自动拥有读写全权；
  - `owner` / `person:*` / `group:*` / `project:*`：默认仅 `astrcode.memory` 自身拥有全权；其他插件需在 `astrcode.memory` 配置的 `serviceAccessPolicy`（如允许 `astrcode.memory.group` 读写 `group:*`、只读 `owner` 公共名片）中显式授权，读写权限分离；
- 保留既有 `memory.entries.list@1` 向后兼容（映射到当前 workspace 的 `owner + project` 视图）；
- **内置默认钩子可按需让位**：`astrcode.memory` 默认的 `PromptBuild` / `ProviderContribution` / 自动巩固钩子支持细粒度开关（如 `builtinHooks.personalEnabled` / `builtinHooks.projectEnabled`）。当你编写了更定制化的个人或群聊记忆插件时，可关闭内置默认钩子，将 `astrcode.memory` 当成纯引擎服务运行，零冲突。

### 8.2 服务清单（`memory.*@1`）

| Service Key | 职责 | 关键入参 | 关键出参 |
| :--- | :--- | :--- | :--- |
| `memory.namespace.ensure@1` | 注册/更新命名空间（含 `kind`、`trustLevel`） | `namespace, kind, displayName?, trustLevel?` | `{ namespace, created }` |
| `memory.session.bind@1` | 绑定 `sessionId -> namespace`、叠加只读域与参与者（渠道插件核心入口） | `sessionId, namespace, overlayScopes?, chatKind?, primarySubject?` | `{ bound: true }` |
| `memory.record.upsert@1` | 写入或按 `memoryKey` 同事务覆写记忆（可选实体、三元组、原文指针） | `namespace, kind, domain?, subjectId?, actorId?, memoryKey?, content, importance?, source?, entities?, triples?, rawRef?` | `{ id, action: "added"\|"updated"\|"unchanged", previousId? }` |
| `memory.record.delete@1` | 按 ID 或匹配条件软删除 | `namespace, ids? \| matchPattern?, hardDelete?` | `{ batchId, deletedIds, count }` |
| `memory.record.restore@1` | 按 `batchId` 撤销删除 | `namespace, batchId` | `{ restoredIds }` |
| `memory.record.set_status@1` | 治理状态流转（确认/暂停/驳回/归档） | `namespace, id, status` | `{ id, status }` |
| `memory.recall@1` | 统一召回接口（`auto` 走 6 道门控；`explicit` 走四路 RRF） | `namespaces[], query, mode, sessionId?, limit?, maxChars?, includeExplain?` | `{ items: [{ id, namespace, kind, domain, content, score, signals?, rawRef? }], blockedCount? }` |
| `memory.raw.trace@1` | 根据 `memoryId` 回溯源会话原话 | `namespace, memoryId, contextWindow?` | `{ sessionId, seqFrom, seqTo, messages[] }` |
| `memory.profile.compile@1` | 按预算编译某 namespace 的常驻块（Soul + 红线 + Profile + Memo + 目录） | `namespace, overlayScopes?, sessionId?, maxChars?, compactEpoch?` | `{ fingerprint, promptText, catalogSummary }` |
| `memory.profile.snapshots@1` / `memory.profile.rollback@1` | 查看画像版本列表与回滚指定版本 | `namespace, targetVersion?` | `{ activeVersion, snapshots[] }` |
| `memory.soul.get@1` / `memory.soul.update@1` | 读取或更新 Soul 设定 | `namespace, content?, expectedRevision?` | `{ revision, content }` |
| `memory.memo.upsert@1` / `memory.memo.list@1` / `memory.memo.set_status@1` | 跨会话约定/备忘管理 | `namespace, id?, title?, detail?, dueAt?, status?` | `{ memos[] }` |
| `memory.consolidate.run@1` | 触发指定会话或显式对话片段的增量抽取巩固（复用引擎的辅助模型与冲突治理） | `namespace, sessionId? \| transcriptChunk?, actorLabels?` | `{ processedToSeq?, added, updated, deleted, pending }` |

### 8.3 上层插件复用示例

**示例 A：后续编写“群聊记忆插件”（`astrcode.memory.group`）**
1. 在 manifest 中声明 `service_dependencies` 依赖 `memory.*@1`；
2. 群聊会话建立时调 `memory.namespace.ensure@1("group:<umo>", trustLevel="untrusted")` + `memory.session.bind@1(sessionId, "group:<umo>", chatKind="group")`；
3. 群消息进入 `PromptBuild` 时调 `memory.profile.compile@1("group:<umo>")` 注入群人设、群规则与群梗目录；
4. 每轮请求前调 `memory.recall@1(namespaces=["group:<umo>"], mode="auto")` 拿受控的群历史记忆（引擎自动包裹 `UNTRUSTED DATA` 且绝不泄露主人 `owner` 隐私）；
5. 累积 N 条群聊消息后调 `memory.consolidate.run@1` 沉淀群成员关系和群梗——**零数据库代码、零分词/向量代码、自动享受 Workbench 管理与召回调试**。

**示例 B：后续编写“个人日程/陪伴插件”（Rust 或 Python worker）**
- 声明依赖 `memory.*@1`，直接调用 `memory.soul.*`、`memory.memo.*`、`memory.profile.compile@1("owner")`、`memory.record.upsert@1("owner", ...)`，与主 Agent 共享同一份个人真相源，不出现“主 Agent 记得、陪伴插件不记得”的割裂。

---

## 9. Agent 工具面与 Workbench WebUI 控制台

### 9.1 暴露给 LLM 的工具（保持克制、语义明确）

| 工具名 | 作用 |
| :--- | :--- |
| `memory_search` | 显式高召回搜索（支持 `query`、`scope`、`kind`、`limit`；兼容替代旧 `memory_list` 语义，保留 `memory_list` 别名或合并） |
| `memory_trace_raw` | 传入 `memory_id` 回溯该记忆对应的原始对话片段，防幻觉 |
| `memory_save` | 显式保存/覆写事实或教训（支持可选 `memory_key` 槽位键、`domain`、`replace_match`） |
| `memory_delete` | 按 ID 或匹配模式软删除（返回 `batch_id` 可撤销） |
| `memory_soul_update` | 仅在用户明确要求修改助理人设/称呼时更新 `Soul` |
| `memory_memo` | 跨会话备忘/约定的新增、列表与完成状态变更 |

### 9.2 Workbench 控制台（基于扩展自托管 HTTP API）

参考 `crates/astrcode-extension-channels/ui/app.js` 已验证的 `window.astrcode.api(...)` + `astrcode.host.openSession(...)` 模式，将当前单一配置页升级为 6 个标签页：

1. **概览（Overview）**：各 namespace 记忆数量（活跃/待确认/归档）、图谱节点边统计、当前 Embedding 后端状态与向量回填进度、巩固队列状态。
2. **记忆管理（Records）**：
   - 按 `namespace / kind / domain / status` 筛选；
   - **待确认软偏好审核区（`pending`）**：一键“确认升格 / 驳回防复活 / 暂停”；
   - 支持行内编辑、软删除、回收站一键撤销；
   - 点击原文指针直接调用 `astrcode.host.openSession(sessionId)` 跳转源会话。
3. **画像、Soul 与 Memo（Persona & Memos）**：
   - Soul 编辑器；
   - 结构化画像展示（每条画像字段可展开查看证据链与来源会话）；
   - 画像历史快照 Diff 对比与一键回滚；
   - Memo 列表（标记完成 / 延期 / 删除）。
4. **召回调试台（Recall Debugger）**：
   - 选择测试 `namespace`、输入模拟用户发言、切换 `auto / explicit` 模式；
   - 实时展示每条候选的 **BM25 / CJK2 / Vector / Graph PPR 四路得分明细**、背景相似度 `bg_sim`、以及在 6 道门控中**哪一道放行或拦截**——既方便开发者调参，也让用户彻底信任系统不是黑盒。
5. **模型与 Embedding 配置（Models & Embedding）**：
   - **后台巩固模型配置**：通过自托管 `GET /models`（底层调 `host.models().list_models()`）渲染当前可用模型下拉框；默认选项为“复用当前会话模型”，标注推荐轻量模型；支持为巩固与深度画像分别选型。
   - **Embedding 引擎配置**：切换 `auto / api / local / none`；API 模式支持填写 Endpoint/Model/Key + 一键连通性测试；本地模式支持一键下载/导入 `potion-multilingual-128M`、显示缓存校验状态与后台重建向量进度条。
6. **治理与备份（Maintenance）**：手动触发增量巩固/深度画像重建、导出 JSONL / 可读 Markdown、清理回收站与过期冷归档。

---

## 10. 宿主与 SDK 现状核对（零幻想，明确边界）

### 10.1 现有宿主/SDK 已直接具备的能力（无需改动核心）

| 所需能力 | 仓库现有支撑 |
| :--- | :--- |
| 单文件嵌入式数据库 | 根 `Cargo.toml` 已有 `rusqlite`（`bundled`, `cache`） |
| 跨插件版本化服务 | `docs/architecture/extension-services.md` + `Registrar::service` + `host.services().invoke` |
| 指定轻量辅助模型 + 拉取模型列表 | `HostLlmChatRequest` 已有 `profile_name` / `model_id`；`astrcode.llm.list_models` 已就绪 |
| 增量游标与原文指针 | `SessionInspectSequencedMessage.updated_seq: u64` 已就绪 |
| 当轮实时召回与送达确认 | `ProviderPayload` 已有当前 `messages`；`ProviderContributionHandler::prepare/acknowledge` 已就绪 |
| 压缩前归档与压缩后刷新冻结快照 | `Registrar::on_pre_compact` / `Registrar::on_post_compact`（`PreCompactHandler` / `PostCompactHandler`）已在 SDK 暴露 |
| Workbench 管理界面与 API | `Registrar::http_route` 自托管 HTTP 路由 + `window.astrcode.api` + `astrcode.host.openSession` 已在 `channels` 验证 |
| 外部 Embedding API 调用 | `ExtensionCapability::NetworkClient` 已就绪 |

### 10.2 后续需补齐的最小协作点

1. **渠道会话与记忆作用域绑定（推荐解耦做法）**：
   - **短期零核心改动方案**：`astrcode.channels` 在创建/复用渠道根会话时，可选调用 `memory.session.bind@1`（以 `Optional` 服务依赖调用，不强制依赖内存插件），把 `session_id` 绑定到 `owner`（主人私聊）或 `group:<umo>`（群聊）；
   - **长期标准化方案**：若未来多插件都需要感知渠道归属，可在宿主 Session 元数据中增加标准化的只读 attribution tags。
2. **可选宿主统一 Embedding Capability（`astrcode.llm.embed`）**：
   - 短期：`astrcode.memory` 内部通过 `NetworkClient` 支持 OpenAI 兼容 / Ollama Embedding API，不阻塞推进；
   - 长期：若宿主在全局模型配置中统一托管 Embedding Provider，再在 `EmbeddingBackend` 下新增一个 `HostEmbedBackend` 实现即可，上层零改动。

---

## 11. 分阶段实施路线图与验收标准

为避免一次性改动面过大失控，严格按 4 个可独立验收的阶段推进：

### Phase 1：多租户 SQLite 底座 + 迁移 + 增量游标（先打稳地基）
- **交付**：
  - `memory.db`（SQLite schema + migration + 旧 `MEMORY.md`/`memory_index.json` 自动一次性迁移）；
  - `namespaces` / `session_bindings` / `memories`（含 `memory_key` 槽位同事务覆写）/ `soul_docs` / `memos` / `consolidation_cursors` / `deletion_batches`；
  - 解除 `pipeline.rs` 对渠道会话与活跃会话的硬屏蔽，升级为基于 `updated_seq` 的增量游标巩固 + `PreCompact` 触发；
  - 支持配置 `consolidationModel`（复用现有 `HostLlmChatRequest` 覆写），默认复用主模型。
- **验收标准**：
  - 旧用户升级后零数据丢失；同槽位覆写不产生双份脏记录；长会话无需新建 session 即可按游标增量巩固且不重复处理旧消息；软删除可跨重启撤销。

### Phase 2：百微秒内存多视图索引 + 当轮实时召回 + 6 道防误注入门控 + 常驻编译
- **交付**：
  - 进程内 `NamespaceIndex`（代码标识符 BM25 + 零堆分配 `u32` CJK Bigram + 词边界实体 + Hub 抑制）；
  - 自动召回从 `TurnEnd` 迁至 `ProviderContribution::prepare` 当轮实时触发，经 `acknowledge` 去重冷却、`PostCompact` 重置；
  - 落地 6 道防误注入门控 + `UNTRUSTED DATA` 包装；
  - 升级常驻区 `PromptBuild`：Soul + 安全域硬红线隔离 + 软配额 + Memo + `## 可查询目录` + 排除访问时间的指纹冻结；
  - 显式工具升级为 `memory_search` + `memory_trace_raw`（Index-to-Raw 原文回溯）+ `memory_soul_update` + `memory_memo`。
- **验收标准**：
  - 中文与中英混合查询准确命中；短实体不再子串误触发；话题切换不发生滞后错位注入；同一会话内不变更常驻事实时 System Prompt 字节级完全一致（保 Prefix Cache）；内置离线评测用例（含正样本召回 + 无关问句拒识集）通过。

### Phase 3：双路线 Embedding + 轻量双时态图谱 PPR + 深度画像与治理状态机
- **交付**：
  - 统一 `EmbeddingBackend` + `memory_vectors`（按 `model_id` 隔离）+ 后台异步回填；
  - 落地 **API Embedding Backend**（OpenAI 兼容 / Ollama，支持分块均值池化）与 **本地 `potion-multilingual-128M` Backend**（流式 int8 量化缓存 + 流式 CSR Radix Trie 分词缓存 + 跨平台只读 mmap + 按需下载校验）；
  - 接入向量背景显著性 Margin 门控、MMR 重排与安全域隔离凝聚聚类；
  - 落地轻量双时态图谱（三档边权投影 + 跨类型归一 + 第三方人物共享键 + Hub 抑制 + 总出边权归一化 2-hop PPR）与时间意图重排；
  - 落地软偏好状态机（`pending/usable/paused/rejected`）、同轮拒存传播、动态衰减强化与画像快照回滚。
- **验收标准**：
  - 无向量 / API / 本地 `potion` 三种模式自由切换不污染向量表；本地分词器在多语种测试集上逐 token 一致且冷启动低峰值内存；两跳关联测试通过且 OP-Bench 风格无关问句误注入率显著下降；被否决软偏好在重跑巩固后绝不复活。

### Phase 4：开放全套 Plugin Services + Workbench 控制台 + 群聊插件端到端验证
- **交付**：
  - 开放完整 `memory.*@1` 服务集与命名空间读写授权策略；
  - `astrcode.channels` 可选接入 `memory.session.bind@1`；
  - 升级 Workbench WebUI 为 6 标签记忆控制台（含记忆编辑/待审偏好/原文直达/画像回滚/模型与 Embedding 配置/**召回调试台**）；
  - 编写端到端集成测试（或最小示例群聊记忆插件），验证第三方插件仅靠 `memory.*@1` 即可实现群聊记忆且完全不触碰 `owner` 私有数据。
- **验收标准**：
  - 跨插件隔离测试通过（未授权扩展调用 `owner` 域返回 `PermissionDenied`）；WebUI 可完成配置轻量模型、测试召回各路得分明细、回滚画像快照与撤销删除的完整闭环。

---

## 12. 评测与回归门禁建议（拒绝盲调参数）

记忆系统最怕“改了一个参数感觉更好了，结果另一个维度悄悄退化”。在实现阶段，建议同步在 `crates/astrcode-extension-memory/tests/` 中维护一套纯本地、可确定性执行的回归评测套件：

1. **检索精度回归集**：覆盖中文生活对话、中英混合技术讨论、多跳人物/项目关联、时间窗追问（“上周/最近一次”）；
2. **过度个性化拒识集（OP-Bench 风格）**：专门放一批看似含高频词但与个人记忆无关的普通提问，统计自动召回误注入率（FIR），设为 CI/回归硬门槛；
3. **生命周期与冲突集**：验证同槽位覆写后旧事实遗忘率（Forget Absence）、软偏好需 `>= 2` 证据才升格、否决后不复活、群聊不泄漏至主人私域；
4. **性能微基准（`criterion`）**：在 2000 条合成语料下监控 `auto_recall` / `explicit_search` 延迟与本地 `potion` 分词/加载内存峰值。

---

## 13. 实现时的关键不变量速查（给后续开发 Agent）

1. **锁纪律**：绝不在持有 `RwLock` / `Mutex` 时跨 `.await`；SQLite I/O 统一走 `spawn_blocking` 或专用 store worker 串行化。
2. **Prefix Cache 不变量**：`access_count`、`last_accessed_at`、`half_life_days` 的更新**禁止**使 `ProfileFingerprint` 失效，也**禁止**改变当前 session 的 `PromptBuild` 渲染结果。
3. **双时态同事务不变量**：当一条 `semantic` 记录因槽位覆写或删除设置 `invalid_at` 时，必须在**同一个 SQLite 事务**内关闭关联的所有 `graph_edges`，并同步更新内存索引移除对应 slot 与边。
4. **模型空间隔离不变量**：任何向量余弦相似度计算都必须校验 `query_model_id == stored_model_id`，跨模型维度即使偶然相等也绝不混算。
5. **缓存校验不变量**：加载本地 `potion-i8.cache` / `potion-tok.cache` 时必须校验格式魔数版本号与采样 SHA-256；校验失败必须显式记录告警并重建或降级，绝不静默接受未知旧版本。
6. **跨空间安全不变量**：`health`、`constraint` 等敏感安全域仅允许在归属者本人的私域被自动召回；群聊记忆注入 Prompt 时一律包裹 `UNTRUSTED DATA` 护栏。

