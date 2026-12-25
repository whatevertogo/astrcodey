# Changelog

All notable changes to AstrCode are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
[Semantic Versioning](https://semver.org/) (while on `0.x.y`, breaking changes
bump `minor` and backward-compatible changes bump `patch`).
## [0.5.3] - 2026-12-25

### ✨ Features

- **sandbox**: 新增 Codex 风格 OS 沙箱、交互式提权与纯 SDK 容器沙箱插件 (#116) ([6d63b027](https://github.com/whatevertogo/astrcodey/commit/6d63b027b2d3ab8f6e6a70af833b832872a566dc))
- **sync**: [**breaking**] 新增全局事件 SSE 通道与多端实时会话/配置同步 (#117) ([f77db6cc](https://github.com/whatevertogo/astrcodey/commit/f77db6cc63552e4f09c9c447a84c7b295e28bf3e))
- Support lazy draft sessions, collapsible projects, and date fixes (#112) ([4e687fe2](https://github.com/whatevertogo/astrcodey/commit/4e687fe26e6dab8e3706035b72b922a28c9bda17))

### 🐛 Bug Fixes

- **extension-worker**: 消除默认特性下 HostApi 与 DeferredPeerHostApi 的 dead_code 警告 ([20ef163f](https://github.com/whatevertogo/astrcodey/commit/20ef163f602944a4eb013ba68e11a7630b8fab8a))

### ⚡ Performance

- **ci**: 隔离桌面端特性图、启用工作区缓存并跳过空 doctest (#114) ([bb90f658](https://github.com/whatevertogo/astrcodey/commit/bb90f65884cf0f48d32dbcd2f10c9943e0e20f21))

### ♻️ Refactoring

- **storage**: 升级会话仓库诊断指标并整理 FileSystemSessionRepository 结构 ([fce2fa9f](https://github.com/whatevertogo/astrcodey/commit/fce2fa9f1b4c207c84facac3e2a7fc0485d73dca))
- Migrate src mod.rs to Rust 2018+ layout and deny mod_module_files (#113) ([415e812d](https://github.com/whatevertogo/astrcodey/commit/415e812da325e7744565bcebf164ecb9a030961d))

## [0.5.2] - 2026-12-21

### ✨ Features

- **config,server,frontend**: 支持无项目对话与默认工作区设置 ([723f5b99](https://github.com/whatevertogo/astrcodey/commit/723f5b99d25cee036cae2dee2775c27b9b70ab3f))
- **desktop,frontend**: 支持桌面端外部浏览器打开链接与外链交互浮层 (#94) ([d3ce1474](https://github.com/whatevertogo/astrcodey/commit/d3ce1474ddda31e7b3f165f4496d0828f598b0c1))

### 🐛 Bug Fixes

- **future-tasks,extensions**: 修复定时任务能力声明与根会话目录规范化并清理冗余逻辑 (#96) ([cb35e03d](https://github.com/whatevertogo/astrcodey/commit/cb35e03d4161ec24137da7984608827eb07d4ea9))
- **context,session**: 系统提示词不再携带日期 ([0c58b885](https://github.com/whatevertogo/astrcodey/commit/0c58b885f786c27135bb452e7c8f89f8d61d7379))
- **shell,ai,session,frontend**: 优化 shell 等待预算策略、schema 约束保留与错误展示 ([9f0810e7](https://github.com/whatevertogo/astrcodey/commit/9f0810e7dfa7c4718e33f372505d44d157fa41c9))

### ⚡ Performance

- **session**: Batch durable turn events, lock-free ingress flush, hook predicates, and zero-metadata request snapshots (#109) ([d592447f](https://github.com/whatevertogo/astrcodey/commit/d592447f3ddee9b335f24f869d299010413e8477))
- **storage**: Narrow SQLite progress sync, FTS5 window pagination, and SQL offset pushdown (#108) ([d2536f45](https://github.com/whatevertogo/astrcodey/commit/d2536f4575e6494a68845a521809e00e87d1b9fb))
- **memory**: Indexed fingerprint upsert, batched vector backfill, streaming tokenizer, and branch-and-bound MMR recall (#102) ([12dcd118](https://github.com/whatevertogo/astrcodey/commit/12dcd11812af1ed7fb749657b0720fae69dd40c4))
- **frontend**: Narrow Zustand subscriptions, cache tool activities, and index tool renderers (#107) ([4924e918](https://github.com/whatevertogo/astrcodey/commit/4924e918fec849d2230ee0f72c91c3910d3dc5a5))
- **cli**: Decouple TUI spinner ticks, stream Markdown incrementally, and remove wrap allocations (#104) ([a1a711e9](https://github.com/whatevertogo/astrcodey/commit/a1a711e9036bf3e5e83b3d706e88cd57e35aa48b))
- **frontend**: Eliminate O(N*M) delta array copies, optimize timeline paging, markdown split, and SSE scan (#106) ([fff3d1c1](https://github.com/whatevertogo/astrcodey/commit/fff3d1c1d0267230962f26f26cca9ae24dc7c1ad))
- **extensions**: Eliminate redundant workspace file reads and reuse grep read buffer (#103) ([75cb4f30](https://github.com/whatevertogo/astrcodey/commit/75cb4f3007020a51e16f132e318ba23beda106f0))
- **server,runtime,ai**: Cache strict tool schemas, zero-reparse latest timeline, parallelize git changes (#105) ([b0b3210b](https://github.com/whatevertogo/astrcodey/commit/b0b3210b344ec35288ec272b9a7dab548de5340f))
- **core,context,projection**: Zero-copy compaction prefix, fast transcript normalization, and lean replay (#100) ([7f918709](https://github.com/whatevertogo/astrcodey/commit/7f918709d9b0db4dc343f05b5906bcbebf62280c))
- **storage**: Seekable zstd tool artifacts and zero-copy hardlink blob fork (#98) ([fd1756b4](https://github.com/whatevertogo/astrcodey/commit/fd1756b453739a1d8014780d2bd6ab366ebd1fed))
- **storage**: Eliminate O(N) subagent walk on session create and prioritize root lookups (#97) ([9c6c3f66](https://github.com/whatevertogo/astrcodey/commit/9c6c3f669ca57536f463bdd630ef964439400178))

### 📝 Other

- Update README.md ([ad5623bb](https://github.com/whatevertogo/astrcodey/commit/ad5623bb404f3d8cf65d6cc46f4cd1064ac9c390))

## [0.5.1] - 2026-12-12

### 🐛 Bug Fixes

- **desktop,extensions,frontend**: 补齐桌面端 CSP、清理失效插件重载按钮并修复 CI 阻塞 ([8cd223d7](https://github.com/whatevertogo/astrcodey/commit/8cd223d729df19c73ea8c8d631b8ffba6b71e60a))
- **dependencies**: Downgrade tokio-tungstenite to 0.29.0 and update zstd to disable default features ([3983cb07](https://github.com/whatevertogo/astrcodey/commit/3983cb0787e700ac53196df77f8d74038bc97db7))

## [0.5.0] - 2026-12-12

### ✨ Features

- [**breaking**] 贯通消息锚点与会话删除钩子、瘦身自定义事件并新增频道消息服务 ([fdf8be28](https://github.com/whatevertogo/astrcodey/commit/fdf8be28b1ec23bb2b98a0b3f4997df5e20a0619))
- **daemon,tray**: Implement daemon reconnect event handling and notify frontend ([1e1a0355](https://github.com/whatevertogo/astrcodey/commit/1e1a035567ad6ccbeba5c13e42f5f1c919cc8ecd))
- **daemon,server,cli,desktop,frontend**: 引入共享后台服务与多客户端连接租约 ([92ece8f1](https://github.com/whatevertogo/astrcodey/commit/92ece8f16b10ec3bcfeddf5aff8d786510622057))
- **workspace,workbench,automation,frontend**: 构建三栏暗色 IDE 工作台、工作区读写与定时任务扩展 (#91) ([a530b9fd](https://github.com/whatevertogo/astrcodey/commit/a530b9fdecf5b858a270f4c473da0e834c3933fc))
- Revamp README_CN.md to enhance clarity and detail on Personal AI Agent capabilities ([a58c4ba0](https://github.com/whatevertogo/astrcodey/commit/a58c4ba05ae3e5bdfdd4370a4e8f27ab7108a385))

### 🐛 Bug Fixes

- 加固全栈安全边界并修复核心运行时、扩展、前端与 SDK 缺陷 ([b7835377](https://github.com/whatevertogo/astrcodey/commit/b7835377378955a4ee3f7dda23939a3d5f613369))
- **core**: 保证 path_to_access_string 在 Unix 上对 UNC 前缀幂等 ([2397e0fc](https://github.com/whatevertogo/astrcodey/commit/2397e0fcc504bb47d16a0c4c9f77109d3bfcb502))
- **core**: 防止 Unix 平台将 UNC 前缀路径误匹配为 POSIX 绝对路径 ([957eab4d](https://github.com/whatevertogo/astrcodey/commit/957eab4d211b400afd8d4c93fa9975ed0edc9c61))
- **session-projection**: 对齐尾部未结算工具调用校验并消除摘要投影深拷贝 ([9f09c7fb](https://github.com/whatevertogo/astrcodey/commit/9f09c7fbe2281e0166b956f4f5978ba8e71aaaae))

### ⚡ Performance

- **ai**: 将全部 Provider SSE 解析器改造为零 Value 树借用反序列化并预计算连接状态 ([2256d49c](https://github.com/whatevertogo/astrcodey/commit/2256d49c50bd32aded1aab1b78bd2f04b8facf6c))
- **session,context,core**: 消除会话热路径读模型 COW 克隆与重复全历史归一化 (#90) ([74e9bc31](https://github.com/whatevertogo/astrcodey/commit/74e9bc315ea967dfbd12156215cf479647a56f2c))

### ♻️ Refactoring

- [**breaking**] 移除 ask-user 扩展与全栈自定义事件体系并保留 Plan 主动提问引导 ([a5726088](https://github.com/whatevertogo/astrcodey/commit/a5726088363a4f0f8a93b03fce5ac337776bc24c))
- **python-sdk**: 通过 Mixin 与共享校验辅助精简 S5R Worker 与 Host 客户端 ([ee7ff535](https://github.com/whatevertogo/astrcodey/commit/ee7ff535ed940c0ef64e88c0583d68969d73032f))
- **frontend**: 精简组件、状态管理与服务层代码并优化渲染与增量更新 ([b7511834](https://github.com/whatevertogo/astrcodey/commit/b7511834feec23560ca8c0074bd039fd85a59f8f))
- **session,runtime,server,cli,eval,desktop**: 精简核心运行时、服务端、终端与桌面壳重复逻辑 ([efa73359](https://github.com/whatevertogo/astrcodey/commit/efa73359812e43e11068c5fc2e538bdf178b9f93))
- **extensions**: 精简内置扩展插件实现并优化记忆与检索热路径 ([f1667b92](https://github.com/whatevertogo/astrcodey/commit/f1667b9249820f024b8ad4fcaebe7f3a867df280))
- **core,ai,storage,s5r,extensions**: 精简基础层、AI、存储与扩展宿主实现并优化热路径 ([e0f2368f](https://github.com/whatevertogo/astrcodey/commit/e0f2368f4829129df67251d9551d1225ee740844))
- Rename ConversationSnapshotResponseDto to ConversationStateResponseDto and update related code ([f58897cf](https://github.com/whatevertogo/astrcodey/commit/f58897cfcac1c4186ce0457e7b224982dee4b96d))

### 📝 Other

- Clean ([daec4893](https://github.com/whatevertogo/astrcodey/commit/daec4893cdcf5caa0ba218117cced700b8482f4e))

## [0.4.1] - 2026-12-07

### ✨ Features

- **cli**: Rewrite TUI with Grok-style full-screen interactive pager (#88) ([fdc75ba9](https://github.com/whatevertogo/astrcodey/commit/fdc75ba9ba7344822e9e4a3c8393816bf808d841))
- **server,acp**: 在 HTTP 服务暴露 WebSocket ACP 并开放 ACP v1 完整稳定能力面 (#84) ([16e781c9](https://github.com/whatevertogo/astrcodey/commit/16e781c9196426ee6478c20ac0389e4b22c35c68))

### 🐛 Bug Fixes

- **deps**: Upgrade serde_json to 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650 ([e16101ac](https://github.com/whatevertogo/astrcodey/commit/e16101ac992a824f4749e4143fdd974b63b32f94))
- **server**: Resync SQLite timeline from start after corruption rebuild on suffix chunks (#87) ([f55594bc](https://github.com/whatevertogo/astrcodey/commit/f55594bc1f7b4907a9e8908c6853b0eb064f818f))

### ⚡ Performance

- Reduce hot-path copies, clones, and serialization across workspace (#86) ([e7a92f2f](https://github.com/whatevertogo/astrcodey/commit/e7a92f2f59f6d86bfff8397c2cea105ffe6c4ca7))

## [0.4.0] - 2026-12-07

### ✨ Features

- **agent,context,coding,lsp**: 落地 Phase 1/2 Agent 能力升级与真实进程 E2E 验证 ([b99d3c80](https://github.com/whatevertogo/astrcodey/commit/b99d3c80e5fd74cb61e87ab4664413a1aa557584))
- **eval,storage,ci**: 移植 DeepSeek Harness 内部性能评测套件并接入 CI ([1fc97d2f](https://github.com/whatevertogo/astrcodey/commit/1fc97d2f44116353fd507fb0c464057206e401de))
- **storage,session,server**: [**breaking**] 升级事件格式 v3、外置会话 Blob 并落地 SQLite 物化 Timeline (#81) ([1183f50a](https://github.com/whatevertogo/astrcodey/commit/1183f50a13d0ec046b0aeb72a7b2c278d4b26fd8))
- **memory,channels**: 重构多用户持久化记忆底座、双路线 Embedding 与 WebUI 控制台 (#79) ([d8db83da](https://github.com/whatevertogo/astrcodey/commit/d8db83da9505d0fa61d408686c1c1cd3b6a39a0f))
- **python-sdk**: 支持 Provider 改写链、错误恢复与 UserMessageEnvelope 钩子 ([e46de041](https://github.com/whatevertogo/astrcodey/commit/e46de041e7455bac9bb6ed0f52f045f8cc5ac389))
- **hooks,session,s5r**: 实现 Provider 请求改写链、错误恢复与 S5R 钩子对齐 ([5e581367](https://github.com/whatevertogo/astrcodey/commit/5e5813677aa13e0ec0f8388c74c251c3024d67fa))
- **runtime,session**: 补齐子 Agent 生命周期钩子元数据 ([d9a63e3a](https://github.com/whatevertogo/astrcodey/commit/d9a63e3a858bb6349ec99f9ac2617397b5239196))
- **shell,permission**: 优化 Shell 环境继承、扩展 shell_poll 控制闭环并引入命令级细粒度审批 ([756c88d0](https://github.com/whatevertogo/astrcodey/commit/756c88d0bb6e47b267a13e69531f6b20b3ee4163))
- **extensions,workbench**: 下沉插件 Web API 与配置工作台并支持 S5R config_api_v1 ([3edeec7f](https://github.com/whatevertogo/astrcodey/commit/3edeec7f03f4c1c73c5f3c4957e9ceffa7a29aad))
- **server,storage**: 统一会话目录分页诊断契约并接入 HTTP 检索接口 ([203ff4c6](https://github.com/whatevertogo/astrcodey/commit/203ff4c6855ce47a968da738566e4f30cf59cca8))
- **storage**: 为会话事件日志引入可重建 SQLite WAL 与 FTS5 派生索引 ([7adabeb2](https://github.com/whatevertogo/astrcodey/commit/7adabeb2627307b7a67251b7eb18a9fe69dc915e))
- **settings,provider**: 借鉴 AstrBot 重构模型与提供商双栏工作台并支持多模型管理与远端拉取 (#71) ([a3920db4](https://github.com/whatevertogo/astrcodey/commit/a3920db4a7fdfbd34f89c8a862bc3bbfb8eac1b9))
- **channels,workbench**: 引入多通道内核、沙箱插件 Webview 工作台与工作区导航优化 (#69) ([c05a27fc](https://github.com/whatevertogo/astrcodey/commit/c05a27fced5795a4c7636dba47cb32dac343c97b))

### 🐛 Bug Fixes

- **tests**: Restore missing LlmRole import and clean unused test imports/clippy warnings ([a22c5e99](https://github.com/whatevertogo/astrcodey/commit/a22c5e995ef0a0443f4e391fa3876b27785c120d))
- **eval**: Linux 下优先用 /proc/self/status VmHWM 统计子进程真实 Peak RSS，避免 fork+execve 继承父进程水位 ([3e267932](https://github.com/whatevertogo/astrcodey/commit/3e26793227f64113b985d2767f2a5a5fd4f4ff57))
- **eval**: 将 800 轮续跑基准的 mock context_limit 提升至 16M，避免首轮触发反应式压缩 ([389d4f32](https://github.com/whatevertogo/astrcodey/commit/389d4f32ff4e94ad667858b27f9c0869e65662cd))
- **ci**: 前端基准 job 运行前创建 target 目录并静默 npm 输出 ([ac70941b](https://github.com/whatevertogo/astrcodey/commit/ac70941b286960be58531aeeaf05ba9b6c8875f1))
- **context,session,extensions,eval**: 修复单轮 compact 死锁、截断工具调用、文件编辑与评测指标 ([4617a008](https://github.com/whatevertogo/astrcodey/commit/4617a0081edd67063cfe9a837393c53cb7d7363e))
- **web-tools**: Preserve redirect metadata in fetch cache (#77) ([e6e3101e](https://github.com/whatevertogo/astrcodey/commit/e6e3101e391a566affa1f5864fb063e00cb9e2a6))

### ⚡ Performance

- **cli**: Build_panel 复用已缓存的 app.content_width，消除每帧终端尺寸查询 ([e0a70e22](https://github.com/whatevertogo/astrcodey/commit/e0a70e221abaf94151130af4adace8b00e29c4e0))
- **eval,cli,frontend,ci**: 补齐夜间 Real-API CI、TUI/前端渲染压测、800 轮冷恢复与 2 核对照 ([3822323f](https://github.com/whatevertogo/astrcodey/commit/3822323fe1bcd57326ba965e6107af30d9780065))
- **eval,frontend,ci**: 引入子进程隔离、不变量门禁、Blob/重连赛道与 CI 单次重试 ([8cf1e486](https://github.com/whatevertogo/astrcodey/commit/8cf1e48671cfa55f4d459b97905fe03f82605cfd))
- **server,extensions,storage**: SQLite WAL 读写分离、扩展配置收口与冷产物 zstd 压缩 (#82) ([ba88b0c2](https://github.com/whatevertogo/astrcodey/commit/ba88b0c22841cb999b5d80dfd7df8108ad43d557))
- **ai,context,session**: 优化 LLM Prompt Cache 命中率与缓存断点策略 (#78) ([a6fcae52](https://github.com/whatevertogo/astrcodey/commit/a6fcae520ad27012307df0086085c702ae056372))
- **storage**: 优化存储热路径、清理冗余转发并修复 Windows NTFS 持久写问题 (#70) ([55ec2665](https://github.com/whatevertogo/astrcodey/commit/55ec2665a74281a211f59e5e6a8e39e962aa2e59))

### ♻️ Refactoring

- **extensions,runtime,cli**: 拆分 ask-user/mode 扩展并收口宿主内置会话命令 ([e51401a4](https://github.com/whatevertogo/astrcodey/commit/e51401a4f48b59a0381ca5b16ad0a00fc9f8f7a9))
- **tests**: Replace AtomicUsize with Mutex for remaining continuations in LifecycleTimelineHooks ([7fd4a29e](https://github.com/whatevertogo/astrcodey/commit/7fd4a29e8af1d5ca19d9e6956171ec0114f17eab))
- **runtime,core**: 修复错误语义误吞与 UTF-8 截断并清理冗余接口 ([9eea9b2c](https://github.com/whatevertogo/astrcodey/commit/9eea9b2cf91cbeda87adff8f66a5e5f0a0842630))
- **runtime,server,s5r**: 统一调度器装配并收窄剩余内部可见性 ([2875a640](https://github.com/whatevertogo/astrcodey/commit/2875a640e4f599d66ad360800da3c0e63f72a896))
- **session,runtime,server,cli**: 精简会话与运行时状态机、清理冗余协议 DTO 并统一前端与终端入口 ([08254ff1](https://github.com/whatevertogo/astrcodey/commit/08254ff182f4e21bdbbc59597442c0d3a0308f70))
- **extension,s5r**: 统一扩展 SDK 契约、宏化 S5R 路由并拆分宿主会话路由 ([ebf8bf4c](https://github.com/whatevertogo/astrcodey/commit/ebf8bf4c88cd308d4fe038ce3d0f7f9e98da9b57))
- **core,storage,ai**: 下沉共享原语、提取 SSE 流传输并收敛存储与投影边界 ([29c1e92a](https://github.com/whatevertogo/astrcodey/commit/29c1e92aef0393ab33d57fb87464abab875df4ad))
- **session,hooks**: 加固权限与工具管线、扩展生命周期 Hook 并精简结构与测试 ([478163d0](https://github.com/whatevertogo/astrcodey/commit/478163d068ad25006bdf001782432d2a587669df))
- **docs**: Update modification guidelines for clarity and focus on minimal changes ([4c5b612c](https://github.com/whatevertogo/astrcodey/commit/4c5b612ce8dc5cc43aefa47d8ec7e7b888d2afdd))
- **storage**: 将会话事件日志重构为 SWMR 无锁快照读与独占写句柄模型 ([1608a356](https://github.com/whatevertogo/astrcodey/commit/1608a356c65593a8685e18d4266e09f61625bacc))
- **model,sdk**: Unify session-level model selection and upgrade plugin SDK DX (#72) ([c608c159](https://github.com/whatevertogo/astrcodey/commit/c608c159448ddb1265d27518d449c1adfaa74d97))
- **workspace**: 逐 Crate 清理冗余代码、收窄可见性并修复并发与解析缺陷 (#68) ([6b624eb5](https://github.com/whatevertogo/astrcodey/commit/6b624eb5479f21ee2495e30ecc2316f9724b5d82))

### 📝 Other

- Refactor session projection and related tests

- Removed snapshot methods from SessionReadModelProjection and SessionSummaryProjection.
- Updated tests to use into_model instead of snapshot for consistency.
- Cleaned up unused test cases and improved test coverage for session handling.
- Adjusted tool registry to use list_tool_snapshots instead of list_definitions.
- Removed redundant test methods and streamlined session repository tests.
- Enhanced event log tests by adding helper methods for replaying events.
- Removed unnecessary test cases from tool artifacts and session repo. ([27850830](https://github.com/whatevertogo/astrcodey/commit/2785083089e6a5f703c57a36448a9f055d166b51))
- Refactor event handling and remove stdio e2e tests

- Replace `send_notification` with `publish_event` in `http_routes.rs` to streamline event publishing.
- Remove the `stdio_e2e.rs` test file, which was an end-to-end integration test for stdio JSON-RPC communication.
- Update `turn_runner.rs` to improve hook handling by changing `emit_provider` to `notify_after_provider_response`.
- Modify hook implementations in `hooks_and_tool_pipeline.rs` and `provider_contribution_settlement.rs` to reflect the new notification method.
- Update documentation to clarify the purpose of various hooks and their registration.
- Adjust dependency checks in `check-deps.py` to reflect the removal of stdio JSON-RPC from the protocol gateway description. ([3d0e2056](https://github.com/whatevertogo/astrcodey/commit/3d0e205672932ef0498865242aa7c364d5e953c0))

## [0.3.21] - 2026-11-30

### ♻️ Refactoring

- **workspace**: 重整全仓 24-Crate 拓扑、拆解 SDK/Runtime 边界并落地深水区优化 (#67) ([586346e0](https://github.com/whatevertogo/astrcodey/commit/586346e0ed71f95fdd50369447d6d6f8804c2cb6))
- 全仓清理冗余代码、收敛共享原语并修复跨层状态与热路径问题 (#66) ([79829354](https://github.com/whatevertogo/astrcodey/commit/79829354fc6ea54902845bc90924012a724de418))

## [0.3.20] - 2026-11-23

### ✨ Features

- **settings**: 新增前端网络搜索配置页并支持 DeepSeek 搜索配置 ([f28f1347](https://github.com/whatevertogo/astrcodey/commit/f28f13471be076212789b02d82b07c36008ebea3))
- **web-search**: 支持 DeepSeek 官方网页搜索 API ([c194fa89](https://github.com/whatevertogo/astrcodey/commit/c194fa897f3f64c9d6ecd5d1e92408fca66f8dc5))

### 🐛 Bug Fixes

- **attachments**: 修复图片附件链路并按 Codex 策略归一化大图 (#65) ([455843e6](https://github.com/whatevertogo/astrcodey/commit/455843e69fec5f31485021065a1f940f14c83f99))
- **web-search**: 保留有效搜索结果并明确错误和计费提示 ([1aabffa2](https://github.com/whatevertogo/astrcodey/commit/1aabffa2db880613195ce3eefddb09e49722065c))
- **storage**: 校验结清会话摘要的完整性 ([7eeceed5](https://github.com/whatevertogo/astrcodey/commit/7eeceed53cf7356b73fdf34f3d2f47c030074051))

### ⚡ Performance

- **startup**: 跳过已结清会话的重复回放 ([654797b2](https://github.com/whatevertogo/astrcodey/commit/654797b2b8f235a3506d46a2c4b7f5b0e20c5fd2))

### ♻️ Refactoring

- **goal**: 按需投递目标续跑提示并完善暂停与预算记账 ([5f210f20](https://github.com/whatevertogo/astrcodey/commit/5f210f209a57e503670a3054b052309d7835b9ed))
- **deps**: 将时间处理迁至 Jiff 并移除活跃 chrono 依赖 ([f55551d1](https://github.com/whatevertogo/astrcodey/commit/f55551d1ba4013aed8f5ad111f58f10c68d3f59f))

## [0.3.19] - 2026-11-16

### 🐛 Bug Fixes

- 收紧 macOS 重启路径校验并修复安全审计 ([f26c1257](https://github.com/whatevertogo/astrcodey/commit/f26c1257c471dea6e307f79675f4ef8446df4174))
- 保留大工具输出头尾并修复 macOS 临时路径启动 ([d26557a6](https://github.com/whatevertogo/astrcodey/commit/d26557a687cc717484a5a71f45629cc698381038))
- **storage**: 显式释放会话文件锁 ([1836f77b](https://github.com/whatevertogo/astrcodey/commit/1836f77b4deeb50c3f201afed4a753c841f1c72b))
- **session**: 防止过期流式快照覆盖已结算消息 ([2ef5a4d2](https://github.com/whatevertogo/astrcodey/commit/2ef5a4d213c3d35e16028c1a5e57506c7684857f))
- **deps**: 升级 quinn-udp 修复 RUSTSEC-2026-0538 ([8cafa1f7](https://github.com/whatevertogo/astrcodey/commit/8cafa1f7416139c4811ace910528a9dfcd735774))
- **session**: 修复会话历史回放与旧日志提示 ([989c392b](https://github.com/whatevertogo/astrcodey/commit/989c392b448c020468c6facdd78165fc9dd02644))
- **deps**: 升级 rustix 修复 RUSTSEC-2026-0486 ([1fdfd4f8](https://github.com/whatevertogo/astrcodey/commit/1fdfd4f8d1e2fccef910f2b93c3b36d1df9aa57b))
- **shell**: 修复取消输出丢失与启动句柄泄漏 ([c205786d](https://github.com/whatevertogo/astrcodey/commit/c205786d96eb6572374edd267d78d34545b3f190))
- 完善 compact 锚点兼容性并升级安全依赖 ([bd23d3f2](https://github.com/whatevertogo/astrcodey/commit/bd23d3f2b326d06fb70dbae7364b2ef5d97f0bb9))
- **compaction**: 保留自动压缩与分叉会话的真实用量 ([3e29829f](https://github.com/whatevertogo/astrcodey/commit/3e29829f1c8f53c71de286eea9c56be477032902))
- **shell**: 分离等待预算与执行时限并统一轮询生命周期 ([2dab7359](https://github.com/whatevertogo/astrcodey/commit/2dab7359b35a63b32bb1b4c17a2697282f9b7f23))

### ⚡ Performance

- **session**: 优化深历史分页和前端流式增量 ([ba1c958f](https://github.com/whatevertogo/astrcodey/commit/ba1c958fe9581229caa96b799fe3a1fb6186dc19))
- **session**: 缩短近期事件回放与快照开销 ([7526818f](https://github.com/whatevertogo/astrcodey/commit/7526818fb6cc6d248bf25bac5e9b83d2bd97378e))

### ♻️ Refactoring

- **session**: [**breaking**] 统一会话事件与工具调用生命周期 ([a11f193b](https://github.com/whatevertogo/astrcodey/commit/a11f193b9db453a236260b31c0ceab65d4deda00))

## [0.3.18] - 2026-10-05

### 🐛 Bug Fixes

- 恢复 MCP 发现重试与零轮 fork 提示词刷新 ([dc708349](https://github.com/whatevertogo/astrcodey/commit/dc708349fcbb6b0c55fe77e398a116abf7e73df0))
- 修复新建项目等待并收敛运行时冗余 ([594c30b8](https://github.com/whatevertogo/astrcodey/commit/594c30b8cb88d113c88ed8f415cdd7f23dfe3a7a))
- **compaction**: 思考耗尽输出额度时自动压缩重试 ([05c6b33e](https://github.com/whatevertogo/astrcodey/commit/05c6b33ea7966b18715fc1cf17fd6d939674fbd1))

### ♻️ Refactoring

- 删除重复缓存转换与工具结果包装 ([f74af93e](https://github.com/whatevertogo/astrcodey/commit/f74af93eb1f5f6570d605d235599de7e3c17970d))

## [0.3.17] - 2026-09-28

### ✨ Features

- **extensions**: [**breaking**] 增加跨插件服务与声明式依赖 ([77d6e1ec](https://github.com/whatevertogo/astrcodey/commit/77d6e1ec5e828799684ad25ae4f6de6695d0a77d))

### 🐛 Bug Fixes

- **extensions**: 保持服务发布边界并隔离业务输入 ([dd2c7f3a](https://github.com/whatevertogo/astrcodey/commit/dd2c7f3ad76ca781bfaf595e05eb047b77d532c5))
- **extensions**: 补全 worker 作者接口并撤回过期阻塞声明 ([ad654e8c](https://github.com/whatevertogo/astrcodey/commit/ad654e8c881d3d796eba9a2431aba48502aac79c))
- **deps**: 升级 rustls 修复 RUSTSEC-2026-0285 ([0b6c0bd6](https://github.com/whatevertogo/astrcodey/commit/0b6c0bd6d450588853c4ce1dbb1b5d9d00d7224d))
- **ci**: S5r-conformance 改用 astrcode-s5r-runtime 包 ([9ce327f6](https://github.com/whatevertogo/astrcodey/commit/9ce327f609e120a99285622ad804176dfa033f2b))
- **ci**: Check-deps 补录 astrcode-paths 与 astrcode-s5r-runtime 分层 ([f76bac0d](https://github.com/whatevertogo/astrcodey/commit/f76bac0d0bc90aabf980b8794f26103091e9f97e))

### ♻️ Refactoring

- **extensions**: 收拢候选规划与退役资源交接 ([df54b834](https://github.com/whatevertogo/astrcodey/commit/df54b834797f26c11c3114184f2363d54e0245e2))

## [0.3.16] - 2026-08-24

### ✨ Features

- **worker**: Worker_prelude 再导出 WireErrorCode ([f898d51f](https://github.com/whatevertogo/astrcodey/commit/f898d51f2f9f14a7d6b88193d7eb5b3429cfb6d6))
- Introduce hook registration modifiers for tool hooks ([0cd77a17](https://github.com/whatevertogo/astrcodey/commit/0cd77a17e445e5408057db72bb7410a7ecbbcfc1))
- **worker**: Rust worker SDK 的 BackgroundHost 补 fork_root 委托 ([5386485e](https://github.com/whatevertogo/astrcodey/commit/5386485e5a3f36289799e2be2de00489c6c2bae3))
- **sdk**: Python SDK 同步 root 定制与 fork,并更新协议文档 ([c6fc33c6](https://github.com/whatevertogo/astrcodey/commit/c6fc33c698f12ceb44fa21a357609e9640a682dc))
- **extensions**: Root 会话创建支持定制字段并新增 session.root.fork ([a89282a4](https://github.com/whatevertogo/astrcodey/commit/a89282a4291bebfac0a6e76f819f5bd25d016ce5))
- **docs**: 添加请求改写链设计文档，定义统一链式原语及相关能力 ([8f3b1e9d](https://github.com/whatevertogo/astrcodey/commit/8f3b1e9d1b97c6762b388af72641eb54c0b88ff1))
- Add workspace_sensitive_paths capability and hook priority support ([79a273a3](https://github.com/whatevertogo/astrcodey/commit/79a273a338c27c317ab726f108bb531a21723c06))
- **sdk**: 补齐 Python SDK 的 HTTP route、shutdown hook 与 BackgroundHost ([52e584fd](https://github.com/whatevertogo/astrcodey/commit/52e584fd57d1cfa0b4b2337694622e3825b25223))
- **extensions**: 补齐后台驱动型扩展的宿主能力并新增类型化 hook 构造器 ([efbec865](https://github.com/whatevertogo/astrcodey/commit/efbec865c3137a5856aaf64d04e31af7579dc0e1))

### 🐛 Bug Fixes

- **sdk**: 补齐 SessionRootFork 的进程内类型化客户端覆盖并修测试构造 ([12e4eabb](https://github.com/whatevertogo/astrcodey/commit/12e4eabb4c9f9c92637a935e3cf7aec6e4ddc964))
- **extensions**: 跳过与全局目录相同 canonical 路径的项目扩展扫描 ([cb23e959](https://github.com/whatevertogo/astrcodey/commit/cb23e9591f4f4beff10b0c74702fbc1751e9c9b6))

### ♻️ Refactoring

- **log**: Astrcode-log 直接依赖 astrcode-paths 而非 astrcode-core ([c6b5777e](https://github.com/whatevertogo/astrcodey/commit/c6b5777e4c5708deeb6c75059109f8a21e5bf7ec))
- **session**: 谱系遍历与 session ID 校验移出 core 到各自消费方 ([fc57f5eb](https://github.com/whatevertogo/astrcodey/commit/fc57f5ebdbd47962c2d89000938445554ad3dc5c))
- **server**: 配置解析与厂商预设目录迁入 server config_manager ([d54bd3af](https://github.com/whatevertogo/astrcodey/commit/d54bd3af82126a8e5c0ccc1b71a30d1d2f887dc2))
- **core**: 扩展共享原语下沉到 astrcode-core,SDK 保留 re-export ([32a28daf](https://github.com/whatevertogo/astrcodey/commit/32a28daf7367335862c937b99b477880a4233530))
- **context**: Token 估算模块从 core 迁到 astrcode-context ([36449517](https://github.com/whatevertogo/astrcodey/commit/36449517258942e2637d036d84effae2d646022d))
- **sdk**: 收窄 SDK 作者面,wire DTO 走单一来源 ([7a0470a4](https://github.com/whatevertogo/astrcodey/commit/7a0470a48b36067da2e2bdce4ffdea0d13f26451))
- **s5r**: S5R peer 运行时下沉为独立 astrcode-s5r-runtime crate ([2cf1cd4c](https://github.com/whatevertogo/astrcodey/commit/2cf1cd4c3aa5b683ba622fffb0f728bc72e0b79a))
- **paths**: 引入 astrcode-paths 进程级路径原语 crate ([0f24c2c8](https://github.com/whatevertogo/astrcodey/commit/0f24c2c8fb887c2619cd1a31d8e9fd29ca644f92))
- **commands**: [**breaking**] 统一斜杠命令契约与分发链路 ([feeb6f18](https://github.com/whatevertogo/astrcodey/commit/feeb6f184e2546785ee2d4b726467cb6e4fcb512))
- **sdk**: Host_operations 收拢为 worker 侧单拷贝 ([dc74a3a8](https://github.com/whatevertogo/astrcodey/commit/dc74a3a82e3b29112ee39e97d171fe168e61f759))
- **sdk**: 收敛 dispose_root 的重复调用-校验逻辑 ([054b0fae](https://github.com/whatevertogo/astrcodey/commit/054b0faede7d77751227a810553241fe5f7f7950))
- **ai**: 收敛 LLM 传输层重复实现与 crate 内部可见性 ([2834d48b](https://github.com/whatevertogo/astrcodey/commit/2834d48b005abb3368ea24c3c12b41c36d264f86))

### 📝 Other

- Remove outdated performance baseline documentation for astrcode-storage. The document included benchmark results and analysis from Phase 0 and Phase 1, which are no longer relevant. Future measurements and conclusions regarding snapshot recovery and performance optimizations will be documented separately. ([b5a7e7b6](https://github.com/whatevertogo/astrcodey/commit/b5a7e7b678bb561629432520205e7cafdd22f218))

## [0.3.15] - 2026-08-17

### ✨ Features

- 优化持久化文件写入逻辑，使用独立临时文件以支持并发替换 ([57d031ce](https://github.com/whatevertogo/astrcodey/commit/57d031ce332406d4265d1a74bfb3affa7df89135))
- Refine provider normalization logic for tool entries during execution ([3ad9e094](https://github.com/whatevertogo/astrcodey/commit/3ad9e09495f10491e2cf1a17cf2fdd2f09bdb9eb))
- Enhance message list handling with pagination and action block management ([3b47e4d3](https://github.com/whatevertogo/astrcodey/commit/3b47e4d33f588c146a29f5ee167b6136630d3f56))
- Optimize event handling and transcript management in streaming ([a979d4ce](https://github.com/whatevertogo/astrcodey/commit/a979d4ce433feebf30e0bfed7aedfde72f2b655a))
- Implement conversation timeline with pagination and state management ([5ecb6e69](https://github.com/whatevertogo/astrcodey/commit/5ecb6e6927e10c76e1d4780ba5806c6ae238faee))
- **storage**: Add performance baseline documentation for astrcode-storage ([befaee17](https://github.com/whatevertogo/astrcodey/commit/befaee172f05bc8cb1b205c2b4bd481ec8a2cc57))
- Introduce per-tool execution timeout policy ([327e955c](https://github.com/whatevertogo/astrcodey/commit/327e955ca52961ce54b783e5e726bb900fd1ecb4))
- Update cold open benchmark to support multiple event counts ([8b712a9f](https://github.com/whatevertogo/astrcodey/commit/8b712a9f3b128786b87961e94264ae6e65961f2f))
- Implement session ownership lease and session projection ([a20a7d65](https://github.com/whatevertogo/astrcodey/commit/a20a7d65a183579d293cbcbc492809029fe1413a))
- Final cleanliness pass for PR #47 ([275fea1e](https://github.com/whatevertogo/astrcodey/commit/275fea1e7ac648bb88868cd71457e963b50e5be5))
- **tests**: Enhance extension integration tests with planning context and resource lease ([c9c07e58](https://github.com/whatevertogo/astrcodey/commit/c9c07e58ef4f2ab4e300f808b1fbcdfa9d031c6d))
- Add S5R Phase-0 cleanliness audit documentation ([674e7a14](https://github.com/whatevertogo/astrcodey/commit/674e7a1437b69be189bce2c9043d744f5d464a04))
- Enhance early tool execution and session management ([64b7bcc7](https://github.com/whatevertogo/astrcodey/commit/64b7bcc7b2f4a851d4ca1b68697f997ff8a0a2a6))
- 更新 DurableEventPayload 的序列化逻辑以兼容旧日志格式 ([08f18eb0](https://github.com/whatevertogo/astrcodey/commit/08f18eb049af830c5cd08fbcdd4457e329c5c364))
- 更新 CustomEventConsumerStatus 和 DTO，调整 quarantined_events 类型为 u64 ([600a907c](https://github.com/whatevertogo/astrcodey/commit/600a907c2fa64c033d38bddb7448bc4d2f40ba3c))
- 更新 S5R 3.0 协议，添加效果常量并优化文档 ([93b5a09d](https://github.com/whatevertogo/astrcodey/commit/93b5a09d407637cf8b1cb7730731cdbe96b3c7e6))
- Update extension protocol to S5R 3.0 and improve documentation ([e2fd26a4](https://github.com/whatevertogo/astrcodey/commit/e2fd26a407c5587b9fdb37855929e01ac843d282))
- Introduce event consumer state management and custom event handling ([24b75dc3](https://github.com/whatevertogo/astrcodey/commit/24b75dc3331653394d4d54135d9b17c46b835a6c))
- Enhance event emission system with new EventPublishReceipt and error handling ([d7795ff1](https://github.com/whatevertogo/astrcodey/commit/d7795ff1cca5252e3de1bf19b6bbb63f4c6f56e5))

### 🐛 Bug Fixes

- Update parameter type for extension command context and request handling ([d5ccdc87](https://github.com/whatevertogo/astrcodey/commit/d5ccdc87c5bda41fab5601f555ad7e866c501f57))
- **extensions**: Harden S5R lifecycle and clarify ownership ([5a0ece23](https://github.com/whatevertogo/astrcodey/commit/5a0ece23216f2321a32e64d61f84eacf94420f9e))
- **extensions**: 收紧 S5R 运行时边界 ([86c0dffc](https://github.com/whatevertogo/astrcodey/commit/86c0dffc77508c1039365d5cdbe5d3f955123418))
- 修正持久化自定义事件处理中的变量命名 ([ddd4c19a](https://github.com/whatevertogo/astrcodey/commit/ddd4c19af2140d044db713617a47220ab50c99db))

### ♻️ Refactoring

- [**breaking**] 收敛跨模块重复实现与遗留契约 ([1a951cfd](https://github.com/whatevertogo/astrcodey/commit/1a951cfdf1e9e81de04818398439db35a46686d5))
- Rename SessionEventPublisher to SessionEventSink and update related documentation ([9919f897](https://github.com/whatevertogo/astrcodey/commit/9919f8977c55e0754447b96b172338d53093d0b2))
- **extensions**: 收敛作者契约与宿主分发 ([f5d4da30](https://github.com/whatevertogo/astrcodey/commit/f5d4da3025e74a14d3f9f2cb6f13402b05693991))
- **extensions**: 移除 host 能力 JSON Schema 发布 ([abbac3c6](https://github.com/whatevertogo/astrcodey/commit/abbac3c670a9afc0c10a8f9655a9a90242461cb4))
- **wire**: 统一跨线缆错误码为单点定义的 WireErrorCode ([0bf9dda4](https://github.com/whatevertogo/astrcodey/commit/0bf9dda43cabe43cd2b9be23c57087312215c872))
- **extensions**: 统一宿主线缆契约与运行时边界 ([50c599df](https://github.com/whatevertogo/astrcodey/commit/50c599dfe73ffe367546382d93b6d7c19adf44e8))
- **extensions**: [**breaking**] 统一扩展作者接口与宿主能力 ([64635f22](https://github.com/whatevertogo/astrcodey/commit/64635f22df8cb85e6d6d73d71fef35fade5bf897))

### 📝 Other

- Add extension gap analysis document comparing astrcodey and deepseek-harness capabilities

This document provides a detailed analysis of the capabilities of astrcodey and deepseek-harness, identifying gaps and areas for improvement. It categorizes the findings into priority groups and offers a roadmap for addressing the identified gaps. ([395437ca](https://github.com/whatevertogo/astrcodey/commit/395437ca30d57d048e0626bb86e0b770e0025c96))
- Add in-memory transport and comprehensive tests for frame handling and handshake protocol

- Implemented `MemoryTransport` for in-memory full-duplex communication in tests.
- Created `test_frames.py` to validate frame encoding, decoding, and error handling.
- Developed `test_handshake.py` to test handshake and feature negotiation using `MemoryTransport`.
- Added `test_worker.py` for tool execution, command handling, and conformance tests.
- Included various test cases for error handling, unsupported features, and context management. ([6a5036ce](https://github.com/whatevertogo/astrcodey/commit/6a5036cef0174d3c32840db8757ec5632f2d88c1))
- Refactor LlmMessage handling to use Arc for shared ownership

- Updated LlmRequest and related structures to use Vec<Arc<LlmMessage>> instead of Vec<LlmMessage> for efficient message sharing.
- Modified various functions and tests to accommodate the new Arc type, ensuring zero-copy access to messages.
- Removed deprecated message accessors and adjusted serialization/deserialization processes to maintain compatibility.
- Enhanced performance by reducing unnecessary cloning of messages across the codebase. ([564a9fbb](https://github.com/whatevertogo/astrcodey/commit/564a9fbb89e4b44d5612fde882074eb6645b26e1))
- Refactor session storage and message handling for improved performance

- Updated `turn_stages.rs` to use `Arc<LlmMessage>` for shared message ownership, reducing unnecessary cloning.
- Modified tests in `compact_persist_conflict.rs` and `ssot_turn_history.rs` to accommodate changes in message handling.
- Removed snapshot management from `in_memory.rs` and related tests, streamlining session state management.
- Cleaned up `Cargo.toml` and documentation to reflect the removal of snapshot functionality.
- Enhanced `session_repo` to eliminate checkpointing, focusing on event replay for session recovery.
- Updated architecture documentation to clarify the new session persistence model without snapshots.
- Introduced a new design document for zero-copy sharing of `LlmMessage` to optimize memory usage during message processing. ([fe1756d2](https://github.com/whatevertogo/astrcodey/commit/fe1756d21208fa9ba921eb0ac73ec23fe29ef593))
- Clean ([0b0461d9](https://github.com/whatevertogo/astrcodey/commit/0b0461d9fe5065bc2461a2a86b800c29967c17b8))
- All ([808f0ad8](https://github.com/whatevertogo/astrcodey/commit/808f0ad81abb0dddb5c9be5d1bf53328dfb2c4c2))
- Clean ([df671e21](https://github.com/whatevertogo/astrcodey/commit/df671e21859a0ce0cbed09e8d2f8b0290c2a0b2d))
- Better ([5851e2de](https://github.com/whatevertogo/astrcodey/commit/5851e2defad31e34585ea22bf415f139c39a5a1a))
- Update AstrCodey runtime and extension integration ([3c0cbf39](https://github.com/whatevertogo/astrcodey/commit/3c0cbf394ba491a0f9fdcd7127fe13ab71d1f189))
- Merge remote-tracking branch 'origin/whatevertogo/s5r3-phase-0' into whatevertogo/s5r3-phase-0 ([ac05c2fb](https://github.com/whatevertogo/astrcodey/commit/ac05c2fbb121ce8741c7809ec9c1160131d127a9))
- Refactor and clean up extension worker and manifest handling

- Simplified hook registration logic in `HandlerRegistry`.
- Removed redundant metadata version parameters in `to_metadata_value` calls.
- Cleaned up imports and unused code in `extension_manifest.rs`.
- Consolidated error handling and mapping in `host_router` and `wire` modules.
- Improved LLM invocation handling by streamlining event processing.
- Removed deprecated handler validation logic in session support.
- Updated S5R protocol documentation to reflect changes in handler catalog and feature negotiation.
- Enhanced error mapping consistency across various domain errors. ([9c1ed550](https://github.com/whatevertogo/astrcodey/commit/9c1ed550d0af348d34f2e5c585e92027c7f94407))
- Refactor session context handling and tool execution

- Updated `manual_hook_context` to use `SharedTurnContext` for improved context management.
- Changed `tool_call_id` in `SpawnChildParams` to be optional, allowing for more flexible tool execution.
- Refactored system prompt building to utilize `RuntimeHookCallContext`, enhancing the integration of runtime context.
- Improved `SharedTurnContext` to support lifecycle events and idle compaction without an active turn pipeline.
- Enhanced tool execution context to capture session and turn details accurately during tool execution.
- Updated tests to ensure that the new context handling works as expected, including capturing hook calls and validating turn cancellations.
- Breaking change: Memory extension no longer reads from old data directories; new directory structure established for memory storage. ([3cddb7a0](https://github.com/whatevertogo/astrcodey/commit/3cddb7a037092d306fb13cd313ff9f480ed53850))

## [0.3.14] - 2026-08-10

### ✨ Features

- **extensions**: 支持回收会话查询与重新激活 ([0844d0f1](https://github.com/whatevertogo/astrcodey/commit/0844d0f16a72a9973dca2cbd6954dd026110bb5e))
- 添加 assistantRunCompletedReply 函数并更新相关组件以支持会话分叉功能 ([b1356b64](https://github.com/whatevertogo/astrcodey/commit/b1356b64bbc1a2deef7f24d0752fb0fd563279d7))
- **extensions**: 加固扩展运行时生命周期与并发调度 ([e7d2f781](https://github.com/whatevertogo/astrcodey/commit/e7d2f78118a3017cd798372b4aa9e3712e77bf7b))

### 🐛 Bug Fixes

- **llm**: 安全重试中断的流式响应 ([2b935f63](https://github.com/whatevertogo/astrcodey/commit/2b935f638cee942d6d3a0b8c2d31fd060c0d302c))
- Update rand import to use RngExt for improved functionality ([c5505ff6](https://github.com/whatevertogo/astrcodey/commit/c5505ff63f47b33e26934b36ae69beaf3bb58a2a))

## [0.3.13] - 2026-08-03

### ✨ Features

- **todos**: 更新 todo 写入工具描述，增加执行者决策指导 ([cd6a7a8f](https://github.com/whatevertogo/astrcodey/commit/cd6a7a8f111923b4bdeeae9b58668230f3712faa))
- **sdk**: 新增 write_file_atomic 与 DiscoveryCache 原语,消除插件重复实现 ([3a7126b2](https://github.com/whatevertogo/astrcodey/commit/3a7126b28126d8b4a557b55bc6d6647974e8a81e))
- 增强 ShellTool 输出，添加进程状态信息 ([b9972691](https://github.com/whatevertogo/astrcodey/commit/b9972691f9a85183eda525525f9cb5e12880e8cf))
- 添加字符裁剪功能并更新相关调用，优化文本处理 ([75f70bab](https://github.com/whatevertogo/astrcodey/commit/75f70bab2fb820bb2675ea19a13cf4d1e0fc5462))
- Add recap block to conversation structure and UI ([770df691](https://github.com/whatevertogo/astrcodey/commit/770df691021967a759de6c57296644b2b8f4aecb))
- 添加重发待处理消息功能，优化消息发送体验 ([430989f5](https://github.com/whatevertogo/astrcodey/commit/430989f5230cb631d4f6cc87219f71955ec2bcbf))
- Enhance ask-user extension with improved event handling and legacy support ([b8400f93](https://github.com/whatevertogo/astrcodey/commit/b8400f9336786f5434e3c838aab13cef394a5e00))
- Implement session command handling and error management ([22a9392d](https://github.com/whatevertogo/astrcodey/commit/22a9392d583bb5c18b8248b5ed0b94a29400def6))
- Enhance turn runner error handling and finalization structure ([1bcd4259](https://github.com/whatevertogo/astrcodey/commit/1bcd4259854f432a14ac5ae614f83b4858fa9302))
- Introduce SessionResourceStore for managing session resources ([a95091b8](https://github.com/whatevertogo/astrcodey/commit/a95091b8622a71fb924920c9387584c61c0fc544))
- **session-projection**: Add ForkSourceRef and enhance session handling ([1d977aab](https://github.com/whatevertogo/astrcodey/commit/1d977aabbf2cfc7bfa5b5ec3e0d09e1e1666eb69))
- Add serialization module for OpenAI wire format ([f97aaeb2](https://github.com/whatevertogo/astrcodey/commit/f97aaeb29aa6060bff5eb65d9739fc78683faba5))
- 优化会话流式体验并移除 Gemini 适配 ([d5099c81](https://github.com/whatevertogo/astrcodey/commit/d5099c81195abdef997413215dd88b8fe50eff9c))

### 🐛 Bug Fixes

- 移除过时的事件解析逻辑，增强对无效事件行的处理 ([e2e0287e](https://github.com/whatevertogo/astrcodey/commit/e2e0287e4c76d08d245d585b950538bef5a1bdca))
- 更新 TodoItem 接口以支持 executor、agentType 和 mode 字段 ([ab57316e](https://github.com/whatevertogo/astrcodey/commit/ab57316e3dfe1965ed384a0239a5e220853ab006))
- 补齐 askUser 恢复与安全边界 ([e9fb8c96](https://github.com/whatevertogo/astrcodey/commit/e9fb8c96cfcac110cf2f3079da00562cf1f15b3d))
- 保留复用 callId 的新问题 ([a5ae0c34](https://github.com/whatevertogo/astrcodey/commit/a5ae0c3405fda3c74c1c0dd682bb11c64b05c5e1))
- 补齐 askUser 轮询恢复边界 ([204ebf8c](https://github.com/whatevertogo/astrcodey/commit/204ebf8cbfcdf27a14056f3bdee736d8e1fe3cf4))
- 完善 askUser 全局恢复与敏感搜索审批 ([318bd007](https://github.com/whatevertogo/astrcodey/commit/318bd007c1545f876804f78334daca0a1ebfb652))
- 修复 askUser 冷启动恢复与敏感搜索审批 ([fe7b50a8](https://github.com/whatevertogo/astrcodey/commit/fe7b50a85e770cc5ff0975fde908f23956fe68f9))
- **server**: 避免重复发送当前会话 askUser 事件 ([243502ca](https://github.com/whatevertogo/astrcodey/commit/243502cabffd88bf3f7519912cc02ded64b73392))
- 修复 askUser 重连恢复与客户端事件丢失 ([7268d3ed](https://github.com/whatevertogo/astrcodey/commit/7268d3ed6a5a8a56ee483c668ea63c9b31954f88))
- **ask-user**: 修正跨会话状态与自动选择竞态 ([7aaaaab3](https://github.com/whatevertogo/astrcodey/commit/7aaaaab3168bb87aba2058864ecd898667df3bb4))
- **server**: 对齐 task_utils 门控与调用方,修复 dead_code ([e1feae30](https://github.com/whatevertogo/astrcodey/commit/e1feae30ed6a79515132787434eed2ace9b5f0f4))
- **session**: 补齐敏感文件 glob pattern,与 extensions 侧对齐 ([72754dd6](https://github.com/whatevertogo/astrcodey/commit/72754dd603b6d8e02f7fafff56767b408d0972eb))
- 修复多处静默吞错与错误可观测性 ([e2d191ac](https://github.com/whatevertogo/astrcodey/commit/e2d191acfe91c7b5873418863a2dd85ec93cc195))
- **ai**: 修复流式响应健壮性并收敛 strict tools 重复逻辑 ([fe14cc40](https://github.com/whatevertogo/astrcodey/commit/fe14cc401d56d457ba4da3e8e125e38091d8089d))
- **InputBar**: 修复 Enter 键事件处理以支持 WebKit 兼容性 ([67836bf1](https://github.com/whatevertogo/astrcodey/commit/67836bf161fc569ff4ad741a75b3a32dee762c39))
- **ci**: 修复 nightly clippy 的冗余 struct update ([c0df65e4](https://github.com/whatevertogo/astrcodey/commit/c0df65e4897d924acf346b4087548504dac1af6e))
- 修复 MarkdownContent 组件的渲染格式 ([4f8fe6d4](https://github.com/whatevertogo/astrcodey/commit/4f8fe6d4bde4c6a3252cd702ac908152c3d2f6e2))
- **server**: [**breaking**] Align prompt and session lifecycle boundaries ([826db261](https://github.com/whatevertogo/astrcodey/commit/826db2615516bf0815b55354c8e02460159ed2f5))
- **session**: Preserve runtime registration identity ([3ed7ea56](https://github.com/whatevertogo/astrcodey/commit/3ed7ea561ff9ac6528d4ea77ef937843b761695d))

### ♻️ Refactoring

- 删除死代码、收窄过宽 pub、合并 TUI 重复逻辑 ([dc8c5726](https://github.com/whatevertogo/astrcodey/commit/dc8c5726d21c1d536f1c38462fd8c67f564396e7))
- **session**: 修复压缩熔断器卡死并清理核心链路坏味道 ([cd44e8ac](https://github.com/whatevertogo/astrcodey/commit/cd44e8aca422933bf97c0fc8ec1833d62e573ac6))
- 移除工具调用状态中的错误状态，更新相关文档和类型定义 ([32b76437](https://github.com/whatevertogo/astrcodey/commit/32b764373513c10c8dc5716e43e6dac68371ff86))
- 更新工具调用状态处理，统一为完成状态 ([28cdd8a1](https://github.com/whatevertogo/astrcodey/commit/28cdd8a161229a994108c5348e7932ee0c44f788))
- 优化 SequencedLlmMessage 的构造方式，简化代码 ([394c7ed2](https://github.com/whatevertogo/astrcodey/commit/394c7ed2e4e300aadae80449fdc2249f678f4882))
- 重命名输出文本相关方法以提高可读性 ([cb2a0e8f](https://github.com/whatevertogo/astrcodey/commit/cb2a0e8f2ad4e153d33250d898e15b35eb2268d0))
- [**breaking**] 统一 thinking 配置体系并清理 session 冗余 ([31d3ccf4](https://github.com/whatevertogo/astrcodey/commit/31d3ccf4fd6abe33b23f8ad39bc87de56c21ab4b))
- Harden session runtime and extension boundaries ([69619dab](https://github.com/whatevertogo/astrcodey/commit/69619dab426cd0710a57d047ee8aa0e46016c2e7))
- Remove astrcode-support crate and migrate functionality ([d9d1b64c](https://github.com/whatevertogo/astrcodey/commit/d9d1b64c122021df11a2b4612fe167beb37a20f4))
- Consolidate compaction logic and remove unused components ([f90ead93](https://github.com/whatevertogo/astrcodey/commit/f90ead9327d58e0b56b1681ea0b1a11747b7f86a))
- **dependencies**: Update ts-rs features to suppress serde warnings ([4f24b4b5](https://github.com/whatevertogo/astrcodey/commit/4f24b4b5cfff2797ac625d49054f1c67ffed276d))
- **core**: Relocate thinking boundaries ([a244e66a](https://github.com/whatevertogo/astrcodey/commit/a244e66a8171dcf437890c724a1a0987be9613eb))
- **core**: Complete boundary cleanup ([6c3771bb](https://github.com/whatevertogo/astrcodey/commit/6c3771bbf567c57ae712e45eec18ca84ad53d26e))
- **ui**: Remove backend-driven UI contracts ([f0232c99](https://github.com/whatevertogo/astrcodey/commit/f0232c9921da5494a026eea2490b8dd12adc6d3b))
- **ask-user**: Make user interaction extension-owned ([c776f2e6](https://github.com/whatevertogo/astrcodey/commit/c776f2e6b6af8d26f140aeafc59a15edb46093c1))
- **tool**: Replace packs and metadata control signals ([f2f503bc](https://github.com/whatevertogo/astrcodey/commit/f2f503bca476c451ddc072a27b05075feb80d692))
- **extension**: Move extension contracts into sdk ([64f84de7](https://github.com/whatevertogo/astrcodey/commit/64f84de73004b7d16563ca3eccf9c7acae064e23))
- **projection**: Extract session projection and storage ports ([70dfb34b](https://github.com/whatevertogo/astrcodey/commit/70dfb34b27607768a5d505545eab085f7d00608a))
- **core**: 完善事件、存储与 LLM 契约拆分 ([ac4dff64](https://github.com/whatevertogo/astrcodey/commit/ac4dff64a8b9d72630dbfe564f24a178ddf84ce8))
- **core**: 移植 vbot-core 优点 Phase 1 — 契约层边界清理 ([6eaf33f5](https://github.com/whatevertogo/astrcodey/commit/6eaf33f56d12eab82a20fe4a985a9988e01e1789))
- **session**: 重命名会话参数以提高可读性 ([e4c5864c](https://github.com/whatevertogo/astrcodey/commit/e4c5864c1ecb2828fb5ca2be28ea823c428a73b5))

### 📝 Other

- Refactor tool deduplicator error handling and improve session error handling

- Simplified the `deduplication_error` function in `tool_deduplicator.rs` by removing the redundant `duplicate_call_id` parameter.
- Updated error handling in `turn_context.rs` to reference the correct `SessionError` type.
- Refactored `turn_publish.rs` to streamline error handling and improve readability.
- Enhanced `turn_runner.rs` by introducing a `StepHooks` struct for better context management during step execution.
- Improved session spawning functions in test utilities for better clarity and reusability.
- Added `is_retryable` method to `StorageError` in `error.rs` to facilitate retry logic for temporary IO failures. ([79dcfbbc](https://github.com/whatevertogo/astrcodey/commit/79dcfbbcc0d4b26d0963b8963567be3cdfa8ad65))
- ✨ feat(ask-user): 待回答问题移出折叠面板，直接展示在消息流中

askUser 问题原本嵌套在 ProcessSummary 和 ToolCallBlock 两层 details
折叠里，视觉上是不显眼的缩进小卡片。现将 pending 的 askUser 从
process 段提取出来，渲染为消息流中的高亮卡片（accent 边框），
完成后自然回到 process 折叠中显示结果。

frontend/src/components/Chat/AssistantRunMessage.tsx
- 新增 PendingAskUserPrompts：提取 pending askUser entries 到折叠外渲染

frontend/scripts/assistant-run-model.test.mjs
- 移除已删除的 'error' tool status 用例（上次清理 Error 状态的遗留，
  新契约下 'error' 不是合法状态） ([fd49a1a8](https://github.com/whatevertogo/astrcodey/commit/fd49a1a80a0bc48f21b5f86e62afad3d67909261))
- ✨ feat(ask-user): 跨会话可见 + 60s 自动选择推荐选项

修复 ask-user 在看其他会话时完全不可见的问题：pending/resolved
事件除会话流外广播到全局通知通道，桌面端任何会话都能收到并显示
跨会话提示条，点击可切换会话直接回答。同时支持模型标记推荐选项
（recommended），用户 60s 未响应时服务端自动选择推荐项，避免工具
挂起 300s 卡死。

crates/astrcode-extension-ask-user
- AskUserOption 新增 recommended 字段（schema/校验同步，多选与重复推荐被拒绝）
- registry 新增 auto_select_recommended：所有问题都有推荐时才自动选择，否则等待总超时
- execute 超时改为两段：60s 尝试自动选择，无推荐则禁用该分支继续等

crates/astrcode-protocol, astrcode-server
- ClientNotification 新增 AskUserEvent 变体，event bus 对 ask-user
  pending/resolved 额外广播到全局通道（server_event_bus）
- SSE notification_to_sse_items 转成既有 ExtensionEvent delta，前端零新增解析
- 新增跨会话广播测试；TUI 显式忽略该冗余通知（已走 all_notifications）

frontend
- AskUserCard：推荐选项徽标、60s 倒计时、autoSelected 完成态提示
- 新增 PendingAskUserBanner：其他会话的待回答问题横幅，点击切换会话 ([9236fde2](https://github.com/whatevertogo/astrcodey/commit/9236fde2a8e7257df2062ac95fd45e23788abbdd))
- Clean ([e8c7cc27](https://github.com/whatevertogo/astrcodey/commit/e8c7cc275f1ff3e9f294fc1bed4fafa2056e75ee))
- Clean ([11c1f724](https://github.com/whatevertogo/astrcodey/commit/11c1f724512d8af4a6709e8c88233318ce17f894))
- Clean ([c00a33df](https://github.com/whatevertogo/astrcodey/commit/c00a33dfbb0baa8be8772edb394f41813201eab9))
- Clean ([c722dc43](https://github.com/whatevertogo/astrcodey/commit/c722dc4303e92c57c7c21bd9f8990ecd934f9365))
- Clean ([6eb48c13](https://github.com/whatevertogo/astrcodey/commit/6eb48c13b9c9f8975026634f38140d0d85942193))
- Clean ([70827142](https://github.com/whatevertogo/astrcodey/commit/70827142c59f68557f9d4e083659025c0cabb7a7))
- Clean ([5df03d9b](https://github.com/whatevertogo/astrcodey/commit/5df03d9b70800bbd399d24907257c3384bc975bd))
- Clean ([b0407202](https://github.com/whatevertogo/astrcodey/commit/b04072024999f8434daf36dc650493c8de60fbe4))

## [0.3.12] - 2026-07-27

### ✨ Features

- **agent**: 允许 reviewer 使用 Bash 检查 ([efe8cd84](https://github.com/whatevertogo/astrcodey/commit/efe8cd8462244c1bb4ea66371952d53664181319))
- **extensions**: 类型化子会话编排与工具边界 ([e705ec20](https://github.com/whatevertogo/astrcodey/commit/e705ec2077a5c5c4354acd36a19b10c7d25b2e1e))
- 强化严格工具调用与真实 SWE-bench 评测 ([d233f92c](https://github.com/whatevertogo/astrcodey/commit/d233f92cd4395718bcc5657f7c6a5485d00ec316))

### 🐛 Bug Fixes

- **session**: 修复桌面端会话流恢复 ([4ae17094](https://github.com/whatevertogo/astrcodey/commit/4ae17094e31d85a36f25d0b29e7c31edfca8071c))
- **sdk**: 默认关闭扩展工具 strict ([1939f1ed](https://github.com/whatevertogo/astrcodey/commit/1939f1eda52a595e967ab3d9f03e86429edb4c87))
- **frontend**: 升级存在高危漏洞的传递依赖 ([7a61a764](https://github.com/whatevertogo/astrcodey/commit/7a61a764b73ad4afb440133d357ec0743b148d5e))

### ♻️ Refactoring

- **session**: 清理运行时边界并优化工具快照 ([93a95299](https://github.com/whatevertogo/astrcodey/commit/93a952997e9a7d618d025fe10781b5855974ec82))
- **agent**: 用 Markdown 声明内置工具边界 ([7440c161](https://github.com/whatevertogo/astrcodey/commit/7440c161988087ce16fb73bfba3253b4f828f209))
- **session**: [**breaking**] 重塑会话运行时与扩展边界 ([06f88f9e](https://github.com/whatevertogo/astrcodey/commit/06f88f9ef5060e524f0668af344eae03e0196606))

## [0.3.11] - 2026-07-20

### ✨ Features

- Add generated TypeScript types and update protocol handling ([852c8b2b](https://github.com/whatevertogo/astrcodey/commit/852c8b2b4a5ebcbea0a41bede3eac8766ab04341))
- **protocol**: 引入 DTO 类型以增强协议的灵活性和可扩展性 ([335e6108](https://github.com/whatevertogo/astrcodey/commit/335e61087b0c9e5d871c8157746e9ea2697a400a))
- **extensions**: 扩展宿主能力并强化会话运行时 (#38) ([5e7d02ef](https://github.com/whatevertogo/astrcodey/commit/5e7d02ef6f16d5c8d6f39647cb86432ab554cd18))
- **extensions**: 扩展宿主能力并强化会话运行时 ([6c313152](https://github.com/whatevertogo/astrcodey/commit/6c31315211e32efbbd21c0ed6dff223275ea49b0))

### ♻️ Refactoring

- **extensions**: 将 HostRouter 拆分为类型化能力组 (#39) ([2569cefa](https://github.com/whatevertogo/astrcodey/commit/2569cefa056cabc14c2575772fb0de9b3bcc7086))
- **extensions**: 将 HostRouter 拆分为类型化能力组 ([b0c0d955](https://github.com/whatevertogo/astrcodey/commit/b0c0d95596ce3a13282b6f75d4e498e73724fbd0))

### 📝 Other

- Clean the all code ([f1b8e24a](https://github.com/whatevertogo/astrcodey/commit/f1b8e24a3d85943c1e3525c9b0d037dfc845af37))
- 对齐 origin/main 提交历史 ([69f3d804](https://github.com/whatevertogo/astrcodey/commit/69f3d80443ae78953f1af019cdbd0eae987afa58))
- 合并 typed-host-router 到 main ([91d78b0a](https://github.com/whatevertogo/astrcodey/commit/91d78b0ad3dd63f50dccca25732f121289ca415c))

## [0.3.10] - 2026-07-13

### ✨ Features

- **agent**: 更新执行、探索和审查代理的描述，优化工作流程和使用场景 ([8bfe000b](https://github.com/whatevertogo/astrcodey/commit/8bfe000b0601a569364eb735f44d6e8b2779aaa3))
- **agent**: 更新 Agent 工具描述和参数，优化提示信息以提高决策质量 ([27dce170](https://github.com/whatevertogo/astrcodey/commit/27dce17044636c0cafe68ff29ed39bf5cd31b9f5))

## [0.3.9] - 2026-07-06

### ✨ Features

- **ui**: 更新组件样式以优化布局和用户体验 ([9912423c](https://github.com/whatevertogo/astrcodey/commit/9912423ce2f14af6acc0bd25109703178b678744))
- **ui**: 调整 InputBar 组件样式以改善布局和用户体验 ([8e2b25d8](https://github.com/whatevertogo/astrcodey/commit/8e2b25d808952a23eae023d9d40492cef259e686))
- **ui**: 使用 clamp 函数优化布局相关的 CSS 变量 ([16f934ae](https://github.com/whatevertogo/astrcodey/commit/16f934aee2e9329f02dc335af102448dc01c4742))
- **ui**: 更新顶部栏样式以支持侧边栏状态 ([0b800217](https://github.com/whatevertogo/astrcodey/commit/0b80021726c2945337a13238de5e45209a4da3e6))
- **ui**: 优化聊天过程折叠与自动滚动 ([1be94199](https://github.com/whatevertogo/astrcodey/commit/1be9419904aaebe3572d228f44aa37227e96e975))

### 📝 Other

- [codex] Default to unconfigured model state (#37)

* fix(config): default to unconfigured model state

Allow the default config to resolve without an active profile or model, using a shared unconfigured LLM placeholder so the app can open before provider setup. Remove the built-in default profiles from raw config defaults, allow removing the last configured profile, and update model/settings UI empty states plus documentation.

* style(ui): format settings page ([fc936c94](https://github.com/whatevertogo/astrcodey/commit/fc936c9472e5d9b5ce5317aaa6eb3b669d0a31f5))

## [0.3.8] - 2026-07-04

### ✨ Features

- **ui**: Polish settings and chat layout ([0b417d87](https://github.com/whatevertogo/astrcodey/commit/0b417d877d053aed8e77cbfdbcbf7cfc0ad3102d))
- Feat(provider): 更新 Zhipu 提供者配置，支持新旧编码端点
feat(resolve): 扩展已知环境变量键以支持 Zhipu 提供者
fix(settings): 修复设置页面以支持多个配置文件和提供者 ([eff360a7](https://github.com/whatevertogo/astrcodey/commit/eff360a77d9f9a3f2c170bd07e8e0be77b275053))
- **config**: 自动迁移旧 JSON 配置为 TOML 格式并保留备份 ([eacbbc33](https://github.com/whatevertogo/astrcodey/commit/eacbbc3307a5732b1162e9377cd0f39721f5c39e))
- **config**: 默认使用 TOML 配置 ([b44d823a](https://github.com/whatevertogo/astrcodey/commit/b44d823a6c35b843ffd8e88ab16748898d8a83d6))

### 📝 Other

- Add SWE-bench parquet loading and harness output ([1c22df66](https://github.com/whatevertogo/astrcodey/commit/1c22df66406590e35a495c9211e9520426f23b9a))

## [0.3.7] - 2026-07-02

### ✨ Features

- **host_router**: 添加子会话工具可见性策略支持 ([ddbcb768](https://github.com/whatevertogo/astrcodey/commit/ddbcb768d4e7cac5ec0410aac1d6687a9d3fadac))
- **eval**: 添加 SWE-bench 数据适配器以支持新的评测用例来源 ([ba11f734](https://github.com/whatevertogo/astrcodey/commit/ba11f73451c894e69adc7ce90df8bad86d320256))
- **provider**: 优化 Provider 配置体验 ([6be4f1e2](https://github.com/whatevertogo/astrcodey/commit/6be4f1e2516032b0ead4353365b64b040f030291))

### 🐛 Bug Fixes

- **store**: 添加错误处理以显示会话和命令刷新失败的提示信息 ([aae13941](https://github.com/whatevertogo/astrcodey/commit/aae13941a2e90848c2b2cc9c03e0b0ea547fc3f4))

### ♻️ Refactoring

- **storage**: 避免 session 目录并发访问导致缓存与持久化失效 ([aa3aab4a](https://github.com/whatevertogo/astrcodey/commit/aa3aab4a53d11496aa64fc11b76f165a6bb36abc))
- 更新 GitHub Actions 使用的 checkout 和 setup-node 版本 ([ddf13ef8](https://github.com/whatevertogo/astrcodey/commit/ddf13ef8960a08710168fe16484af2e8d3cc19ce))

## [0.3.6] - 2026-07-02

### ✨ Features

- **chat**: 优化聊天界面和输入框样式 ([d46f32b3](https://github.com/whatevertogo/astrcodey/commit/d46f32b34f7d43481b7c01d67f15021791754899))
- **snapshot**: 添加会话快照 DTO 投影实现 ([1ec20ce2](https://github.com/whatevertogo/astrcodey/commit/1ec20ce27c0b0e57d750afbbb919ccd9d0f4611b))
- **commands**: 支持会话命令调用与补全 ([1d941362](https://github.com/whatevertogo/astrcodey/commit/1d9413626e0fb499c8d2778d4089ae8c3f713b4b))

### 🐛 Bug Fixes

- **turn**: 使用 durable_error 方法处理 LLM 错误事件 ([f6321e15](https://github.com/whatevertogo/astrcodey/commit/f6321e155a3612d929fa031c1cf48c1925a9f0a8))

### ♻️ Refactoring

- **stream**: 优化会话流与聊天滚动的增量处理 ([582c102e](https://github.com/whatevertogo/astrcodey/commit/582c102e32a0f1d32615b03442ba3f66779b6541))
- **resolve**: 更新配置解析以支持新的提供商协议和能力结构 ([7965a7f1](https://github.com/whatevertogo/astrcodey/commit/7965a7f10d8820abd2cbb1241f8e56c01e76b07c))
- **MessageList**: 移除不必要的测量和流处理逻辑 ([886674e0](https://github.com/whatevertogo/astrcodey/commit/886674e0e8712d5c3ea20106ccda2c87470bb663))
- **provider**: 统一 LLM 提供商与会话工具链协议 ([982d910a](https://github.com/whatevertogo/astrcodey/commit/982d910aaa5aa4af8948cfbaf4fafe9ba39b9688))

### 📝 Other

- Refactor tool call handling to support streamed tool calls

- Replaced PendingToolCall with StreamedToolCall in llm_stream.rs to accommodate incremental tool call arguments.
- Updated tool execution logic in tool_exec.rs to use ExecutableToolInvocation instead of ExecutableToolCall.
- Modified tool_pipeline.rs to handle new structures for tool calls and outcomes, including PreparedToolInvocation and PreparedToolBatch.
- Adjusted turn_runner.rs to reflect changes in tool call preparation and execution.
- Enhanced turn_stages.rs to manage tool call messages and results through a new TurnTranscript struct, improving message handling and state management.
- Cleaned up tool_types.rs to streamline tool call structures and outcomes. ([34bfe1c0](https://github.com/whatevertogo/astrcodey/commit/34bfe1c0ce961ced72906ed9a1f10d8138df38fc))

## [0.3.5] - 2026-06-29

### ✨ Features

- **llm**: Add provider-first token accounting ([fedf6704](https://github.com/whatevertogo/astrcodey/commit/fedf67045170f80608a2a3e822d083f1654d9c63))

### 🐛 Bug Fixes

- **session**: Handle provider token count overflow ([acbe154e](https://github.com/whatevertogo/astrcodey/commit/acbe154e7c85b89c094ae3b9765bf47b72588322))
- **events**: 为事件总线补充 Default 实现 ([f1c16036](https://github.com/whatevertogo/astrcodey/commit/f1c16036da6118a46b77d8edfb5eea8501a3edba))
- **events**: 修复 child fanout 路由 ([4cedadcd](https://github.com/whatevertogo/astrcodey/commit/4cedadcde614da76c123d93446785e1868287509))
- **events**: 修复 fanout 重构后的 clippy 警告 ([1ba2ff58](https://github.com/whatevertogo/astrcodey/commit/1ba2ff580d061f2dbd9faacc04b743392ac634c9))

### ⚡ Performance

- **events**: 避免冷会话创建 fanout ([26093b72](https://github.com/whatevertogo/astrcodey/commit/26093b7277540df066eba39adcb23e1f8ed4edeb))
- **events**: 优化高并发事件扇出 ([dce48e24](https://github.com/whatevertogo/astrcodey/commit/dce48e24ad6e4a8c1c4c998f1e07d140fac3d378))

### 📝 Other

- Update README_CN.md ([579b4023](https://github.com/whatevertogo/astrcodey/commit/579b4023aa4af992b9bcbec1678e74059d29946e))
- Update README.md ([a87fb938](https://github.com/whatevertogo/astrcodey/commit/a87fb938fe3f205d9b3bfae7f285962f81b96c13))

## [0.3.4] - 2026-06-28

### ✨ Features

- Feat(plugins): 添加插件页面，支持插件管理和状态显示
feat(deps): 更新依赖层级，添加 astrcode-extension-goal ([27a63cfd](https://github.com/whatevertogo/astrcodey/commit/27a63cfdc552d0d504554a27ca379c0f20f7ee6e))

## [0.3.3] - 2026-06-28

### ✨ Features

- 添加工具调用审批功能，支持会话中工具审批的元数据处理 ([7618df57](https://github.com/whatevertogo/astrcodey/commit/7618df572d986a3142375e88f48b74f7ee326b15))
- **sidebar**: 添加会话和项目的上下文菜单功能 ([4737e2c1](https://github.com/whatevertogo/astrcodey/commit/4737e2c15df47f72dc0d75d4ad44d81b9b7b7ef2))
- **ui**: 支持聊天、插件、设置多视图切换 ([ab1a6684](https://github.com/whatevertogo/astrcodey/commit/ab1a66849274d1c5ff7c59d6bfb09e897670f11e))

## [0.3.2] - 2026-06-27

### ✨ Features

- **shell**: 增加对 sudo 认证失败的语义错误检测 ([faf38657](https://github.com/whatevertogo/astrcodey/commit/faf386571eb8c133abda1f065b54ad742d94d8f3))

### 🐛 Bug Fixes

- Fix background shell ([c42c33f9](https://github.com/whatevertogo/astrcodey/commit/c42c33f982130020e42b17feaf6e5f77fcf0e73e))
- **storage**: 跳过与全局配置相同的项目覆盖 ([8d32e4bf](https://github.com/whatevertogo/astrcodey/commit/8d32e4bf045ab787263d66d4b5bfaa982f122b07))

### 📝 Other

- Refactor code structure for improved readability and maintainability ([0904f139](https://github.com/whatevertogo/astrcodey/commit/0904f1396270418805009f6a5c5e3005258bee2e))

## [0.3.1] - 2026-06-20

### ✨ Features

- 添加预算限制提示和续跑模板，调整目标状态描述 ([9e0b1dc5](https://github.com/whatevertogo/astrcodey/commit/9e0b1dc5a9af98e868e87ec84397efa740fefc88))

### 🐛 Bug Fixes

- **memory**: 固定会话边界内用户偏好快照 ([85166879](https://github.com/whatevertogo/astrcodey/commit/8516687919a7c30a3a8c38bbba3f6f5d4495404d))
- **context,tools**: 修复背景通知输出与文案 ([1ca3c0fb](https://github.com/whatevertogo/astrcodey/commit/1ca3c0fb7bffbe27d3a92dca3ada13616f178d30))

### ♻️ Refactoring

- **frontend,core**: 优化流式消息的增量解析 ([fe17323f](https://github.com/whatevertogo/astrcodey/commit/fe17323f727c99390a6369879a5b732a78f59ab0))

## [0.3.0] - 2026-06-19

### ✨ Features

- **extension**: Add typed extension decision hooks for inputs and tool batches ([b070602d](https://github.com/whatevertogo/astrcodey/commit/b070602d7584e5f56dbeb70ee10f6fdd7c78808e))
- **goal**: Add session goal extension and continue limits ([143eec7e](https://github.com/whatevertogo/astrcodey/commit/143eec7e3267802fc384a106fc6697faa140a9ab))
- **llm**: 记录单次 LLM 调用的 token 使用量并持久化为事件 ([6ce4492b](https://github.com/whatevertogo/astrcodey/commit/6ce4492b6363a2834fa712f2414e06c1d622edd5))

### 🐛 Bug Fixes

- 更新发布版本描述，添加触发条件说明 ([84d3173c](https://github.com/whatevertogo/astrcodey/commit/84d3173c420133886c9ee410c524eea8f4ad3b13))
- 更新执行代理文档，移除不必要的依赖建议 ([c8ed54ee](https://github.com/whatevertogo/astrcodey/commit/c8ed54ee5aa94ceaa761dd8815b343e03706e22a))

### ♻️ Refactoring

- 移除 StreamOutcome 中的 token usage 方法，并调整 TurnLoop 中的事件发布逻辑 ([a8fc0c08](https://github.com/whatevertogo/astrcodey/commit/a8fc0c085eff1b1d5a29e16ba7b97360708b5d1c))

## [0.2.17] - 2026-06-14

### ✨ Features

- **storage**: Enhance session management with new message handling methods ([113fd024](https://github.com/whatevertogo/astrcodey/commit/113fd0247c75132dec555efac2dc4dcace5d7906))
- Add extension declaration and diagnostics views to protocol service ([f9fb3fbd](https://github.com/whatevertogo/astrcodey/commit/f9fb3fbde31594da0548059177908777216fff88))
- Feat(turn_runner): 增强回合处理逻辑，添加钩子消息支持
feat(turn_stages): 添加设置最终文本的方法以支持状态更新 ([936c7952](https://github.com/whatevertogo/astrcodey/commit/936c795295bfeeffddfcd18ef964e8b6c57e70f9))
- **tool_pack**: 添加 shell 超时设置到工具包和相关逻辑 ([c07b847c](https://github.com/whatevertogo/astrcodey/commit/c07b847cf0a87cff5768eb3e5873584db65b594e))
- **kernel**: 抽取可嵌入运行时内核 ([232808d3](https://github.com/whatevertogo/astrcodey/commit/232808d33f3dd52ee675ceea7444e555be4bdedc))

### 🐛 Bug Fixes

- **session**: Restore AfterProviderResponse lifecycle dispatch ([2d9453bd](https://github.com/whatevertogo/astrcodey/commit/2d9453bd0e503817775fda2ae962429180c4b315))
- Address PR review feedback and unblock contract CI ([ef006ff4](https://github.com/whatevertogo/astrcodey/commit/ef006ff4ef84146f940e7f2ee4edcf033d2bb2e8))
- **tests**: 移除不必要的 llm 模块导入 ([29793272](https://github.com/whatevertogo/astrcodey/commit/29793272fcc01059b48eb3becffe100506850697))

### 📝 Other

- Refactor mpsc channels to use bounded receivers and improve error handling

- Changed `UnboundedReceiver` to `Receiver` in multiple locations to enforce bounded channel usage.
- Updated tests to accommodate changes in channel types and ensure proper error handling for queue limits.
- Introduced constants for maximum pending inputs and prompt text size to enhance configurability and maintainability.
- Enhanced error reporting for `TurnScheduleError` to include cases for queue full and oversized prompts.
- Adjusted event fanout implementation to use bounded channels, improving memory management and backpressure handling. ([8ce8cc16](https://github.com/whatevertogo/astrcodey/commit/8ce8cc167396397217bc025a976ba4904f9c089b))

## [0.2.16] - 2026-06-06

### ✨ Features

- **MessageList**: 优化流式内容处理，减少布局抖动 ([55792442](https://github.com/whatevertogo/astrcodey/commit/557924423793626f0cdfe004ef56fd2debdf2a28))

### 🐛 Bug Fixes

- **shell_tool**: 修改 PowerShell 命令以避免 .NET 输出缓冲，确保输出及时到达 OS 管道 ([b3f3dc0e](https://github.com/whatevertogo/astrcodey/commit/b3f3dc0ea1aecbaaca4b3ae4a7d2832249b5bc01))
- **event_log**: 更新事件日志写入逻辑，优化代码格式 ([22ee2873](https://github.com/whatevertogo/astrcodey/commit/22ee2873d581060868b95c7bbf6123ba7591a5d6))
- **session_repo**: 修复同步持久事件时的异步调用，改为同步调用 ([e730f019](https://github.com/whatevertogo/astrcodey/commit/e730f019a2d1dc6f03e4bf86516d95c6fe9bbb63))

## [0.2.15] - 2026-06-02

### ✨ Features

- **tool_result_wire**: Add support for inline image handling in tool results ([d1dfb659](https://github.com/whatevertogo/astrcodey/commit/d1dfb6592b860cb02552cdd7ccdf0040539d1952))
- **attachments**: Implement image and file attachment support in user messages ([07bf28ff](https://github.com/whatevertogo/astrcodey/commit/07bf28ff9efe761904ebd2eb82f20f5061392be4))

### 🐛 Bug Fixes

- **ci**: 修复 CI 的 frontend lint/format 和 cargo-deny 失败 ([d6bc3f87](https://github.com/whatevertogo/astrcodey/commit/d6bc3f875753d301d24d87258ff16c42892ef2a2))
- **prompt_engine**: Clarify task delegation in guidance and update explore agent description ([3083abda](https://github.com/whatevertogo/astrcodey/commit/3083abda4ad1cdae3e929a605d20d0890ae0463f))

## [0.2.14] - 2026-06-01

### 🐛 Bug Fixes

- Replace assert_eq! with assert! for boolean comparison in test ([befe9467](https://github.com/whatevertogo/astrcodey/commit/befe9467f1d8a2512a6911845bd7817a6f7d6ec8))

### ♻️ Refactoring

- **settings**: Streamline theme import in SettingsModal component ([be48f014](https://github.com/whatevertogo/astrcodey/commit/be48f014c4c197a4db17c753927bb4891d1d420a))

## [0.2.13] - 2026-06-01

### ✨ Features

- **theme**: Implement theme management with light, dark, and system options ([df5ce18f](https://github.com/whatevertogo/astrcodey/commit/df5ce18fd7805f813176ae19d41db21989a61028))

### ♻️ Refactoring

- **prompt_engine**: Update task guidelines for clarity and planning ([f161a6a4](https://github.com/whatevertogo/astrcodey/commit/f161a6a43bd90fdbaea3ee630b5483a0f72d33c9))
- Enhance cross-platform compatibility for tool result artifact path handling ([c48e8a61](https://github.com/whatevertogo/astrcodey/commit/c48e8a6194f85023c02aeac5f5324c8c7d8c7b56))

## [0.2.11] - 2026-06-01

### ✨ Features

- Update tool execution modes to sequential for specific tools and refine tool descriptions ([998d7b63](https://github.com/whatevertogo/astrcodey/commit/998d7b63690d42804bbf00723fc83c6f40dffc07))
- **event**: Add runtime checks for envelope and payload field name collisions ([936d9e15](https://github.com/whatevertogo/astrcodey/commit/936d9e154114815032d0e2bf3fc9fdce03cd5c8d))
- **dependencies**: Add parking_lot for improved mutex handling ([4543095f](https://github.com/whatevertogo/astrcodey/commit/4543095f6b8bc7acfd21e8715eb1eef3b5723437))

### 🐛 Bug Fixes

- **event**: Update tests to reflect nested payload structure in JSON output ([c4fea086](https://github.com/whatevertogo/astrcodey/commit/c4fea086762191a7822b1fc41a61f7ed549bf504))

### ♻️ Refactoring

- **dependencies**: Remove astrcode-support and update imports to use astrcode-extension-sdk ([64ec8227](https://github.com/whatevertogo/astrcodey/commit/64ec8227861c16b61456ae8fab227ac2a2d2515c))
- **prompts**: Improve formatting of tool descriptions for better readability ([96f742d5](https://github.com/whatevertogo/astrcodey/commit/96f742d54b82355ce94ff21932fc16b987fe9959))

## [0.2.10] - 2026-05-31

### ✨ Features

- **tool-interaction**: Add support for user interaction pending state in tool calls ([33629100](https://github.com/whatevertogo/astrcodey/commit/3362910093ab374f0d61e1a201cebc4898158ed6))

### ♻️ Refactoring

- **tests**: Improve test readability and formatting ([a05e9a56](https://github.com/whatevertogo/astrcodey/commit/a05e9a562b2ba6c1231a133aa880752aa06e5276))

## [0.2.9] - 2026-05-31

### ✨ Features

- **docs**: Update README and architecture documentation for new web tools extension ([a8610fe9](https://github.com/whatevertogo/astrcodey/commit/a8610fe9054e01991ec338951d6ceb403628f6ea))
- **keybindings**: Enhance keybinding matching and add tests ([9f5c3d5e](https://github.com/whatevertogo/astrcodey/commit/9f5c3d5ebbeb64a7c1861c9432a44cf8c9cad51c))
- **command-handling**: Improve slash command response and error messaging ([7911d876](https://github.com/whatevertogo/astrcodey/commit/7911d87657f25958ad14b22d11f0afe64395899e))

### 🐛 Bug Fixes

- **ci**: Exclude main package from platform publish loop ([5a9e9fc1](https://github.com/whatevertogo/astrcodey/commit/5a9e9fc1da2b47459497b0e301228b82714676fb))

### ♻️ Refactoring

- **command-handling**: Streamline response handling for slash commands ([c9fd0af4](https://github.com/whatevertogo/astrcodey/commit/c9fd0af4fa4f2d3b759d70ade7d741b84d2165eb))

## [0.2.8] - 2026-05-31

### ✨ Features

- **memory**: Enhance project memory handling and session preferences ([f0013fac](https://github.com/whatevertogo/astrcodey/commit/f0013fac7549a2c18e02ebc7970eaf1aceb62808))
- **memory**: Add memory list functionality and refactor tool definitions ([4f4f0986](https://github.com/whatevertogo/astrcodey/commit/4f4f09861a380a6e851e1c955854ea4d9f3fdaf2))
- **shell-tool**: Enhance shell command processing and UI feedback ([905262af](https://github.com/whatevertogo/astrcodey/commit/905262afa05f116ba88134801d7a15f67990106f))
- **memory**: Enhance memory append functionality with similarity checks ([f1d1900e](https://github.com/whatevertogo/astrcodey/commit/f1d1900ea0cea2fb12d5384378b89a9ffabeda27))
- **web-tools**: Add web search and URL fetch tools extension ([078a684d](https://github.com/whatevertogo/astrcodey/commit/078a684dc97031e09d86ded42872161c8bd58f35))
- **permission**: Implement tool approval system and enhance session access management ([29c76eda](https://github.com/whatevertogo/astrcodey/commit/29c76edaa45de5ef33ed2d178fb2b65084e36e09))
- **tool-ui**: Implement questionnaire approval UI for user interactions ([05049788](https://github.com/whatevertogo/astrcodey/commit/05049788d45d29ba0ee64e3e55f6cefa8b3276b4))
- Implement mid-turn message injection functionality ([853ab861](https://github.com/whatevertogo/astrcodey/commit/853ab86118e0c74c2612341f6907e7b2ad54a75b))

### 🐛 Bug Fixes

- Correct Chinese text and improve code formatting ([05d0bb33](https://github.com/whatevertogo/astrcodey/commit/05d0bb3336d5fb60249626e1b56a97318a6d67aa))

### ♻️ Refactoring

- **commands**: Streamline tool approval response handling ([6ebe0b4b](https://github.com/whatevertogo/astrcodey/commit/6ebe0b4b60cd81dcbfa8d974f01dfc84dfad2623))
- Streamline background shell and shell tool implementations ([842728c8](https://github.com/whatevertogo/astrcodey/commit/842728c8275c21a6195450e4fecca504937bd806))
- Update channel handling and improve validation checks ([30a50e88](https://github.com/whatevertogo/astrcodey/commit/30a50e883cb79a152974a82b999f92125342677f))
- Replace resolve_sandboxed_path with resolve_path across file handling tools ([6a09eb18](https://github.com/whatevertogo/astrcodey/commit/6a09eb18050330ab470c82e5f9b4a0fef9db7ea4))
- Improve chat message scrolling and project folder management ([a1ddc018](https://github.com/whatevertogo/astrcodey/commit/a1ddc0189ab3e538b14e58144ac4b271868c47ff))
- Enhance event handling and UI components for improved message management ([c8a75442](https://github.com/whatevertogo/astrcodey/commit/c8a75442ae7df33d4a2267c0b5c38c178ac0ca71))
- **grep**: Simplify path resolution by replacing resolve_sandboxed_path with resolve_path ([60ec7668](https://github.com/whatevertogo/astrcodey/commit/60ec7668e90e892381eebc3125af5bba78187238))

## [0.2.7] - 2026-05-30

### ✨ Features

- Update memory extension configuration and structure ([58d59d92](https://github.com/whatevertogo/astrcodey/commit/58d59d92022332c90fd760c8631650999df3577e))
- Enhance memory extension with configuration and indexing features ([5b0e7add](https://github.com/whatevertogo/astrcodey/commit/5b0e7add8988e078c7fb0d39c967a75aae23b245))

### 🐛 Bug Fixes

- **memory**: Address PR review on pipeline, index, and recall cache ([fe315355](https://github.com/whatevertogo/astrcodey/commit/fe315355c26751aa3dcf8c4d845369e7489c344c))

### ♻️ Refactoring

- **store**: Consolidate import statements for improved readability ([03f06934](https://github.com/whatevertogo/astrcodey/commit/03f06934020ec2f2afde43953617e6191d34a576))

### 📝 Other

- Fmt ([3bdb909e](https://github.com/whatevertogo/astrcodey/commit/3bdb909e9b2b2e611f1406b5215bc76a93de393a))

## [0.2.6] - 2026-05-30

### ✨ Features

- Implement tool call deduplication mechanism ([31265b1b](https://github.com/whatevertogo/astrcodey/commit/31265b1b51a76aa09fb6093b19fe47ad8cc1947f))
- Enhance phase management for compact submissions ([975efdd1](https://github.com/whatevertogo/astrcodey/commit/975efdd158b4951f6467a9cfe672e574d49f28ac))
- Implement continue after stop functionality and steer input handling ([f7b950e9](https://github.com/whatevertogo/astrcodey/commit/f7b950e9b1f64074c385d165e251cea1a096405f))
- Introduce resource access management for tool execution ([0ba5065f](https://github.com/whatevertogo/astrcodey/commit/0ba5065fa5bb26099599c479e762d49720d73102))
- Enhance extension management and UI components ([5b28066c](https://github.com/whatevertogo/astrcodey/commit/5b28066c4d997b9440a984d73e74b8307b1f25bf))
- Implement session management with storage capabilities ([a747aaeb](https://github.com/whatevertogo/astrcodey/commit/a747aaeb96cd136030b7197aa286950784fa4940))
- Enhance StreamEventSink and improve SSE event handling ([8c4e2a4e](https://github.com/whatevertogo/astrcodey/commit/8c4e2a4ee113de1e1dfabf3e3138a79c13b2f264))
- Add GitHub CLI availability detection to system prompts ([5c9c514a](https://github.com/whatevertogo/astrcodey/commit/5c9c514af3712006f083e2fc1a90ab9722ede14c))
- Introduce TurnAbortedContext and enhance session management ([e0384121](https://github.com/whatevertogo/astrcodey/commit/e0384121661c3eceb35199f0f8db78069917cd61))
- Implement background task notification system ([f7abe5cd](https://github.com/whatevertogo/astrcodey/commit/f7abe5cde8aaf39c4b08095c0ef3e9d122ae417c))
- Add astrcode-extension-channels for Telegram integration ([dadd72dc](https://github.com/whatevertogo/astrcodey/commit/dadd72dcf640a88dcccdb1b8c06158304db98af5))
- Consolidate and refactor error handling and compact functionality ([ca3ea2b9](https://github.com/whatevertogo/astrcodey/commit/ca3ea2b9bad4b1b2b40dcb76cb9a05ee92529eed))

### 🐛 Bug Fixes

- Update paths in release workflow and frontend scripts for tauri integration ([2fe640bc](https://github.com/whatevertogo/astrcodey/commit/2fe640bce6b270a49456363c6212731b5c4fe869))
- Increase default timeout value in CLI commands ([1eb6f0ed](https://github.com/whatevertogo/astrcodey/commit/1eb6f0ed7495da736c0186662419fbfc02eb3876))
- Enhance session cleanup logic in TurnScheduler ([90109a0e](https://github.com/whatevertogo/astrcodey/commit/90109a0e6e9dd85bd778286bf0412e8baa911554))

### ♻️ Refactoring

- Clean up code formatting and improve readability ([51d17076](https://github.com/whatevertogo/astrcodey/commit/51d17076c2dc6cbee8242d5a33babe4085f508f0))
- Simplify plan entry guidelines and remove validation checks ([e7c40bd6](https://github.com/whatevertogo/astrcodey/commit/e7c40bd673b5e53707fff9d0da2c9f667b45eb91))
- Update beforeBuildCommand structure in tauri configuration ([ee62c395](https://github.com/whatevertogo/astrcodey/commit/ee62c395c708b285d6049663a60eb822259e309c))
- Remove redundant todo file and clean up code references ([a65901e1](https://github.com/whatevertogo/astrcodey/commit/a65901e134894ccbd3f72ace3c1922fbe6d6dc01))
- Remove default initialization for ToolSessionPaths in tests ([0909e938](https://github.com/whatevertogo/astrcodey/commit/0909e938e0c45ae89d880e57b23c9cb8c597f139))
- Enhance system prompt file loading and session management ([6688159e](https://github.com/whatevertogo/astrcodey/commit/6688159e244d9e8479807fffac92b9e6c8bdf29e))
- Implement shared stream sink and enhance SSE handling ([bbd795dc](https://github.com/whatevertogo/astrcodey/commit/bbd795dc3fc9ae25ef2f92f8b7a9cd3064512781))
- Update default identity and task guidelines for clarity ([3746e469](https://github.com/whatevertogo/astrcodey/commit/3746e46993bef7de36b44a5fcf6fa3b5077fce4c))
- Streamline error handling and content assignment in tool results ([b3f7dab3](https://github.com/whatevertogo/astrcodey/commit/b3f7dab3922f604e50db4caefb59ccda1bb0a9db))
- Restructure tool capabilities and session management ([8e77dc8f](https://github.com/whatevertogo/astrcodey/commit/8e77dc8f8d3e94f044d0b7598d32490644a3c03f))
- Enhance tool descriptions and guidance consistency ([623b3520](https://github.com/whatevertogo/astrcodey/commit/623b35204c0bdb09efc17b0d5b870a2ab67785a1))
- Enhance tool descriptions and usage guidance ([3556beec](https://github.com/whatevertogo/astrcodey/commit/3556beecd01c3dfc5743c9bc7b6bb5b2fe662d34))
- Update tool descriptions and guidance for clarity ([3d092e97](https://github.com/whatevertogo/astrcodey/commit/3d092e9723633740cba4579e125981b99c095ce4))
- Update tool guidance and agent collaboration instructions ([c13f219f](https://github.com/whatevertogo/astrcodey/commit/c13f219f42295a4bf904035c712fd9fa4a7bdb1f))
- Simplify decodeBlockStatus function for improved readability ([a7ec8b57](https://github.com/whatevertogo/astrcodey/commit/a7ec8b579db155ec707e895c2ec6192c2d950882))
- Improve code formatting and organization across multiple files ([9caa427c](https://github.com/whatevertogo/astrcodey/commit/9caa427c1dddc9acc4e497ddf80c1f0a7682b0ee))
- Remove background task handling from event payloads and related components ([cadfb972](https://github.com/whatevertogo/astrcodey/commit/cadfb9726982585e142d17a68bc74af4fccdd497))
- Enhance error handling in ChildSessionCoordinator ([7ac6940b](https://github.com/whatevertogo/astrcodey/commit/7ac6940bae267a2f69fe6bf8e4b8f73f234935a9))
- Improve code clarity and formatting in turn_context and turn_runner ([aae391cd](https://github.com/whatevertogo/astrcodey/commit/aae391cd09bcf3ddaf60670ce4e9d4c8a28e808d))
- Improve code organization and clarity in session and turn handling ([1896156f](https://github.com/whatevertogo/astrcodey/commit/1896156f740700bd6bf31448733e54cf40a6aabe))
- Enhance session management and event handling ([adda8a69](https://github.com/whatevertogo/astrcodey/commit/adda8a692f90e8fcb5a273840e98a44117fca502))
- Streamline session operations and improve event handling ([12300ca4](https://github.com/whatevertogo/astrcodey/commit/12300ca4677009fd59bbcdeb74c7c19bcc6d1e94))
- Enhance clarity and structure in documentation and code ([9f631707](https://github.com/whatevertogo/astrcodey/commit/9f63170713635705f50d42170b6a717d2f8447c8))
- Simplify ScrollbackEntry handling and improve test assembly function ([86251736](https://github.com/whatevertogo/astrcodey/commit/86251736ff2d459f2e7444b5774214eade6d50ff))
- Improve code readability and structure in prompt_engine and turn_scheduler ([8c1fa118](https://github.com/whatevertogo/astrcodey/commit/8c1fa1184a5b1f8d08c1a1865b6f26dd1483b11c))
- Rename 'find' tool to 'glob' and update related documentation ([d497033e](https://github.com/whatevertogo/astrcodey/commit/d497033e07382b4b83aa661d153634881ea87afe))
- Simplify message and tool rendering logic ([9f01ca32](https://github.com/whatevertogo/astrcodey/commit/9f01ca32f935ce3c8ab585a84ac7bc36ed3f84f9))
- Streamline DTOs and clean up Cargo.toml files ([30ecb44a](https://github.com/whatevertogo/astrcodey/commit/30ecb44a2073e5aa703dcd1c898498d1a2dbdd25))
- Eliminate redundant error types and clean up Cargo.toml files ([662cd65d](https://github.com/whatevertogo/astrcodey/commit/662cd65df8f581f6787b770cd788a2148464cafe))

### 📝 Other

- Fmt ([d08c14ef](https://github.com/whatevertogo/astrcodey/commit/d08c14ef9ebf46a370c19fc230b05452292eeccb))
- Fmt ([a80a3178](https://github.com/whatevertogo/astrcodey/commit/a80a3178d8e78e5d0e0d83900b2627a9723ec654))
- Fmt ([f80853b6](https://github.com/whatevertogo/astrcodey/commit/f80853b6b2334d8a9218fcff4f9751a08fcc3ce7))

## [0.2.5] - 2026-05-28

### ✨ Features

- Add test-fixtures feature to astrcode-session for enhanced testing capabilities ([6811f0f2](https://github.com/whatevertogo/astrcodey/commit/6811f0f268ad5b7316947ee70e5f9ed3eeee9fd0))
- Enhance prompt engine and session management for child agents ([0eb72e28](https://github.com/whatevertogo/astrcodey/commit/0eb72e288305b65155dc4eecd302e6e16168f7aa))
- Implement session control updates and prompt submission enhancements ([793c42ec](https://github.com/whatevertogo/astrcodey/commit/793c42ec6dc7e64d6240b99bb6467e5fcf8fa045))
- Enhance image attachment support in user prompts ([fedb81d7](https://github.com/whatevertogo/astrcodey/commit/fedb81d7f2c37427a030aaaaa07ab870695e6a72))
- Enhance tool guidance and organization in prompt engine ([e7524da4](https://github.com/whatevertogo/astrcodey/commit/e7524da4e31bd47d94adcc81b0733d21cf1df86b))
- Introduce AgentSessionLink DTO and refactor event handling ([d492d761](https://github.com/whatevertogo/astrcodey/commit/d492d761e97a4aa6aff36a4511cbf7afce29c72e))
- Add tool vocabulary module and refactor tool name handling ([e2299aa4](https://github.com/whatevertogo/astrcodey/commit/e2299aa4ccd96c34afabef478640698cf1a6d21b))

### 🐛 Bug Fixes

- Resolve CI failures (deps, fmt, prettier) ([d59cf25f](https://github.com/whatevertogo/astrcodey/commit/d59cf25f26b0c1c960947237aa78af00002ea867))
- Refine API key resolution logic in profile check ([2914e878](https://github.com/whatevertogo/astrcodey/commit/2914e878799b187195e1e162d868aaf1165b1199))

### ♻️ Refactoring

- Refine agent guidance and prompt descriptions for clarity ([dee77d2d](https://github.com/whatevertogo/astrcodey/commit/dee77d2dd5d05f98d6dd783386075514a83ad70c))
- Streamline task guidelines in prompt engine for clarity and conciseness ([704cc4fa](https://github.com/whatevertogo/astrcodey/commit/704cc4fa3f3742204b2b08be00a4077e250ddc7a))
- Improve code organization and readability across multiple files ([05266b1c](https://github.com/whatevertogo/astrcodey/commit/05266b1cf1196fa5d536e2e4f22e7556d0d7e3ea))
- Update README and core structures for improved clarity and organization ([ce61da70](https://github.com/whatevertogo/astrcodey/commit/ce61da70dce35a1a0ec0f49712cb98e5d58db25e))
- Streamline agent guidance and tool descriptions ([eb0ca139](https://github.com/whatevertogo/astrcodey/commit/eb0ca13986a1142e8f3dfdbad3aee3a059365035))
- Remove linting configuration and simplify auth token generation ([4cf8cb73](https://github.com/whatevertogo/astrcodey/commit/4cf8cb73af1194ebcbb6a59c01995cca7cdbf7fe))
- Remove astrcode-protocol dependency from Cargo.toml and Cargo.lock ([f1a9d36d](https://github.com/whatevertogo/astrcodey/commit/f1a9d36d552b535e6fdc64c1479a467101dbb376))
- Improve test assertions in compact_persist_conflict.rs ([eadea752](https://github.com/whatevertogo/astrcodey/commit/eadea752d1b39a11f870efb39da4ed2b63c27d17))
- Update README and code comments for clarity and accuracy ([9c92ebf9](https://github.com/whatevertogo/astrcodey/commit/9c92ebf934716c718978ad25808896d2755457da))
- Update message content access in HTTP route tests ([a35cd3b7](https://github.com/whatevertogo/astrcodey/commit/a35cd3b74f0f02ee704c6e93cfad77c42ba02df3))
- Update LLM provider configuration and reasoning options ([7d8e2e8c](https://github.com/whatevertogo/astrcodey/commit/7d8e2e8c6a22c56396af7b5fa6f00cb5beb1be01))
- Standardize message handling in session and storage ([7ced4acf](https://github.com/whatevertogo/astrcodey/commit/7ced4acf0784bb36bc687ac221219ed8f2877f64))
- Refactor compaction replay to preserve tail

Project sequenced messages in SessionReadModel and apply SessionContinuedFromCompaction as a frozen-prefix update that keeps >base_seq tail events. Relax compaction persist to tolerate concurrent writes and update server/session call sites + tests accordingly. ([e8ab59d8](https://github.com/whatevertogo/astrcodey/commit/e8ab59d83d506b54d67451bc3ad10d65c2380b81))

## [0.2.4] - 2026-05-27

### ✨ Features

- Introduce main model capability and enhance LLM integration ([9d28e813](https://github.com/whatevertogo/astrcodey/commit/9d28e8131b699f6a55aa77ba6496260065788386))
- Enhance event payload and command handling with status updates ([94e20dbb](https://github.com/whatevertogo/astrcodey/commit/94e20dbb3522672c14c7d952de8a608f21c0e564))
- Add initial implementation of S5R encoding and decoding in tmp_encode.rs ([4b2a1b31](https://github.com/whatevertogo/astrcodey/commit/4b2a1b3149c5058a57077f7086435915b8429b8d))

### 🐛 Bug Fixes

- Resolve CI typecheck and address extension review feedback ([9a71c782](https://github.com/whatevertogo/astrcodey/commit/9a71c782670d74ef5f7f4033e825282838a9bbb7))

### ♻️ Refactoring

- Improve event handling and session management ([afb3dbb9](https://github.com/whatevertogo/astrcodey/commit/afb3dbb9a6b59bcbaeb03914950c9c4717d52771))
- Streamline event payload handling for agent sessions ([aab33366](https://github.com/whatevertogo/astrcodey/commit/aab33366d02c549864c9a2eb823f5c6a21f04ebb))
- Simplify code by removing unnecessary clones and improving variable handling ([04135291](https://github.com/whatevertogo/astrcodey/commit/041352919686a5b7839715d9f99435b5e261aef4))
- Adopt S5R transport and cut monorepo clone overhead ([a0439b38](https://github.com/whatevertogo/astrcodey/commit/a0439b381b2a38cb7ab949fe1a453e64dbf32cc3))
- Clean up code formatting and organization in extension modules ([41ca43be](https://github.com/whatevertogo/astrcodey/commit/41ca43be2c79d50712e38abca3ad0be83ab376e9))
- Transition from WASM to IPC extension system ([a9427613](https://github.com/whatevertogo/astrcodey/commit/a9427613250b0a25505a6e303f059b42cb8e20a0))

### 📝 Other

- Update commands.rs ([4381e635](https://github.com/whatevertogo/astrcodey/commit/4381e635e940d62816cbd452908c4735a903d391))
- Fmt ([95247912](https://github.com/whatevertogo/astrcodey/commit/95247912f8e0946a4d2f5671decaca7c255cc934))
- Migrate frontend CSS to Tailwind v4 utility syntax

Replace arbitrary value classes with native Tailwind utilities
(e.g. `flex-shrink-0` → `shrink-0`, `break-words` →
`wrap-break-word`, `z-[100]` → `z-100`) and adopt the v4 CSS
variable syntax `-(--var)` instead of `[var(--var)]`.

**下一步建议**：
- 运行前端构建确认无 Tailwind 编译警告：`cd frontend && pnpm build`
- 全局搜索残留的 `[var(--` 模式，确保所有 CSS 变量引用已迁移
- 检查是否有其他 `break-words` 等已更名的旧类名遗漏

**剩余风险**：
- 部分数值近似替换（如 `w-[5px]` → `w-1.25` 即 5px）可能在特定分辨率下有微小视觉差异
- `wrap-break-word` 需确认 ([d485d048](https://github.com/whatevertogo/astrcodey/commit/d485d048e90a2a2e134ec375ee5f74dd0150b9ef))

## [0.2.3] - 2026-05-26

### ✨ Features

- Enhance event handling and session management in WASM extensions ([eb4aa47a](https://github.com/whatevertogo/astrcodey/commit/eb4aa47abcda6047931e13af3313a15b6f518143))
- **ci**: Add WASM build step and enhance E2E testing ([fcef624c](https://github.com/whatevertogo/astrcodey/commit/fcef624cba646c926894fdf4dcd7c82531447f4c))
- Enhance compaction logic and configuration handling ([10b1b04e](https://github.com/whatevertogo/astrcodey/commit/10b1b04e310bffa575c170aaffebd1e695690c28))
- Migrate to s5r protocol and enhance extension capabilities ([0437eb47](https://github.com/whatevertogo/astrcodey/commit/0437eb47c333f2c089ab2eab4dd976324b4034cf))
- Enhance configuration management and input handling in server ([0d2e65dd](https://github.com/whatevertogo/astrcodey/commit/0d2e65ddfba42d1a0c61fe46876eef310fbb9b36))
- Implement host_emit functionality for event emission in WASM extensions ([2930bb5a](https://github.com/whatevertogo/astrcodey/commit/2930bb5a64fd66f6d5ebcabd95ff1e80d0c8d22b))
- Implement continuations for multi-step pipelines in WASM extensions ([82f84013](https://github.com/whatevertogo/astrcodey/commit/82f84013ab86b0d7bf92857ad53271cd24606dcd))
- Implement host_invoke functionality for WASM extensions ([0e78ee14](https://github.com/whatevertogo/astrcodey/commit/0e78ee148bb9f8e46a4a5f10592fd90285202742))
- 添加 s6r-guest-demo 插件及其依赖，完善 E2E 测试 ([e82edaee](https://github.com/whatevertogo/astrcodey/commit/e82edaee018bddb59238bc7fe6e279533c63fc93))
- Add event_to_name function for ExtensionEvent to s6r event name mapping ([19beeac5](https://github.com/whatevertogo/astrcodey/commit/19beeac584e6380f2a2ffd5246d39caf8f31e964))
- Integrate astrcode-extension-sdk into astrcode-extensions ([54f4d086](https://github.com/whatevertogo/astrcodey/commit/54f4d0867c785596d4a796e1afc3164cfb2f3f66))
- **session**: 完善会话模型绑定与系统提示处理逻辑 ([e773d1da](https://github.com/whatevertogo/astrcodey/commit/e773d1da135e7e11627bc1a6f733b1a21521823a))

### 🐛 Bug Fixes

- **session**: 修复 PR review 中反馈的 6 个问题 ([fbd01527](https://github.com/whatevertogo/astrcodey/commit/fbd0152774ce94f922e4181e1552f2108fc75d2d))

### ♻️ Refactoring

- Simplify distance calculation in MessageList component ([224509bd](https://github.com/whatevertogo/astrcodey/commit/224509bd1c214bda286f2bab17d0a4110578fca8))
- Clean up TUI components and remove unused code ([6e37cd6a](https://github.com/whatevertogo/astrcodey/commit/6e37cd6a6670da918284d59303e6d00644d3b3e9))
- Streamline message handling and error management ([b9f60746](https://github.com/whatevertogo/astrcodey/commit/b9f60746a2cb265bbaa8ccbea6f2577059a94bd1))
- **tests**: Streamline test assertions and update dependency layers ([55624cd1](https://github.com/whatevertogo/astrcodey/commit/55624cd12255d4688d64a238b7e5d33adb3c8c53))
- **context**: Optimize token growth estimation algorithm ([13faf139](https://github.com/whatevertogo/astrcodey/commit/13faf1394844afca699c4db9fae6384b5d84ab3b))
- **session**: SSOT turn publishing and extension runtime hardening ([6e30f2cb](https://github.com/whatevertogo/astrcodey/commit/6e30f2cb7f0d278fa1420b570f42bf228c35ef26))
- Clean up dead code and improve session management ([5efefa94](https://github.com/whatevertogo/astrcodey/commit/5efefa94da4b5453e60b06c52acca62b9dd53726))
- **tests**: 移除未使用的 CommandHandler 导入 ([473bab42](https://github.com/whatevertogo/astrcodey/commit/473bab4212541810ff5068f083f6dd0762904d43))
- **session**: 优化会话模型绑定，调整字段可见性并简化方法调用 ([3abbde51](https://github.com/whatevertogo/astrcodey/commit/3abbde517a5fbcd42f7b5c58a71e3178b6272873))
- 优化压缩事件处理逻辑，移除不必要的状态标记 ([b8794656](https://github.com/whatevertogo/astrcodey/commit/b87946565d0c0ecb9c30006768f9add7d522b2dc))
- 优化导入语句格式，合并相关模块引入 ([5998e91f](https://github.com/whatevertogo/astrcodey/commit/5998e91f415a0a72aaa3a86f696184820d24e1a2))
- 优化代码格式，调整子会话和转调度器的实现细节 ([55abfb68](https://github.com/whatevertogo/astrcodey/commit/55abfb68582e3a4b146ec662c9ec328ff464ac6a))
- **session**: 子 agent 生命周期统一为 ChildTurnGuard 单一所有者模型 ([185123ff](https://github.com/whatevertogo/astrcodey/commit/185123ff9b915ec7a425ad02170a100eb0e78776))
- 优化会话删除和事件处理逻辑，确保子会话正确清理 ([da464437](https://github.com/whatevertogo/astrcodey/commit/da46443787f70f77a1e183880ab476460342ee7f))
- 提取 session_store_dir 处理逻辑为 require_session_base 函数 ([23ca47f5](https://github.com/whatevertogo/astrcodey/commit/23ca47f5eb33a0e31c68f944c8a08678d35cc865))
- **server**: 清理 ConfigManager 伪错误模型与锁泄露 API ([0b1fdd13](https://github.com/whatevertogo/astrcodey/commit/0b1fdd13de3d3aee5bb13a7e69bc23177fbd0e5c))

### 📝 Other

- Refactor code structure for improved readability and maintainability ([42d6070b](https://github.com/whatevertogo/astrcodey/commit/42d6070b6267ce5d47670df6cc677bd970b96e65))

## [0.2.2] - 2026-05-25

### ✨ Features

- 移除乐观更新用户消息的逻辑，简化块合并处理 ([6351eecd](https://github.com/whatevertogo/astrcodey/commit/6351eecd5f79fbb2ba1fdab0fdda51ea1b7f02bc))
- **mcp**: 重构为持久化进程池架构以降低请求延迟 ([ae5289fb](https://github.com/whatevertogo/astrcodey/commit/ae5289fb70c8ec76a30ffa225a251ea0e8ef2f36))

### 🐛 Bug Fixes

- 移除 connectSse 函数中的多余空行，优化代码可读性 ([fdfbef77](https://github.com/whatevertogo/astrcodey/commit/fdfbef7796a91c0bb3340ed2c7748809e73d6342))

## [0.2.1] - 2026-05-24

### ✨ Features

- 更新 switch_mode_tool_definition 函数的描述，增加用户请求计划时的说明 ([06afe639](https://github.com/whatevertogo/astrcodey/commit/06afe639aa6e138e96b1ca59f5a62a11a4334c05))
- 更新工具未加载提示信息，增加使用说明以指导用户调用 tool_search_tool ([fe4cf5c0](https://github.com/whatevertogo/astrcodey/commit/fe4cf5c0512520e1ae44441423014f76f78d5830))
- 更新工具未加载提示信息，增加使用说明以指导用户调用工具 ([46823c6e](https://github.com/whatevertogo/astrcodey/commit/46823c6e79ec1931645bf3f4b9c419f221038b00))
- 更新 tool_search_metadata 函数的说明，强调调用顺序和参数名称的重要性 ([bca183f3](https://github.com/whatevertogo/astrcodey/commit/bca183f3ba18c271f965bd681e1ecfe6a10d8ee7))

## [0.2.0] - 2026-05-24

### ✨ Features

- 优化用户消息处理，支持乐观更新和替换待处理消息 ([f23f6f03](https://github.com/whatevertogo/astrcodey/commit/f23f6f03146c098a44355ede1d52f0fd22fea633))
- 使用 memo 优化 BlockRenderer 组件并移除不必要的流状态处理 ([0fdb5943](https://github.com/whatevertogo/astrcodey/commit/0fdb59432028c7d35bda46e126c570cae305cce8))

### 🐛 Bug Fixes

- 修复设置 run.json 文件权限时的路径引用错误 ([659f4592](https://github.com/whatevertogo/astrcodey/commit/659f4592bcfb8f4fdc8692a7439804897829e07e))

### ♻️ Refactoring

- 优化 drain_pending_notifications 函数，简化通知处理逻辑 ([cd5d3539](https://github.com/whatevertogo/astrcodey/commit/cd5d3539ecaa5377cba03c165fab6e45a0f98653))

## [0.1.9] - 2026-05-24

### ✨ Features

- 在 Windows 平台上隐藏命令窗口时添加分离进程标志 ([1ca2f801](https://github.com/whatevertogo/astrcodey/commit/1ca2f801d2989b348baa6fc26447861417797292))

### 🐛 Bug Fixes

- 修复写入 run.json 时的路径引用错误 ([a8dc4d71](https://github.com/whatevertogo/astrcodey/commit/a8dc4d71a74d2b662d9d2e12511d58dd86e11d59))
- 移除 Windows 平台下隐藏命令窗口时的分离进程标志 ([fe1a5592](https://github.com/whatevertogo/astrcodey/commit/fe1a55928ad0963e86e7b41e0f336bf68e62d4ba))

## [0.1.8] - 2026-05-24

### ✨ Features

- 在 StdioTransport 中添加隐藏命令窗口的功能 ([128cffcf](https://github.com/whatevertogo/astrcodey/commit/128cffcfe40324130f1b2ceee07b9acdb8d51522))
- 实现 HTTP MCP 客户端并支持多种传输方式 ([ca3522c4](https://github.com/whatevertogo/astrcodey/commit/ca3522c4b360ea137b7cb8e93eb6fa05d36db9f7))
- 添加用户启动计划模式的状态管理和描述更新 ([c25c8af4](https://github.com/whatevertogo/astrcodey/commit/c25c8af4acd71ad9751520e15c49abeda80d1dfe))

### 🐛 Bug Fixes

- 修复 notify_config_changed 方法中的配置更新逻辑 ([e8e7d309](https://github.com/whatevertogo/astrcodey/commit/e8e7d3091f8b73686976fadb522e6b8b116f26ef))

### ♻️ Refactoring

- 优化 HTTP 服务器端口绑定逻辑并重构相关函数 ([592a79c6](https://github.com/whatevertogo/astrcodey/commit/592a79c6bc4e66e32802cbb939141bb45520e080))

## [0.1.7] - 2026-05-24

### 🐛 Bug Fixes

- 同步 src-tauri、frontend、npm 模板的版本号至 0.1.7 ([8a87f535](https://github.com/whatevertogo/astrcodey/commit/8a87f5350889d00045a868c065b79831cc34f287))
- 同步 tauri.conf.json 版本号至 0.1.7 ([0f2e04ba](https://github.com/whatevertogo/astrcodey/commit/0f2e04baa9171941fc2a33d878a5db7372721f97))
- 移除 npm publish 的错误静默 ([da6c56a5](https://github.com/whatevertogo/astrcodey/commit/da6c56a5294226d3cd47f736dba53689c7a4d998))

### ♻️ Refactoring

- 优化代码格式，调整换行和缩进以提高可读性 ([9f43e332](https://github.com/whatevertogo/astrcodey/commit/9f43e332d1d450b25f05e1e04184d1a3c9b5b6ce))

## [0.1.6] - 2026-05-24

### ✨ Features

- 重命名 npm 包为 @whatevertogo/astrcode ([50a060fa](https://github.com/whatevertogo/astrcodey/commit/50a060fa618abfa6a0b1d1dcd82dba725a9f8c31))
- 添加 private 字段至 package.json ([8d2069f4](https://github.com/whatevertogo/astrcodey/commit/8d2069f4a5bf2ce9945425c99f4eff511857405c))
- 更新版本号至 0.1.6 ([8681534d](https://github.com/whatevertogo/astrcodey/commit/8681534d69f4015b4b44c604f196a7cb6f56b118))
- 优化事件处理逻辑，先更新 streaming 状态，避免克隆 event，增强异步处理能力 ([c71b4d94](https://github.com/whatevertogo/astrcodey/commit/c71b4d94da2967f46ad1e802fca63db89951f690))
- 更新 socket2 依赖版本，优化端口绑定逻辑，增加清理旧进程的功能 ([fbd82334](https://github.com/whatevertogo/astrcodey/commit/fbd82334d1b6bf2be62fdc17e30cff676f293e65))
- 优化 HTTP 服务器的 socket 设置，调整监听队列长度，增强非阻塞支持 ([eb766d22](https://github.com/whatevertogo/astrcodey/commit/eb766d22c0490680a38b45758c7519bae3d9f3e6))
- 更新 socket2 依赖版本，优化 session 资源清理逻辑，增强 TurnScheduler 的清理功能 ([cfdbc664](https://github.com/whatevertogo/astrcodey/commit/cfdbc6640ff41834ca37448cda40c5cb396de516))
- 更新 TurnScheduler 和 ServerEventBus，优化后台任务和 turn 完成事件处理逻辑 ([eaeea5d4](https://github.com/whatevertogo/astrcodey/commit/eaeea5d419cc539bcdfeb120410b13e3c5ad803e))
- 绑定 TurnScheduler 到事件总线，处理后台任务完成事件 ([4e6208a2](https://github.com/whatevertogo/astrcodey/commit/4e6208a23acd746665088657648502b549c7600d))
- 添加扩展配置支持，允许通过顶层字段配置各个扩展并支持热重载 ([729bffa6](https://github.com/whatevertogo/astrcodey/commit/729bffa6c41a2a658fb65486820f16c47cd78b9e))
- 添加扩展配置支持，优化配置热更新机制 ([268b3e2a](https://github.com/whatevertogo/astrcodey/commit/268b3e2a6154cc27c9b36879a80c2217f7a3f5e7))
- 更新 README 和 README_CN，优化项目结构描述，增强可读性；调整 TODO.md 中的任务顺序 ([6afed1dc](https://github.com/whatevertogo/astrcodey/commit/6afed1dcbd7daa5f24ff114084a6fe6521ec6671))
- 移除 is_subagent_dir 函数中的 TODO 注释，简化代码 ([82d49a55](https://github.com/whatevertogo/astrcodey/commit/82d49a557d9cc39325eb3df2b34de24a3cbe92a3))
- 优化 prompt_engine 和 session_setup 模块，移除冗余代码并增强可读性 ([3654d49b](https://github.com/whatevertogo/astrcodey/commit/3654d49bf9bf060ad341323bde8a7bc7808b9ffe))
- 优化 DEFAULT_IDENTITY 常量的格式，增强可读性 ([bd277d7f](https://github.com/whatevertogo/astrcodey/commit/bd277d7f2a97cd2ca87131f9be40cc3cb29ce5ce))
- 更新默认身份描述，增强分析性和客观性；优化 switch_mode_tool_definition 函数中的描述信息 ([f649c944](https://github.com/whatevertogo/astrcodey/commit/f649c944aaf4a250ffb08f2f92b49b343b2ce2d0))
- 更新 TODO.md，添加系统提示词固定化和优化后台任务逻辑的描述 ([d8dd9241](https://github.com/whatevertogo/astrcodey/commit/d8dd92414d30be1b4932c653c290b3071226709c))
- 更新 switch_mode_tool_definition 函数中的描述信息，优化计划模式的指导内容 ([e4942690](https://github.com/whatevertogo/astrcodey/commit/e494269052371f658effabc6c2dd024125d06a41))
- 更新 agent_tool_metadata 函数中的提示信息，增强对子 Agent 的指导 ([c3b639fe](https://github.com/whatevertogo/astrcodey/commit/c3b639fe95644a5f7925b08b4204c62f3c069016))
- 增强子 Agent 提示词，添加环境信息和行为规范；更新计划模板和工具定义文档 ([9c6a5a8a](https://github.com/whatevertogo/astrcodey/commit/9c6a5a8afa1758b6d9c62dbae014ee5ba5065027))
- 优化系统提示词构建，添加稳定前缀和动态后缀的支持 ([b7b881fc](https://github.com/whatevertogo/astrcodey/commit/b7b881fc41cdf22d924db024176c4528bd9e764b))
- 添加 todo 列表的渲染和摘要功能 ([f5af439b](https://github.com/whatevertogo/astrcodey/commit/f5af439b9d5b90e9d981aa050ee00a6a14832de2))
- 添加 session 生命周期管理功能，支持资源清理 ([c7b58d1b](https://github.com/whatevertogo/astrcodey/commit/c7b58d1ba0fc7681a4f875069746ebb4b7eed70f))
- 添加对 img 标签的支持，优化 Markdown 渲染组件 ([b3e1e5a2](https://github.com/whatevertogo/astrcodey/commit/b3e1e5a2ab2caf0322f0d9125d81a634b5995d55))
- 添加子 Agent 会话回收通知机制 ([8146a03b](https://github.com/whatevertogo/astrcodey/commit/8146a03bb6d5624d3d91d27aa53992d4451c217f))
- 优化消息列表自动滚动逻辑，使用虚拟化滚动到最后一项 ([30238090](https://github.com/whatevertogo/astrcodey/commit/30238090447dad35c57de67a072c98dc214d8ceb))
- Feat: 添加对 tauri.localhost 的 CORS 支持，优化开发环境
feat: 在构建前终止正在运行的 sidecar 进程，避免 Windows 上的锁定问题
feat: 支持在 Tauri 环境中动态解析 fetch 函数
feat: 增加等待 Vite 开发服务器的功能，提升开发体验
fix: 优化 sidecar 进程的关闭逻辑，确保子进程树被正确终止 ([daf68d01](https://github.com/whatevertogo/astrcodey/commit/daf68d019acb60bc321ec2a3505b658b035184c3))
- 添加 abort 防抖处理，优化用户体验 ([62d84ab2](https://github.com/whatevertogo/astrcodey/commit/62d84ab2e3aa96fc9f92656f30569c5fe4754920))
- 添加流式消息快照支持，优化会话和事件流处理 ([289b04ba](https://github.com/whatevertogo/astrcodey/commit/289b04ba0e5a6035bd93960153e89562030c068c))
- 优化流式传输和长对话性能 ([c4554c76](https://github.com/whatevertogo/astrcodey/commit/c4554c76a6a1410f0e8f34461b44a7580d2e7c37))
- Enhance session management with active execution tracking ([b07dcdf9](https://github.com/whatevertogo/astrcodey/commit/b07dcdf903f27a2a56530de13db7cce5bff985ab))
- 添加 session 存储目录支持，优化工具与会话的交互 ([357d78bf](https://github.com/whatevertogo/astrcodey/commit/357d78bfea9ac33fad3f7359fc26abe007d63edb))
- 新增小模型配置支持，优化事件日志性能，增强测试覆盖 ([93ecbb98](https://github.com/whatevertogo/astrcodey/commit/93ecbb989d45e884d3d889dbf00fa3fd92f937ad))
- 优化会话管理，支持子会话工具策略，增强工具注册功能 ([02ee90ae](https://github.com/whatevertogo/astrcodey/commit/02ee90ae3d182ae7ab2e8d15b183e3505542be02))
- 添加结构化 UI 渲染协议文档，优化前端渲染支持 ([e768f1d6](https://github.com/whatevertogo/astrcodey/commit/e768f1d66dc7baf5efffca827ea42ad4fc40d75f))
- 添加工具结果 metadata 中的摘要文本键名，并实现摘要提取功能 ([5c7b1254](https://github.com/whatevertogo/astrcodey/commit/5c7b1254c78d8dacde1a76cfad9cbe96dd4221ae))
- 优化 CommandHandler 中的会话管理，简化事件发射逻辑 ([379cf7b7](https://github.com/whatevertogo/astrcodey/commit/379cf7b7f6b9b9d53e0055024358151fa38fdea2))
- 在 LiveStreamState 中添加 drained 字段，优化 stale 事件排空逻辑 ([983e87e1](https://github.com/whatevertogo/astrcodey/commit/983e87e1b8d1a63a3d6a2a59f04bd46fb4cba683))
- 增强 ServerSystem 结构，添加事件总线并优化会话管理 ([a1e07a9f](https://github.com/whatevertogo/astrcodey/commit/a1e07a9f43a4df3d51368075c2c5c4195ecdd927))
- **server**: 添加 spawn_server_system 统一核心组件组装 ([d78954a3](https://github.com/whatevertogo/astrcodey/commit/d78954a3459a0f0a6b77340388d14ec89b38c9ed))
- **context**: 导出 COMPACT_SUMMARY_MARKER 常量及 is_compact_summary_text 函数 ([25459738](https://github.com/whatevertogo/astrcodey/commit/25459738f1cdc851efc8f9dc6a7e010bb20209a0))
- 添加对 agent 工具调用的原始 JSON 参数支持，优化前端和后端交互 ([b3a9de86](https://github.com/whatevertogo/astrcodey/commit/b3a9de86c87672e46dd7f8960cc078ae0dc6da72))
- **agent**: 为工具调用添加原始参数结构化展示 ([3cd1b405](https://github.com/whatevertogo/astrcodey/commit/3cd1b4052fd3055cd3b213de6fb6b4992fd3022a))
- 更新工具描述和使用说明，增强用户指导 ([8583ac88](https://github.com/whatevertogo/astrcodey/commit/8583ac8872ded5bb06dd2aa32bdd9804b4c8b0b6))
- **chat**: 为 agent 工具调用添加结构化参数展示 ([6be9c678](https://github.com/whatevertogo/astrcodey/commit/6be9c678eec9a1ceaab840dba8f8b59e85de1d6d))
- **schema**: 添加 HTTP 插件权限集配置，支持 fetch 操作的允许与拒绝 ([c887a28a](https://github.com/whatevertogo/astrcodey/commit/c887a28a4874150350f9656a2d189a4d27303594))
- **tui**: Implement render_spec for markdown and scrollback entries ([d73d19bc](https://github.com/whatevertogo/astrcodey/commit/d73d19bc159a3a5157689a6658e32cbcd635c5cf))

### 🐛 Bug Fixes

- 修正 reviewer.md 中的提示词，确保一致性；更新 plan_entry.md 中的模板描述 ([d117cda0](https://github.com/whatevertogo/astrcodey/commit/d117cda0411c9ccca63966ea63d40f623a199f0b))
- 修复测试模块中的语法错误 ([6e3bc7cb](https://github.com/whatevertogo/astrcodey/commit/6e3bc7cb231bd0572394fef93052cc8cb0ddae29))
- 修复 CI 中的 clippy 和 test 失败问题 ([040e14d8](https://github.com/whatevertogo/astrcodey/commit/040e14d857ceab1f9d65841021300ee065f54ed1))
- **session**: 移除工具对 hostpaths 的回退依赖，消除子会话空壳目录 ([b2a4cf20](https://github.com/whatevertogo/astrcodey/commit/b2a4cf201397b8d471b92624b19e196b05d48be6))
- 修复 plan_template.md 文件末尾缺少换行符 ([4b8e5c59](https://github.com/whatevertogo/astrcodey/commit/4b8e5c59cc96396afb09a06b2cceb00d301a5231))
- **server**: 统一 can_request_compact 逻辑，修复 SSE 流与快照不一致 ([90d8491b](https://github.com/whatevertogo/astrcodey/commit/90d8491beb0992248e4e1594eedd6425847acacb))
- 移除不必要的子代理收集逻辑，优化会话 ID 列表 ([944da39d](https://github.com/whatevertogo/astrcodey/commit/944da39d23e28385f77ae95c9aa492e1f367acbb))
- 更新版本号至 0.1.3 ([23eb7ef6](https://github.com/whatevertogo/astrcodey/commit/23eb7ef6bbf0ee29968e6146d000cbf03867656b))
- 更新计划条目和模板文档，增强可读性和准确性 ([baeb567e](https://github.com/whatevertogo/astrcodey/commit/baeb567e408fbe47909e8c9368a4dd1c2aeb6776))
- 更新计划条目文档，调整标题和格式，增强可读性 ([6777f4be](https://github.com/whatevertogo/astrcodey/commit/6777f4bebcf572737aa51d2519b5cdc84acec8fe))
- 增强重试逻辑，添加传输层错误最大重试次数配置，并更新相关文档 ([dfd4f23f](https://github.com/whatevertogo/astrcodey/commit/dfd4f23fb4709e5e1175e4b939e13f48b0a001dc))
- 更新工具描述和使用说明，增强可读性和准确性 ([08156787](https://github.com/whatevertogo/astrcodey/commit/0815678797ecfb8302c61486e7c7b257f6baf4a8))
- 优化 AnthropicProvider 的事件处理逻辑，添加工具调用 ID 映射 ([59349b2d](https://github.com/whatevertogo/astrcodey/commit/59349b2db81bdcc1cef6320e39d8641d351f6919))
- 自动补全 Anthropic API 端点的版本段，并更新配置文档说明 ([a4c13acc](https://github.com/whatevertogo/astrcodey/commit/a4c13acc926a8c47c551f16628bd70ae868d775c))
- 增强 SSE 响应解析，添加数据行检查和内容预览 ([acf46916](https://github.com/whatevertogo/astrcodey/commit/acf4691644cd13de819c2351a0ba6c1c200d406f))
- 增强 CompactCircuitBreaker 的注释以提高可读性 ([138bde89](https://github.com/whatevertogo/astrcodey/commit/138bde894275a73b4bfc552b3de878dadd9a11bb))
- Fix: 更新工具结果摘要预览字符数限制，调整为 600
fix: 增加工具结果持久化逻辑注释，明确处理流程 ([b630309b](https://github.com/whatevertogo/astrcodey/commit/b630309b74b3b680370a850b5058cfa30efe6e31))

### ♻️ Refactoring

- **storage**: 拆分 EventStore 为 EventReader + EventStore，利用 trait upcasting 简化类型转换 ([af5231ae](https://github.com/whatevertogo/astrcodey/commit/af5231ae38290b9cd09dead173a1954e6a42a1ae))
- 重构代码结构，优化职责划分和错误处理 ([4826c658](https://github.com/whatevertogo/astrcodey/commit/4826c6584f50ed1a508435d555320f95d5241553))
- 优化模型测试和会话控制逻辑，简化代码结构 ([397f1521](https://github.com/whatevertogo/astrcodey/commit/397f1521651273d55ae18641e2668c41e5f7e2a5))
- **server**: 抽离 turn 调度逻辑到独立的 TurnScheduler 模块 ([12176627](https://github.com/whatevertogo/astrcodey/commit/1217662745d582561356787007af230f494306b9))
- 移除 BackgroundTaskPanel 组件，优化 ChatView 结构 ([4ddd3de5](https://github.com/whatevertogo/astrcodey/commit/4ddd3de50fc9b490c348ffd4e6a35121d8ad1013))
- EventFanout 引入背压控制，Session 拥有独立 LLM provider ([587b86b9](https://github.com/whatevertogo/astrcodey/commit/587b86b913da36961332c9c6b4592bd3e1216862))
- 更新计划条目，增强实施前的审核和批准流程 ([f9355b95](https://github.com/whatevertogo/astrcodey/commit/f9355b95f43ab625a508211e42f28289eef07f1e))
- ToolCallCompleted 携带完整 arguments，移除 patch_tool_args 缓存 ([7722187d](https://github.com/whatevertogo/astrcodey/commit/7722187d03bc80289f07f810f0d7519d689547c4))
- 优化 AgentSessionStatusDto 的转换逻辑 ([f68ebb3c](https://github.com/whatevertogo/astrcodey/commit/f68ebb3ca308d1a21aa52e3f341da0b80cda764b))
- **server**: Delete_project 逻辑下沉到 CommandHandle ([7cb7c5b5](https://github.com/whatevertogo/astrcodey/commit/7cb7c5b537bd1fa36069eeaa37ad63446f767828))
- 用 From impl 替代 agent_status_to_dto 手动映射 ([fb04fc8b](https://github.com/whatevertogo/astrcodey/commit/fb04fc8b77b1d9652076edbc0b0a47d2b7140ae3))
- 删除冗余的 server 入口计划文档 ([7a008fc7](https://github.com/whatevertogo/astrcodey/commit/7a008fc7c806392b9d3e88bbc3333514e5a96b17))
- **server**: ACP 入口使用 spawn_server_system 替代手动组装 ([95c799c4](https://github.com/whatevertogo/astrcodey/commit/95c799c4a38de2add5107d98e6d763d8e48f4e0b))
- **cli**: Transport.rs 使用 spawn_server_system 替代手动组装 ([473e7748](https://github.com/whatevertogo/astrcodey/commit/473e7748990901d286833695c89fd5b38a0df7cd))
- **server**: Main.rs 使用 spawn_server_system 替代手动组装 ([320bfb63](https://github.com/whatevertogo/astrcodey/commit/320bfb6361a7bb2395d417ea90ab61afe6703f7b))
- **server**: Http_main.rs 委托给 run_http_server，消除重复网络/停机代码 ([acb2e0af](https://github.com/whatevertogo/astrcodey/commit/acb2e0afb877e491c75905ad8b729e855ccdb2e2))
- **cli**: Handle_event.rs 使用 astrcode-context 的 is_compact_summary_text ([a79f1628](https://github.com/whatevertogo/astrcodey/commit/a79f16285859f1cfecf9d058e3ba4f112e1a3bb3))
- **server**: Snapshot.rs 使用 astrcode-context 的 is_compact_summary_text ([c9df8e93](https://github.com/whatevertogo/astrcodey/commit/c9df8e93f3c058808ff8ac908fbdbad006ebdb01))
- **event**: 用无容量 fan-out 替代 broadcast，前端后台任务面板只显示运行中 ([422abeda](https://github.com/whatevertogo/astrcodey/commit/422abeda7458e9431f0e08f8cb81ef176db55c6b))

### 📝 Other

- Fmt ([5566e388](https://github.com/whatevertogo/astrcodey/commit/5566e388aa081a1416926a62b023cad3940a73a9))
- Refactor conversation handling and improve message queuing

- Updated the `conversation_to_dto` function to ensure compact boundary blocks are placed before retained messages.
- Added tests to verify the order of compact summaries and retained messages in conversation snapshots.
- Enhanced the HTTP server to mask the auth token in logs for security.
- Refactored the SSE stream handling to improve clarity and efficiency, including the introduction of a new `notification_to_sse_items` function.
- Implemented a queuing mechanism for messages in the frontend, allowing users to see queued messages while waiting for processing.
- Updated the InputBar and MessageList components to reflect the new queued messages state.
- Improved the ToolCallBlock component to handle tool details more effectively. ([0ceaa990](https://github.com/whatevertogo/astrcodey/commit/0ceaa990d1e50d7e2ee710cb9ebd67e6fb160c1c))
- Update README.md ([afb5e18a](https://github.com/whatevertogo/astrcodey/commit/afb5e18ada5dd0f8d5f8d6c5f91b60df9b4f79f8))
- Update README_CN.md ([b486a407](https://github.com/whatevertogo/astrcodey/commit/b486a4074284302e0bc145a69b3f46b435e02229))
- 🎨 refactor(frontend): 重构设计系统配色和交互样式

引入 Inter 和 Outfit 字体，采用橙色作为强调色，统一各组件的交互态样式：
- 为按钮添加 active 态缩放效果（active:scale-[0.98]）
- 统一间距使用具体数值（如 gap-[16px]）替代 Tailwind 语义类
- 为选中/激活态添加边框高亮（border-l-[3px] + accent-strong）
- 调整基础字号（15px）和行高（1.7）以提升可读性 ([1ba9167e](https://github.com/whatevertogo/astrcodey/commit/1ba9167eb35698484141eeecb444bc0696c00236))
- ♻️ refactor(config): 移除 LLM temperature 配置支持

统一使用各 API 提供的默认温度值，简化配置和代码。

crates/astrcode-core/src/config
- 移除 raw.rs 的 llm_temperature 字段
- 移除 effective.rs 的 temperature 字段
- 移除 resolve.rs 的 temperature 解析和测试

crates/astrcode-core/src/llm.rs
- 从 LlmClientConfig 移除 temperature 字段

crates/astrcode-ai/src/providers
- anthropic.rs: 移除 temperature 参数设置
- google_genai.rs: 移除 temperature 参数设置
- openai.rs: 移除 apply_temperature 方法和 reasoning 请求跳过逻辑

crates/astrcode-storage/src/config_store.rs
- 添加自动创建默认配置文件
- 添加重写回填新字段功能

docs/configuration.md, docs/configuration_cn.md
- 移除 llmTemperature 配置说明
- 更新示例配置使用 llmMaxRetries ([79c2b527](https://github.com/whatevertogo/astrcodey/commit/79c2b5279f095a3b69e0fa7e2f65360f7efe50a7))

## [0.1.4] - 2026-05-22

### ✨ Features

- 增强 compact 系统，新增反应式 compact、熔断器和 keep_recent_turns 配置 ([77de3758](https://github.com/whatevertogo/astrcodey/commit/77de3758fcf9ddf5c0d40371908c5501063a99ad))
- 优化事件归约逻辑，调整非持久事件处理方式 ([f9682a1a](https://github.com/whatevertogo/astrcodey/commit/f9682a1a61f691b4ebd3942eea7bdd1235750ae0))
- 改进 compact 功能的 UI 体验和输入队列机制 ([17e65f76](https://github.com/whatevertogo/astrcodey/commit/17e65f76058c86e2f08b63e3a2db5c757f7d810f))
- 添加对 compact summary 消息的支持，转换为系统角色并更新相关逻辑 ([59375f84](https://github.com/whatevertogo/astrcodey/commit/59375f84226a73d1f8d2026130dffe0e02c9972e))

### 🐛 Bug Fixes

- 更新 switch_mode_tool_definition 的描述，修正语句以提高可读性 ([c9eb7201](https://github.com/whatevertogo/astrcodey/commit/c9eb72015ea6e81003fdfb75d1cf0564b98c6225))
- 移除对 trivial 一步工作和简单任务的警告说明 ([58c297de](https://github.com/whatevertogo/astrcodey/commit/58c297de6172c83eea60658d41c5d1ccea89bb93))
- 修复代码格式问题 ([04f42d3b](https://github.com/whatevertogo/astrcodey/commit/04f42d3bb56c7049adbdbc2e31ef25fd483944cf))
- 更新 compact 默认保留最近完整 turn 数为 1，修复相关逻辑 ([1c4d92d5](https://github.com/whatevertogo/astrcodey/commit/1c4d92d580332c1cee13ced7077b21f2b83f8d52))
- 将测试模块移到文件末尾，修复 clippy 警告 ([11f858b1](https://github.com/whatevertogo/astrcodey/commit/11f858b1945c0446e0c8f2dbd97410678eb757c4))
- 修复代码审查中的问题 ([d0aaefb9](https://github.com/whatevertogo/astrcodey/commit/d0aaefb9ff73e324711c209dcb0552597edac95c))

### ♻️ Refactoring

- 重构输入排队逻辑，由服务端统一管理 ([27b5dd8b](https://github.com/whatevertogo/astrcodey/commit/27b5dd8b4a652dc5ce5f1747a6abd431e9c1fa93))
- 优化 snapshot.rs 代码质量 ([51045c8b](https://github.com/whatevertogo/astrcodey/commit/51045c8ba716de2301f5daf39ec53d4e00b95999))

## [0.1.3] - 2026-05-21

### ✨ Features

- 更新版本号至 0.1.3，并添加安装说明 ([5fe4d543](https://github.com/whatevertogo/astrcodey/commit/5fe4d54317078af5bb6437e1954d7ec43060c8d7))
- 将 Memory 扩展改为项目级存储 ([7db19677](https://github.com/whatevertogo/astrcodey/commit/7db19677b378876bdc526781e5906671b113dff1))
- 重构内存存储管理，使用 MemoryStorePool 以支持项目级存储 ([327d8fce](https://github.com/whatevertogo/astrcodey/commit/327d8fce9c6cfa8df490248466e88a76cde2dea3))
- 添加服务端 UI 选择器和模型选择流程 ([f9f1ee55](https://github.com/whatevertogo/astrcodey/commit/f9f1ee55570b886174f8d188d9738b3df5f2e8d4))
- 优化代码格式，提升可读性 ([3473b683](https://github.com/whatevertogo/astrcodey/commit/3473b683acce1500c7f7899d881ed126673112b3))
- **todos**: 移除技术债务部分并更新待办事项 ([6aef9890](https://github.com/whatevertogo/astrcodey/commit/6aef98906ad03544e9ca39ced552ee6c5cb73bae))
- **todos**: 移动 Memory 系统到已完成功能列表 ([dd69553a](https://github.com/whatevertogo/astrcodey/commit/dd69553ad4abe324a23e02a0df3a271f21c3bb87))
- **memory**: 在 MemoryDeleteHandler 中添加删除事件的通知功能 ([785a29e1](https://github.com/whatevertogo/astrcodey/commit/785a29e1f619550e4c3efc0c1d5f5c59a458b18c))
- **memory**: 实现 mem0 启发的记忆优化和增量提取 ([66f50ebc](https://github.com/whatevertogo/astrcodey/commit/66f50ebc0d9916117b68116d8c85ba0852d970ea))
- **app**: 添加终端重置标志以支持会话切换后的清屏 ([03d931ba](https://github.com/whatevertogo/astrcodey/commit/03d931baa75d97abf3f976f50f27b3de22ebaca3))
- **render**: 引入 RenderSpec 结构化渲染协议替代工具结果硬编码展示 ([f1978505](https://github.com/whatevertogo/astrcodey/commit/f1978505de0d1454ef269f0656b83fad7c58e30f))
- **extension**: Add extension lifecycle management and memory pipeline system ([f142c75d](https://github.com/whatevertogo/astrcodey/commit/f142c75d1b154e9d80351461e2cc6ce05d694c9c))
- **server**: Add extension management HTTP API and runtime reload support ([4f5a85e3](https://github.com/whatevertogo/astrcodey/commit/4f5a85e34ce0ee76e762beacd061727bee94c1da))
- **extension**: Add Codex-style persistent memory extension ([8b62e57c](https://github.com/whatevertogo/astrcodey/commit/8b62e57ca1095c253ba8b2aedc49f934726ee345))
- **extension**: Add plugin data directory capability ([afa95952](https://github.com/whatevertogo/astrcodey/commit/afa95952061d6d0fac38299d77bc89f27f060900))
- **extension**: Add plugin event system for namespaced, validated events ([dc414952](https://github.com/whatevertogo/astrcodey/commit/dc4149523c01deaa4342a0ef3b85bac2601faf40))
- 添加小模型配置支持，增强配置管理与模型选择功能 ([b7918492](https://github.com/whatevertogo/astrcodey/commit/b79184920cf9912711d98eb2680820cc64bc62ba))
- 添加 arc-swap 依赖并优化 SessionRuntimeServices 中的配置管理 ([f0ba5442](https://github.com/whatevertogo/astrcodey/commit/f0ba5442ed6fdd0e4b61a7e197fc1364d1c3ff5b))
- **transientHint**: Add transient hint for queued inputs in TopBar and conversation state ([014cd2d8](https://github.com/whatevertogo/astrcodey/commit/014cd2d85a4bcd0dd53652133ac79612979ecad7))
- **handler**: Implement input queuing for sessions during active turns ([3264d533](https://github.com/whatevertogo/astrcodey/commit/3264d533c8617b66e6e6e47ba1dacfb1811bb3c3))

### 🐛 Bug Fixes

- 更新版本号至 0.1.3 ([327f2f80](https://github.com/whatevertogo/astrcodey/commit/327f2f805ef2d1b1305c6e9ca798e9c0d2cec233))
- 修复大小写更新后的测试断言 ([137f0c97](https://github.com/whatevertogo/astrcodey/commit/137f0c97c19fe536162ec413683a7b1b4ca8a868))
- Revert incorrect plugin-to-extension rename in tauri plugin API calls ([33f3675b](https://github.com/whatevertogo/astrcodey/commit/33f3675b8a6627088e829437c3b5fafc227a449c))
- 更新默认配置中的模型参数以提高性能 ([8ac6465f](https://github.com/whatevertogo/astrcodey/commit/8ac6465f53d3dd0bd38d71f8e664e5827c6a4329))
- 更新默认配置中的模型参数以优化性能 ([78762d16](https://github.com/whatevertogo/astrcodey/commit/78762d16901bc939002b698cae3327de43f66219))
- **tests**: Improve assertion formatting in concurrent_prompt_accepts_one_and_queues_one test ([990dc96b](https://github.com/whatevertogo/astrcodey/commit/990dc96bf19ebf48ea2be0e55b665a8468bdf76a))
- **test**: Update concurrent prompt test for input queuing behavior ([ec6de489](https://github.com/whatevertogo/astrcodey/commit/ec6de489921377e9f26c39e11f82a1dec3973037))
- **storage**: Optimize session summary listing with pre-fetched session IDs ([ae73c34a](https://github.com/whatevertogo/astrcodey/commit/ae73c34a5f2bb8a3f27283310acb1c1aed76d608))
- **terminal_tool**: Format action_list function parameters for clarity ([59d63c96](https://github.com/whatevertogo/astrcodey/commit/59d63c96e671cffc6b2eb652f2c6777ae16291a5))

### ♻️ Refactoring

- Move MCP config path functions from hostpaths to MCP extension ([ee37839e](https://github.com/whatevertogo/astrcodey/commit/ee37839e1a1771e9a1c89403ca6e83c9bd84a34b))
- **extension**: Streamline function signatures and improve code readability ([63d00d97](https://github.com/whatevertogo/astrcodey/commit/63d00d970513de8806a34b63d2fb22164915497c))
- **config**: Simplify extension state handling in RuntimeSection ([eb84d70d](https://github.com/whatevertogo/astrcodey/commit/eb84d70d5d8225a3cab038ced3e4862ac72d0f95))
- Rename plugin references to extension in codebase ([c87842e8](https://github.com/whatevertogo/astrcodey/commit/c87842e83ac1d6d66e447899295e0c9b1146d6c2))

### 📝 Other

- Update README.md ([eae2fe7d](https://github.com/whatevertogo/astrcodey/commit/eae2fe7df77fda658273c5de5e3f067429789daf))
- Update README_CN.md ([1785bc74](https://github.com/whatevertogo/astrcodey/commit/1785bc748343f876bebec030351c10dd0085bd67))

## [0.1.2] - 2026-05-21

### ✨ Features

- **terminal_tool**: Add session isolation and idle timeout management ([0bce7b53](https://github.com/whatevertogo/astrcodey/commit/0bce7b5302795fdd9e1bc3ef77508c1651187364))
- Introduce TerminalTool for persistent PTY terminal management ([81a86b19](https://github.com/whatevertogo/astrcodey/commit/81a86b199bc5484964aa9e335defde25b0b6d282))
- **server**: Add idle recap mechanism to actor main loop ([583d2bd8](https://github.com/whatevertogo/astrcodey/commit/583d2bd8855b2d3667faa1a24d3be093c07d6339))

### 🐛 Bug Fixes

- **terminal_tool**: Update last activity timestamp on read operations ([378133a2](https://github.com/whatevertogo/astrcodey/commit/378133a210276f1293d97be8f788d08b4ac04441))
- **tools**: Resolve clippy warnings in shell_tool ([36991ba7](https://github.com/whatevertogo/astrcodey/commit/36991ba7417fe246ab07b34ebf804b122caa7111))
- **handler,cli**: Handle unknown slash commands as regular prompts ([6b689e8f](https://github.com/whatevertogo/astrcodey/commit/6b689e8fa05cac5b5ee8b53a76257ae274b06495))
- Create npm output dir before writing package metadata ([fafa61ea](https://github.com/whatevertogo/astrcodey/commit/fafa61ea78591ccc3f56e1b3280484715416eb4e))

### ♻️ Refactoring

- **tools**: Clarify tool prompt metadata rendering rules and remove always_include ([065ca83d](https://github.com/whatevertogo/astrcodey/commit/065ca83db787787c77bebb46baf76792a35a1e5d))

## [0.1.1] - 2026-05-20

### ✨ Features

- **cli**: Make eval command optional via dev-mode feature ([23105ec6](https://github.com/whatevertogo/astrcodey/commit/23105ec68c036ceb92dbc84bce3dbef7fc8dcceb))
- 添加 eval 评测用例和配套 fixture ([22cd644b](https://github.com/whatevertogo/astrcodey/commit/22cd644b29975875528a12ac3eb1f9e4ffc0d733))
- 添加自定义消息类型支持，增强消息渲染功能 ([36493370](https://github.com/whatevertogo/astrcodey/commit/36493370cbf793f615b4f9964f8df2c159aa274a))
- Eval 存储隔离与自定义消息渲染管线 ([8c7a0362](https://github.com/whatevertogo/astrcodey/commit/8c7a0362a65bf7cd7f74306c2296e90474aae8df))
- 添加 chrono 依赖并优化会话选择器的工作目录处理逻辑 ([73e33083](https://github.com/whatevertogo/astrcodey/commit/73e330836d53cd89d8278d36945859337b3f532e))
- 新增 eval 评测框架并重构子 agent 状态显示 ([d083b26d](https://github.com/whatevertogo/astrcodey/commit/d083b26da074c0cd1dac8c2e05a1328de1cc6796))
- 添加异步模式完成后向父会话注入消息的功能；更新相关结构体和逻辑 ([3c33a9d2](https://github.com/whatevertogo/astrcodey/commit/3c33a9d2819afef3085bbcb2a6ba4bb0ded2824d))
- **projection**: 支持生成对话摘要的事件负载处理 ([1d6e5426](https://github.com/whatevertogo/astrcodey/commit/1d6e5426b0caa672093ff73245e71ebe7b3e6ac7))
- **cli**: 实现 /recap 命令生成对话摘要 ([b4e582b4](https://github.com/whatevertogo/astrcodey/commit/b4e582b4496f26246171992aa41db3020b7adf7f))
- **session**: 实现会话 fork 功能 ([139b78a1](https://github.com/whatevertogo/astrcodey/commit/139b78a1692c2a1419b5872be8bcd15112edf588))
- **plugin**: 实现插件状态栏功能 ([43514845](https://github.com/whatevertogo/astrcodey/commit/43514845fa18c3edbe366f53bbacaafe3849998e))
- 增加后台任务完成回调支持，允许调用方处理结果 ([368a512e](https://github.com/whatevertogo/astrcodey/commit/368a512ee9296461ca1dbbbd7fe6a4de18ad63fb))

### 🐛 Bug Fixes

- **eval,cli**: Improve error handling and metrics validation ([a32cf89e](https://github.com/whatevertogo/astrcodey/commit/a32cf89ea506c1a26a492091c1f88225c7d751a5))
- 修复多线程并发调用时的进程级副作用问题 ([3ac7d5a0](https://github.com/whatevertogo/astrcodey/commit/3ac7d5a0cad903472b69970f9e69c2e162e7babe))
- Add Backend trait import for Windows build and format InputBar.tsx ([82afa155](https://github.com/whatevertogo/astrcodey/commit/82afa15533efa69fa38778d7575a786a6417307b))
- 优化事件处理逻辑，避免空内容时的空行插入；增强子 Agent 状态跟踪与显示 ([caf79a89](https://github.com/whatevertogo/astrcodey/commit/caf79a89c153c5c46098e2a10e6613a04603358b))
- 调整性能优化项的位置，确保待办事项的清晰性 ([e6ed3e23](https://github.com/whatevertogo/astrcodey/commit/e6ed3e23abf6280fe4d298b80782fba6dbad7487))
- **tui**: 优化用户消息显示，添加背景样式；调整子 agent 工具调用的 scrollback 逻辑；更新主题样式以支持用户背景 ([3590ffa9](https://github.com/whatevertogo/astrcodey/commit/3590ffa9ac6408c4c507913f6873ef2f5556b4f2))
- 调整待办事项优先级，优化外部依赖引入配置 ([3d071eec](https://github.com/whatevertogo/astrcodey/commit/3d071eec7d3a110455f12d39624e36f469361d8c))
- 添加缓存标记以优化消息处理，增强工具模式的缓存控制 ([312c397f](https://github.com/whatevertogo/astrcodey/commit/312c397fa6799396574a100217746b7a4d463475))
- 修复系统规则描述，添加编号以增强可读性；调整内存读取警告日志格式；重新排列工具调用 ID 引用 ([d0889660](https://github.com/whatevertogo/astrcodey/commit/d0889660b37405f955f48aa7e8f53ade07c5f73b))
- **wasm**: 增强内存和表增长限制检查，添加警告日志 ([11c61cbb](https://github.com/whatevertogo/astrcodey/commit/11c61cbb72fbf2c839180068ffef99e4d81325ba))
- 延迟写入 StreamHeader，避免空块显示 ([098f4467](https://github.com/whatevertogo/astrcodey/commit/098f4467782520b06d13cecaafd8171e668ec7ab))
- 修复中途消息处理，移除不必要的事件传递 ([3261421f](https://github.com/whatevertogo/astrcodey/commit/3261421f2e15c195053c832f3ef815943593d1d9))

### ♻️ Refactoring

- 优化 MessageBody::with_custom 方法的参数格式 ([b648ee61](https://github.com/whatevertogo/astrcodey/commit/b648ee61107f0890abeda5153f23a8ac16607335))

### 📝 Other

- Add integration tests for ServerSessionOperations and enhance session management

- Introduced integration tests for the `submit_turn` method in `ServerSessionOperations`, covering both synchronous and asynchronous paths.
- Implemented a mock LLM provider to simulate responses during tests.
- Enhanced `SessionRuntimeServices` to provide access to session operations capabilities.
- Updated `ToolRuntimeCapabilities` and `TurnRunner` to include session operations for agent tools.
- Improved session repository to handle recycling and restoring of sessions more effectively, including searching for recycled sessions across multiple directories. ([596b11ed](https://github.com/whatevertogo/astrcodey/commit/596b11edcaa3d1c8a60fc70388565e9b4d431fed))
- 🔒 fix(server): run.json 设置 600 权限防止 auth token 泄露 + SSE 流状态重构 + 工具元数据补全

crates/astrcode-server/src/http/server.rs
- 写入 run.json 后设置 600 权限（Unix），防止同机用户读取 auth token

crates/astrcode-server/src/http/stream.rs
- 将 SSE live stream 的匿名元组状态提取为 LiveStreamState 结构体，提高可读性

crates/astrcode-tools/src/files/read.rs
- 补充 lineTruncated / charTruncated 元数据，区分截断来源

crates/astrcode-tools/src/files/grep.rs
- 修正 offset 参数描述，说明单位随 outputMode 变化

crates/astrcode-tools/src/files/find.rs
- 修正 max_results 默认值注释（500 → 100）

crates/astrcode-tools/src/shared.rs, shell_tool.rs
- 去重 tool_call_id 函数（shell_tool 改为复用 files::shared 中的实现） ([8b2d1ac4](https://github.com/whatevertogo/astrcodey/commit/8b2d1ac4d8eb21c1876443663833756a6c74e12f))
- ✨ feat(session): 支持中途消息注入和 step 级生命周期钩子

crates/astrcode-protocol/src/commands.rs
- 新增 InjectMessage 命令，向 active turn 注入中途 UserMessage

crates/astrcode-server/src/handler/mod.rs
- 处理 InjectMessage 命令，submit_prompt 在 turn 运行时自动降级为中途注入

crates/astrcode-cli/src/tui/mod.rs
- 流式期间用户输入不再静默忽略，改为通过 InjectMessage 注入

crates/astrcode-session/src/turn_runner.rs
- 订阅 session broadcast，在 step 边界 drain 中途 UserMessage 注入 LLM 上下文
- 新增 StepStart/StepEnd 钩子调用点

crates/astrcode-core/src/extension.rs
- 新增 StepStart / StepEnd 扩展事件

crates/astrcode-extensions/src/wasm_api.rs
- 为 StepStart/StepEnd 分配 WASM discriminant

crates/astrcode-server/src/session_spawner.rs
- 回退 submit 的冗余参数 ([247c5e3c](https://github.com/whatevertogo/astrcodey/commit/247c5e3c27099bb1905ddbbef70b560ce0a1abb5))
- Update README_CN.md and documentation to reflect codebase growth and new features

- Increased Rust codebase to ~54k lines and TypeScript to ~4.8k lines.
- Added default shell tool timeout configuration.
- Enhanced agent settings to include shell timeout.
- Updated session management to reflect new event naming conventions.
- Improved documentation on project structure, CI/CD workflows, and session lifecycle.
- Added keyboard shortcuts and status bar registration features for extensions.
- Refined tool execution strategies and background task handling. ([47c3a0fb](https://github.com/whatevertogo/astrcodey/commit/47c3a0fb5c9d17b4447c27a9b97389045a701b23))
- Update README.md ([90f3e30a](https://github.com/whatevertogo/astrcodey/commit/90f3e30a8da738eb06475446e4365f766234df97))

## [0.1.0] - 2026-05-20

### ✨ Features

- **tui**: 添加 Ctrl+C 二次确认退出功能，优化退出体验 ([95be0b25](https://github.com/whatevertogo/astrcodey/commit/95be0b25ca2aee790379037276fb2fa485b47d40))
- **tui**: 添加会话选择器功能，支持会话筛选与选择 ([a22dc334](https://github.com/whatevertogo/astrcodey/commit/a22dc334f9c7736c7069e14fe9fa25d986af7889))
- **tui**: Add unified diff support for edit and write tools ([ee18ac65](https://github.com/whatevertogo/astrcodey/commit/ee18ac65f88bfe0a2ab4002542726c6999311161))
- **tui**: Add transcript reflow on resize — eliminate line swallowing ([0af740d5](https://github.com/whatevertogo/astrcodey/commit/0af740d5bc44f61205c796195419f8b3fa7cc042))
- **tui**: Codex-style compact tool display ([ca280f5a](https://github.com/whatevertogo/astrcodey/commit/ca280f5a6e1f4bd56669368b0a8999a1cb89d864))
- **tui**: DECSTBM scroll region + codex-style visual overhaul ([a6b53c99](https://github.com/whatevertogo/astrcodey/commit/a6b53c99d6a81d7af44d3f7ceeee523554a088cc))
- **cli**: Complete TUI rewrite Phase 7+8 ([9bf723e8](https://github.com/whatevertogo/astrcodey/commit/9bf723e8fadaef462cf5fa222e5f78c5a2fbad87))
- **cli**: Add tui_v2 skeleton — Component/Container/Overlay, FrameRequester, AdaptiveChunking, ToolRenderer/MessageRenderer registries ([9483d876](https://github.com/whatevertogo/astrcodey/commit/9483d87636bbdb20e428c25d99c47c926f84b17f))
- **prompt**: 实现系统提示词 KV 缓存分组，拆分为多条 system message 以利用前缀缓存 ([39bf0fc5](https://github.com/whatevertogo/astrcodey/commit/39bf0fc5ba3167b865a06132e67b218eea2177e4))
- 更新待办事项，标记智能压缩策略和性能优化为已完成，添加 AgentTeam 项目 ([6a369afe](https://github.com/whatevertogo/astrcodey/commit/6a369afe7b9c791b4ddc6d5e7c06bc449ee2689b))
- 在待办事项中添加 BackgroundTaskOutput 的描述 ([11e6c5df](https://github.com/whatevertogo/astrcodey/commit/11e6c5df683844c6c20257affee4f9e98b207332))
- 添加系统提示词 KV 缓存跨 Session 复用文档 ([0fe38b8c](https://github.com/whatevertogo/astrcodey/commit/0fe38b8c32ed252dec8339ad514904197f91954d))
- 更新默认个性描述，提升用户交互体验 ([57935638](https://github.com/whatevertogo/astrcodey/commit/579356388ff475aaaaea9f9c9997ed7a61841aaf))
- 更新默认个性描述，增强与用户的互动体验 ([6840ad0e](https://github.com/whatevertogo/astrcodey/commit/6840ad0e8e4d0c8a7191d1537a97ae0acb73c652))
- 更新会话处理逻辑，增加对不完整工具协议的截断处理，优化消息流控制 ([f06de02a](https://github.com/whatevertogo/astrcodey/commit/f06de02af49aa4b17a3e9f7d4744830cf7e3d8fb))
- 更新测试要求，强调只写必要的测试 ([c200c954](https://github.com/whatevertogo/astrcodey/commit/c200c954e353fb13d8a72d0092118a21934d0fae))
- 扩展创建的子 session 携带 source_plugin，按插件组织存储目录 ([f97df488](https://github.com/whatevertogo/astrcodey/commit/f97df4886ac5f39eb847f04f0cb660a32fe4a45a))
- 更新 agent 工具描述，增加多代理并行处理的说明 ([f23ded4b](https://github.com/whatevertogo/astrcodey/commit/f23ded4b9d9fedab80b70796fb7bf7476a62d1ea))
- 修复进程重启后残留的过期 turn phase，确保 session 状态正确，增加适当的错误处理 ([a23a13ab](https://github.com/whatevertogo/astrcodey/commit/a23a13ab8f7be5cc34faf14e6a2a54d3419a68c0))
- 更新事件发射逻辑，添加 durable 和 live 事件的支持 ([8070401d](https://github.com/whatevertogo/astrcodey/commit/8070401d3766f507839832a73723bfd2a06184fb))
- 前端显示 plan 内容为 markdown 渲染卡片 ([42e23b41](https://github.com/whatevertogo/astrcodey/commit/42e23b4123be68c4a0044b63c6abad4a120f10a4))
- 更新计划格式，添加模板和假设部分以增强可操作性 ([c987ae5f](https://github.com/whatevertogo/astrcodey/commit/c987ae5fde26d9cf67cd7db23eb32aa31e6cfab4))
- 添加测试以验证 provider_messages 方法对未回应工具调用的处理 ([28063a33](https://github.com/whatevertogo/astrcodey/commit/28063a33d63317f07be32ca834d8696e1d6984dd))
- 添加截断未回应 tool_calls 的功能，以防止请求被拒绝 ([ce0e7c46](https://github.com/whatevertogo/astrcodey/commit/ce0e7c46e05db12f33302fff83cd0979d348a6ab))
- 更新 provider_messages 方法，增强消息归一化和截断未回应工具调用的处理 ([97b73e58](https://github.com/whatevertogo/astrcodey/commit/97b73e5897d1b8ee9135b90f9f4b917c84697c78))
- 更新工具描述，优化子代理使用指南 ([ba7e2f36](https://github.com/whatevertogo/astrcodey/commit/ba7e2f36810eae0d5b260668f058affa935d2695))
- 更新文档以反映代码行数和 crate 数量的变化 ([df3af6ac](https://github.com/whatevertogo/astrcodey/commit/df3af6aca1c62680ea8b0e4ee2db90a03c38fd8d))
- 将运行时信息写入文件以供前端发现后端地址 ([91a48376](https://github.com/whatevertogo/astrcodey/commit/91a4837694d19f82210a257e672332bbd292795b))
- Add HTTP plugin and update permissions for fetch operations ([2682080e](https://github.com/whatevertogo/astrcodey/commit/2682080ebda9e325eb279a2e6760b635dae15178))
- 添加运行时信息管理，支持端口和认证令牌的读取与写入 ([b94a5199](https://github.com/whatevertogo/astrcodey/commit/b94a5199c51184e38adb14adcbcd98bd8051ca22))
- 添加工具结果管理模块，重构相关代码以支持工具结果的持久化和摘要生成 ([adda8523](https://github.com/whatevertogo/astrcodey/commit/adda8523fba0cb15d5088d15046416e071be4940))
- 添加依赖方向检查工具，更新 CI 配置以支持新步骤 ([f6273641](https://github.com/whatevertogo/astrcodey/commit/f6273641466b0ff01ee9116ff090a32763338c5b))
- 重命名并引入 SessionRuntimeServices 模块，支持跨会话的运行时能力 ([6653e46a](https://github.com/whatevertogo/astrcodey/commit/6653e46a0fb5a3ba1d725594cfa6a086914f3c75))
- 添加延迟工具可见性管理，重构相关代码以支持动态发现和激活工具 ([05cc4ae5](https://github.com/whatevertogo/astrcodey/commit/05cc4ae552dfd77c7665649b2460ff6b41f0272e))
- 替换 Capabilities 为 SessionRuntimeServices，重构相关代码以支持新的会话运行时能力 ([890b19f4](https://github.com/whatevertogo/astrcodey/commit/890b19f445f327c69fbb81ee17370eadc608bc30))
- 添加工具 JSON 修复模块并更新相关引用 ([cc8c361a](https://github.com/whatevertogo/astrcodey/commit/cc8c361a44cdcc9b1949a41d82b0a61a3f27aca0))
- 更新扩展加载逻辑，添加 BundledExtensionSource 和 DiskExtensionSource ([d666f021](https://github.com/whatevertogo/astrcodey/commit/d666f021efac598922a0a4be8e9ca44d931a96fd))
- 添加首方捆绑扩展并重构扩展注册逻辑 ([96d0ebeb](https://github.com/whatevertogo/astrcodey/commit/96d0ebeb274cc95e368a659c0f5ce6e51bb4e778))
- 优化 TCP_NODELAY 设置以减少 SSE 事件延迟 ([052e0a94](https://github.com/whatevertogo/astrcodey/commit/052e0a94ec2ee32a8fc5f2481b67efa9808d58f5))
- 注释掉 TCP_NODELAY 设置以避免延迟问题 ([59615185](https://github.com/whatevertogo/astrcodey/commit/596151858054c30aaa6e11d39a32e876f9a29230))
- 启用 TCP_NODELAY 以优化 SSE 事件传输延迟 ([3e6ff800](https://github.com/whatevertogo/astrcodey/commit/3e6ff800e0053a9ff065bfe31d17703cbab9860f))
- 添加 extra_system_prompt 的持久化支持，确保跨实例恢复时不丢失 ([7abcdbe9](https://github.com/whatevertogo/astrcodey/commit/7abcdbe95d16910a8266a49fe33c62f13200414c))
- 更新文档，移除过时内容并简化架构描述 ([b9aa58cc](https://github.com/whatevertogo/astrcodey/commit/b9aa58ccd5c87549a65f83d591a5ab471591a2a6))
- 移除 AgentSessionControl 相关代码，简化工具执行逻辑 ([1ca11ca2](https://github.com/whatevertogo/astrcodey/commit/1ca11ca274c744bea4b293d223c9d2c8d63d28d2))
- 调整广播通道的容量，从 512 改为 256，以优化资源使用 ([0d5b1127](https://github.com/whatevertogo/astrcodey/commit/0d5b1127464e85f6e076838b0b82538c751ffb22))
- 重命名配置字段为 config_manager，更新相关引用以保持一致性 ([45e1a57a](https://github.com/whatevertogo/astrcodey/commit/45e1a57ad0e9cb31d706f51014f8c607db31536c))
- 移除模式规范中的代理委托字段，更新相关测试以确保代理工具不受限制 ([86d3acb4](https://github.com/whatevertogo/astrcodey/commit/86d3acb4df7b09c5600ef15620dc9cd84279ed1c))
- 重构扩展加载和运行逻辑，支持异步目录读取和缓存机制 ([a776c976](https://github.com/whatevertogo/astrcodey/commit/a776c97609416dace922f45ebab52cb14de23172))
- 更新文档，修正代码行数统计及前端组件信息 ([57ea6a63](https://github.com/whatevertogo/astrcodey/commit/57ea6a63c1cf9f08634b7ee4b22c1788af51fe86))
- 更新 README 文件，修正 Rust 代码行数及文档内容 ([a8f06ca5](https://github.com/whatevertogo/astrcodey/commit/a8f06ca50f05295b4e3c2ca2d13a0f760c064f8a))
- 更新上下文自动压缩逻辑，支持 LLM 生成摘要及确定性降级处理 ([ad3dd448](https://github.com/whatevertogo/astrcodey/commit/ad3dd448223b49eb8d5b173229a522d94ca82b7e))
- 添加 LLM 上下文组装器，支持消息准备与降级处理 ([426bc980](https://github.com/whatevertogo/astrcodey/commit/426bc98079b2c54382fb9137103d609ae1e38ccd))
- 更新子 Agent 嵌套深度限制，添加深度计算逻辑以防止过度嵌套 ([481d7359](https://github.com/whatevertogo/astrcodey/commit/481d73590d818991a0bf4cb256fa5ab12d99d175))
- 改进配置文件反序列化错误处理，提供更友好的提示信息 ([4fe408e0](https://github.com/whatevertogo/astrcodey/commit/4fe408e081085ec73aba92961fa4ed2d03d37e07))
- 更新文档以支持 WASM 扩展运行时，优化代码格式和描述 ([50c73659](https://github.com/whatevertogo/astrcodey/commit/50c736593fd09e706c62c8569cf43e0c41c95838))
- 添加 reasoning_split 配置，支持推理内容分离到独立字段 ([25bb121f](https://github.com/whatevertogo/astrcodey/commit/25bb121f93c1dd32d7da3794dd758013e2c64d33))
- 添加 reasoning_split 配置，支持将推理内容分离到独立字段 ([60e0a5ef](https://github.com/whatevertogo/astrcodey/commit/60e0a5ef03df34feba8ac9f50c57d86b56741962))
- 添加 WASM 外置扩展的集成测试，验证宿主-guest 协议的正确性 ([40391a10](https://github.com/whatevertogo/astrcodey/commit/40391a10b6b567f072d586ee1c3e9d192a953079))
- 移除合并相同 blockId 的 patchBlock/thinkingDelta 的逻辑 ([a1c5ce26](https://github.com/whatevertogo/astrcodey/commit/a1c5ce267acb1482a5b4b2b49c504e5482fc528c))
- 重构 MarkdownContent 组件，添加 StreamingMarkdown 以支持流式文本渲染 ([3f1f1560](https://github.com/whatevertogo/astrcodey/commit/3f1f15609922390f3570cae3953dafc47b38130f))
- 删除多个已弃用的扩展工具的配置文件和相关测试 ([9d2a580e](https://github.com/whatevertogo/astrcodey/commit/9d2a580e65e2d8624aa856ed5e155d45afc51c99))
- 移除 HTTP 客户端构建中的无代理配置，准备支持可配置代理 ([5c136d38](https://github.com/whatevertogo/astrcodey/commit/5c136d385f91f41c49d6549205bf18565892b5ee))
- 添加 WASM guest 事件处理函数及效果代码，重构事件处理逻辑 ([b2d38194](https://github.com/whatevertogo/astrcodey/commit/b2d38194a4af1d314c81333ae13b0c9be18023a8))
- 添加 sync_durable_events 方法以支持会话事件日志的强制同步 ([c2f2db6a](https://github.com/whatevertogo/astrcodey/commit/c2f2db6ab9c6e22ae88f8d85f6b2e1682ccc54a1))
- 添加可配置代理的 TODO 注释以支持代理网络环境 ([9c557ea0](https://github.com/whatevertogo/astrcodey/commit/9c557ea0b22897982af3abfa6b5a4a57074312a6))
- 添加模型 ID 变更事件处理，更新模型名称并标记状态为脏 ([98b28574](https://github.com/whatevertogo/astrcodey/commit/98b28574ccffe20b49616f3ec6a67377bc3d93f4))
- 重构配置管理器，整合 LLM 提供者构建逻辑，优化会话管理与工具执行流程 ([64ca1b60](https://github.com/whatevertogo/astrcodey/commit/64ca1b60fe738eb10522537312bf2ac125df63b2))
- 引入配置管理器，整合配置与 LLM 提供者的联动更新 ([2c01d586](https://github.com/whatevertogo/astrcodey/commit/2c01d58656b1f5d059e4dc4cc59d9f0488a9b731))
- 添加自定义指令支持到压缩摘要，优化上下文准备流程 ([f3d64789](https://github.com/whatevertogo/astrcodey/commit/f3d64789dfe2d3df76ddbb4ae5d5f75fe50cdeaf))
- 添加文件观察存储支持，优化会话管理和工具调用流程 ([096714f6](https://github.com/whatevertogo/astrcodey/commit/096714f66656f0c50ad3a366999e435ba22a0641))
- 优化模型标识更新逻辑，仅在值变化时写入事件 ([4586d3e8](https://github.com/whatevertogo/astrcodey/commit/4586d3e8ffccf7b2168dc5b1f486e1fbe3c95620))
- 添加模型标识变更事件，更新会话模型状态 ([4c96545c](https://github.com/whatevertogo/astrcodey/commit/4c96545c7fb35af8e4eb55a775541b12a03dab71))
- 更新项目架构文档，添加会话、执行和扩展的核心概念 ([957ab025](https://github.com/whatevertogo/astrcodey/commit/957ab0259a4d8bf56815630265bf75b36518bf75))
- 添加 LLM 流处理模块并更新 TurnRunner 以使用新功能 ([69f43ac0](https://github.com/whatevertogo/astrcodey/commit/69f43ac0c17be0c6247c17ab4bb358f3312c5575))
- Implement TurnRunner for agent loop processing and utility functions for JSON handling ([a29ef4a6](https://github.com/whatevertogo/astrcodey/commit/a29ef4a6a6ecc04442204252adfe89c11609ce7f))
- **session**: Introduce session management with event bus and payload handling ([71dc3d9b](https://github.com/whatevertogo/astrcodey/commit/71dc3d9bea3dd3eb9e24df917ec66b57ccce14c6))
- Enhance astrcode-extensions with built-in extensions and remove astrcode-prompt ([162fab22](https://github.com/whatevertogo/astrcodey/commit/162fab227b99bcbffa187d8fc4cfcdd463f5bec0))
- Implement WASM extension protocol and API ([a4779b9e](https://github.com/whatevertogo/astrcodey/commit/a4779b9ef8099878c6514405abcf4c353f4c1ded))
- 添加 getrandom 依赖并更新生成认证令牌的逻辑 ([81194d48](https://github.com/whatevertogo/astrcodey/commit/81194d4835f369d8c47bcf74441709d65f8fa5b0))
- Implement slash command handling and execution ([b4cbb385](https://github.com/whatevertogo/astrcodey/commit/b4cbb38567d6a9ea43d0ed9ec621ad2578bc9536))
- 添加 tracing 依赖并在解析代理文件时记录警告信息；优化工具系统结构体 ([bacd764a](https://github.com/whatevertogo/astrcodey/commit/bacd764a2ec8b5dbd5d9908b61e02fc9b12e3be6))
- Add AgentSessionControl trait and integrate with extension agent-tools ([f7944af0](https://github.com/whatevertogo/astrcodey/commit/f7944af049908bf11f67ef4d228832bf1d761bb5))
- 添加 wait_for_result 选项以控制子 agent 的同步行为；更新相关文档和测试 ([93333b3a](https://github.com/whatevertogo/astrcodey/commit/93333b3a113af6cb36714386cab21d36950c0681))
- 添加 compactSubmitting 状态，优化压缩命令处理逻辑 ([22ffb222](https://github.com/whatevertogo/astrcodey/commit/22ffb2229275894bded4059a275f3bab6c5c15c4))
- Implement same-session compacting and context restoration ([a04aa09e](https://github.com/whatevertogo/astrcodey/commit/a04aa09ef5487441e967896072446ff619c93ccd))
- 重构上下文设置，移除 ContextWindowSettings，统一使用 ContextSettings ([538876d0](https://github.com/whatevertogo/astrcodey/commit/538876d06ff183799e537fbb45aa26f65c51320b))
- 添加 compact_request 测试，验证工具结果渲染为纯文本 ([dd21c813](https://github.com/whatevertogo/astrcodey/commit/dd21c81302091b2be23ec1629065b30b0dfc62d8))
- 优化 ACP 提交逻辑，新增 turn 完成机制，改进事件处理和通知 ([b575397c](https://github.com/whatevertogo/astrcodey/commit/b575397c32578ee761c273cd1c46711daae51a08))
- 移除 InMemoryFileObservationStore 的实现，优化工具调用数据类型定义 ([e1441227](https://github.com/whatevertogo/astrcodey/commit/e1441227f1cc55b7c2696fc6b4934c8e44e89704))
- 移除不再使用的 dashmap 依赖，优化 ACP 事件处理逻辑，更新待办事项文档 ([17661841](https://github.com/whatevertogo/astrcodey/commit/176618413264a754f7cc4e0660789cfaa63297aa))
- 移除关于 Web UI 的描述，更新目标文档以聚焦于核心功能 ([7ddffe47](https://github.com/whatevertogo/astrcodey/commit/7ddffe47bc691b8aa4e1ccb8a7e5ffb83f16e93b))
- 更新项目架构文档，新增模式切换功能及 ACP 适配器说明 ([acc35a53](https://github.com/whatevertogo/astrcodey/commit/acc35a53b8254cedd8199b2faba67bfaadc49edf))
- 新增 ACP 协议支持并优化 agent-tools 提示词 ([6bc59dba](https://github.com/whatevertogo/astrcodey/commit/6bc59dba55b14a4c47f955d991cfe09a1dbde652))
- 更新 todoWrite 工具描述，确保持久化当前进度快照并发送完整快照 ([9bbf8156](https://github.com/whatevertogo/astrcodey/commit/9bbf8156a2d938a0c935d7c9fb23b45b6d745837))
- 更新计划模式退出处理，确保用户能看到完整的计划内容并获得反馈 ([ada1e1ca](https://github.com/whatevertogo/astrcodey/commit/ada1e1cab388b643e30044a0e156c3985d38d501))
- 更新事件处理，增加对 AgentSessionCompleted 和 AgentSessionFailed 的支持 ([8d32aa96](https://github.com/whatevertogo/astrcodey/commit/8d32aa96961f34cc2612af5b9c57a2aeef001096))
- 增加 agentSessionUpdated 事件处理，更新会话状态 ([34907b62](https://github.com/whatevertogo/astrcodey/commit/34907b62787d07be4adea30d01cbd0908a7fc751))
- 添加 parking_lot 作为依赖，优化多线程锁的性能 ([e1072a02](https://github.com/whatevertogo/astrcodey/commit/e1072a0255f23e79e2ee2a4be3419baf073e5309))
- 增强 reasoning_content 处理，合并工具调用与推理内容，确保消息格式兼容 ([73825e01](https://github.com/whatevertogo/astrcodey/commit/73825e016e69e63ab07f06f6444bf14066aedb37))
- 保留 LlmMessage 的推理内容并更新相关测试 ([c295cfdd](https://github.com/whatevertogo/astrcodey/commit/c295cfdd4e57fe11b661a4d0d043ab7a51cdf2d4))
- 移除多模型支持扩展相关待办事项 ([e5c238ce](https://github.com/whatevertogo/astrcodey/commit/e5c238ce44e8b7ff740ef4268a03454b396db643))
- 移除桌面 GUI 相关的待办事项 ([fe9a3742](https://github.com/whatevertogo/astrcodey/commit/fe9a374269788a1716bc325a7fdc6a60dc3cedd7))
- Simplify assistant message handling and remove redundant emitted text tracking ([12330421](https://github.com/whatevertogo/astrcodey/commit/12330421f084f7b8d94677e37d5b009e01d3dbd1))
- Enhance tool result persistence logic for inline limits ([d21d056c](https://github.com/whatevertogo/astrcodey/commit/d21d056c310d377764af78d49db16b1426aef705))
- Add thinking_text support to assistant messages and related events ([c551b93f](https://github.com/whatevertogo/astrcodey/commit/c551b93fc3c5978b88cbc39cdeb73c1cd30484e2))
- Refactor message conversion to use ContentMapper trait for Anthropic and Gemini providers ([3bd4baa5](https://github.com/whatevertogo/astrcodey/commit/3bd4baa5ad3098753e1bed18b9da0113d7a0c223))
- Refine tool prompt metadata for improved clarity and usability ([b0f6163e](https://github.com/whatevertogo/astrcodey/commit/b0f6163ef7439cfa6088f6d1dab45676413e1b74))
- Add caveat for skill tool usage and refine task guidelines ([060039a1](https://github.com/whatevertogo/astrcodey/commit/060039a1aaa7ca2535f9fc188f921f6fcaa2e353))
- Add structured tool prompt metadata across various tools ([44cbf06b](https://github.com/whatevertogo/astrcodey/commit/44cbf06bb610435eee38cdc48d82f96f28b34cd9))
- Implement file observation for read-before-edit protection in file tools ([a6171d75](https://github.com/whatevertogo/astrcodey/commit/a6171d75be6c5d53e41193399e9d0938fa9368c7))
- Improve handling of control characters in JSON strings and add tests for edge cases ([9c79185a](https://github.com/whatevertogo/astrcodey/commit/9c79185a747a52aa359cc0fec2c2543e2e4dd760))
- Enhance control character escaping in JSON strings for improved compliance ([329a0e51](https://github.com/whatevertogo/astrcodey/commit/329a0e51b4198841e3c8765b3ea8e3c1bc01c933))
- Enhance JSON parsing by escaping control characters in strings and adding repair strategies ([95b46bdb](https://github.com/whatevertogo/astrcodey/commit/95b46bdbcc1919d262abd8dd9062a38b5d28d593))
- Add CACHE_CONTROL header to CORS configuration and remove Cache-Control from SSE fetch ([281e7d47](https://github.com/whatevertogo/astrcodey/commit/281e7d47347347ec146dbf6af78a64c4ac7718ad))
- Add authentication token handling in HTTP server and frontend ([44b4a839](https://github.com/whatevertogo/astrcodey/commit/44b4a8392dff5cdae44ce0273ac642e4c322ec38))
- Add background task handling and improve code structure ([fc312594](https://github.com/whatevertogo/astrcodey/commit/fc312594751f14701a8f4e724f8bc30271d12f92))
- **frontend**: Background task panel with real-time status ([24ab216d](https://github.com/whatevertogo/astrcodey/commit/24ab216ddb0be88b832430730e63dc9c1ecc2874))
- **hooks**: Add PostToolUseFailure extension event ([4d5d5a38](https://github.com/whatevertogo/astrcodey/commit/4d5d5a38e3b178d1e8f8ed2b9a8f369ace6355c2))
- **spawner**: Enable background task support for child agent sessions ([462ce029](https://github.com/whatevertogo/astrcodey/commit/462ce0290a00bc889f468cda762b4ec2896f164d))
- **tools**: Add \`task\` builtin tool for LLM to query and cancel background tasks ([22ab32ae](https://github.com/whatevertogo/astrcodey/commit/22ab32ae9594bd55cef080a863ceaa99526b4f11))
- Add AgentSession lifecycle events (Completed/Failed) with status tracking ([57580414](https://github.com/whatevertogo/astrcodey/commit/57580414a233317059f611920cb32406fd40beb0))
- **frontend**: Show background task status in tool call blocks ([68f33a77](https://github.com/whatevertogo/astrcodey/commit/68f33a772a9b35fb606e1141f00b29600c3b3b63))
- **shell**: Add run_in_background parameter for explicit task backgrounding ([f03cadad](https://github.com/whatevertogo/astrcodey/commit/f03cadadb54e47317a29f478e24f96be8012ff78))
- **frontend**: Expose and navigate agent sessions in UI ([502bea04](https://github.com/whatevertogo/astrcodey/commit/502bea0477d96a9230cbe3c135d5514f0eaf38e4))
- Expose linked agent sessions in protocol and UI ([48c331c3](https://github.com/whatevertogo/astrcodey/commit/48c331c31794eb649ab32218bd4dee3920944257))
- 更新事件处理逻辑，支持工具调用请求的参数补丁 ([07a3bb1e](https://github.com/whatevertogo/astrcodey/commit/07a3bb1e4d11d2009dee22434c909fae8c94f103))
- 添加工具调用参数的支持，优化工具调用摘要显示 ([70fcbb0e](https://github.com/whatevertogo/astrcodey/commit/70fcbb0e50c4f38961471bdfe27f57f01f3924ba))
- 优化 Windows 平台下子进程终止逻辑，确保正确关闭命令窗口 ([7ec21e2a](https://github.com/whatevertogo/astrcodey/commit/7ec21e2a2e25aeb36916ec313b14ed16798a2bae))
- 添加 Windows 平台下隐藏命令窗口的功能，优化命令执行体验 ([797935dd](https://github.com/whatevertogo/astrcodey/commit/797935dd853082c3b1b8492e9891ebe42218e930))
- 更新文件查找和内容搜索工具的输出逻辑，添加无匹配结果时的提示信息 ([3679df2c](https://github.com/whatevertogo/astrcodey/commit/3679df2cf236c8c095ae6e0ffdead48e56686b8c))
- 更新错误处理逻辑，重构工具调用参数的传递方式 ([694f1998](https://github.com/whatevertogo/astrcodey/commit/694f1998bb9e133aaf4a070acecfd634853ff1b2))
- 添加开发服务器测试和配置更新，优化主机解析逻辑 ([68e44605](https://github.com/whatevertogo/astrcodey/commit/68e44605075911863f53692ceca1ef4e337dbc1f))
- 更新 EventLog 以读取首个用户消息并在会话仓库中使用 ([b09abbef](https://github.com/whatevertogo/astrcodey/commit/b09abbefc33c8227d0d695ad89471e3d3f3a6b55))
- 添加 strip_think_block 函数以处理可见文本，防止重复渲染 ([46086894](https://github.com/whatevertogo/astrcodey/commit/460868943381319759309bf8b9f5e9a4aba6d46f))
- Add Kimi provider with inline token parsing and tool call handling ([3aa02466](https://github.com/whatevertogo/astrcodey/commit/3aa024665248e196073f60a8b424a3733bbb6ecd))
- 新用户消息到达时刷新侧边栏标题 ([927efcc5](https://github.com/whatevertogo/astrcodey/commit/927efcc58a09311ebfc5ee753e6b6993a74cff1e))
- 添加首条用户消息内容支持到会话模型和相关 DTO ([34ba01d3](https://github.com/whatevertogo/astrcodey/commit/34ba01d3faaa403c5605c43dbca452d48ca4d1ab))
- 添加命令选择器以支持斜杠命令输入 ([3e8b09d7](https://github.com/whatevertogo/astrcodey/commit/3e8b09d701569ad7f437432910548e0e2b1e05df))
- 添加 Windows 子系统支持以优化 HTTP 服务器运行 ([8b345436](https://github.com/whatevertogo/astrcodey/commit/8b3454368c5847500940ed6f47149f353866b2d9))
- 添加 dev-server 脚本以优化开发环境启动流程 ([32d1ea5d](https://github.com/whatevertogo/astrcodey/commit/32d1ea5db51ff4fa0592895948d0b39c2955799b))
- 在 CI 工作流中添加 Tauri Linux 依赖项安装步骤 ([713ca44b](https://github.com/whatevertogo/astrcodey/commit/713ca44bd815be2f2c21808719222ccb0f742e16))
- 添加 TurnAborted 事件以支持扩展的轮次中止处理 ([8f91c21f](https://github.com/whatevertogo/astrcodey/commit/8f91c21fa6cc785bd98eff43ca049bfb344d1b76))
- Update workspace to include Tauri, change license to AGPL-3.0, and enhance README ([b6e16edc](https://github.com/whatevertogo/astrcodey/commit/b6e16edc7792aa7d0354c7434cbb5b02082015c0))
- Implement Anthropic and Google Gemini LLM providers ([728b61f2](https://github.com/whatevertogo/astrcodey/commit/728b61f2cf9aace49f1828f6bd81fa83ea1c6c15))
- 添加外部依赖引入和工具执行策略配置 ([0cf05aef](https://github.com/whatevertogo/astrcodey/commit/0cf05aeffebf09f5f87212fb26b6151122ab575f))
- 添加 acp 协议待办事项，移除架构决策记录 ([9993575f](https://github.com/whatevertogo/astrcodey/commit/9993575f4ba328273b0ee2d2b327db4233d93c0d))
- 更新事件持久化逻辑，优化工具调用结果的持久化策略 ([bb8d5bfa](https://github.com/whatevertogo/astrcodey/commit/bb8d5bfa6031f124fb890ce256cc159c60e6d704))
- 添加 CompactSummary 支持，更新相关解码逻辑和 UI 组件 ([18ef5091](https://github.com/whatevertogo/astrcodey/commit/18ef509196cf5d41c300f099b7e52e016aabed7c))
- Enhance command handling and session management ([4b81c307](https://github.com/whatevertogo/astrcodey/commit/4b81c3077b51f0718c00b639295bbe3ac89bd019))
- 更新构建和开发命令，添加 prepare-sidecar 脚本以支持侧车构建 ([886b57af](https://github.com/whatevertogo/astrcodey/commit/886b57af5e401d007b8d9f9187492308899984bd))
- 添加合约测试工作流，支持前端依赖缓存 ([2a54bcb3](https://github.com/whatevertogo/astrcodey/commit/2a54bcb335b87b7f194daf9a224e15044a06d829))
- 添加对会话流的支持，更新协议解码逻辑，优化 SSE 事件处理 ([9dfc40a9](https://github.com/whatevertogo/astrcodey/commit/9dfc40a95859ff2efeeec1c0d7980422750f7787))
- 增强 SSE 流处理，添加对完整区块的支持，更新相关数据结构和事件处理 ([a4656917](https://github.com/whatevertogo/astrcodey/commit/a46569170f8f8cfd31671618224533358d9faa28))
- 添加推理模型思维链增量支持，更新相关数据结构和事件处理 ([3c296e8a](https://github.com/whatevertogo/astrcodey/commit/3c296e8ab0abe52258d0753d0ba49e9af1cf087c))
- 更新依赖项并添加 CORS 支持，改进会话管理和错误处理 ([8d9be0d1](https://github.com/whatevertogo/astrcodey/commit/8d9be0d192725a212bd7910e5a684b245404a9c4))
- 添加 CLAUDE.md 文件以描述项目结构和后端/前端配置 ([9f85b117](https://github.com/whatevertogo/astrcodey/commit/9f85b117860bb360b31a668c42e58ff847f4fac0))
- **server**: Add graceful shutdown support to HTTP server ([cb0e297e](https://github.com/whatevertogo/astrcodey/commit/cb0e297e3dfb4889b36c7f526a19c6ad9cded598))
- 添加 resolve_sidecar_path 函数以动态查找 sidecar 可执行文件 ([31bc899c](https://github.com/whatevertogo/astrcodey/commit/31bc899c84c8d60d4932ebe349e2d05c07cbc58a))
- Add initial implementation of AstrCode desktop application ([b3e16bad](https://github.com/whatevertogo/astrcodey/commit/b3e16bad86df261bb5e6f035282ef443328f5528))
- 优化事件日志读取，新增一次性读取首尾事件的功能 ([37ca731c](https://github.com/whatevertogo/astrcodey/commit/37ca731c0d2623a677b8b61969bc910d7a09f5d4))
- Feat: 添加额外头部支持，优化 OpenAiProvider 的请求处理
feat: 实现等待匹配响应的功能，提升 AstrcodeClient 的命令发送体验
refactor: 更新事件转换逻辑，简化 AssistantMessageCompleted 和 ToolCallCompleted 的处理
feat: 新增读取最后事件的功能，提升事件日志的读取效率
refactor: 优化从事件日志构造 SessionSummary 的逻辑，提升性能和准确性 ([0ef512c1](https://github.com/whatevertogo/astrcodey/commit/0ef512c158018185f8ca336bcac096d97b072aca))
- 更新计划模板，增强上下文、目标和验证步骤的描述 ([3dd42a28](https://github.com/whatevertogo/astrcodey/commit/3dd42a286961bbf4035400b0cdd2a82e79954e97))
- 添加插件支持的斜杠命令功能，允许查询和执行扩展命令 ([e0de02f5](https://github.com/whatevertogo/astrcodey/commit/e0de02f5cc34a955790de9d0448c75242073a8dd))
- 在测试中设置和恢复 DEEPSEEK_API_KEY 环境变量 ([2d429534](https://github.com/whatevertogo/astrcodey/commit/2d429534c710bf6d820dce06d1ac002c96e9cc00))
- 更新 CI/CD 工作流，添加安全审计步骤并优化构建和打包逻辑 ([2708767b](https://github.com/whatevertogo/astrcodey/commit/2708767bf830002deec3cdfc6f29c9dcf530b932))
- 添加安全审计工作流，增强 CI/CD 流程的安全性 ([37c91b2d](https://github.com/whatevertogo/astrcodey/commit/37c91b2dfd2f4b55f463df9ec8012f9737f1ba59))
- 优化 CompactHookContext 的使用，减少重复代码 ([44be8538](https://github.com/whatevertogo/astrcodey/commit/44be85383999dca1991cb25acfe6f1ec563c8411))
- 更新 CI 配置，优化工具链安装和构建流程，支持多平台构建 ([7a26ae67](https://github.com/whatevertogo/astrcodey/commit/7a26ae676ac1aeabd9b51009feff0f949251df05))
- 移除背景任务完成信号的冗余字段，优化后台任务处理逻辑 ([c0234877](https://github.com/whatevertogo/astrcodey/commit/c02348773e17bb32109df061d1272d9ff69588aa))
- 添加自动压缩功能的配置选项，优化上下文管理和工具执行逻辑 ([e8c3fd51](https://github.com/whatevertogo/astrcodey/commit/e8c3fd51d0ea89ffe77772b2a9846c2dd6e2109d))
- 实现斜杠命令的选项卡补全功能，优化输入处理逻辑 ([08cb390f](https://github.com/whatevertogo/astrcodey/commit/08cb390f8eb935834037b957ea0a16cf2e567cfa))
- 调整终端视口高度以适应斜杠调色板显示，并在视口缩小时重新锚定到底部 ([b5e94d30](https://github.com/whatevertogo/astrcodey/commit/b5e94d305a757ddc9389738c05776626892dd100))
- 合并连续的工具调用消息为单条助手消息，以满足 OpenAI API 协议要求 ([f7b5abb6](https://github.com/whatevertogo/astrcodey/commit/f7b5abb601921212aa039e46cb3b6c2b89014144))
- 更新文档，添加 agent 运行模式切换和计划 Artifact 信息 ([65b042b8](https://github.com/whatevertogo/astrcodey/commit/65b042b8dbd4dcfcacdf0519231b49d3eb197411))
- 更新计划模板和工具定义，添加“依赖和风险”标题 ([f013354b](https://github.com/whatevertogo/astrcodey/commit/f013354b359a04a45bc4168032b2015bef73f62a))
- Add mode switching and planning capabilities ([d9b40ce1](https://github.com/whatevertogo/astrcodey/commit/d9b40ce144f0f0fc9c7e3267d95d665a27208831))
- Enhance context compaction and restoration with configurable settings ([f99324e9](https://github.com/whatevertogo/astrcodey/commit/f99324e948e72ca3e613e4aad51101ca6f14ef16))
- 添加子 agent 流式输出追踪器，优化工具调用状态显示 ([2d51ede3](https://github.com/whatevertogo/astrcodey/commit/2d51ede3709c3c7abff2c75cbf8d937d0aae6a92))
- Add JSON serialization for messages and tools in astrcode-ai ([80ede230](https://github.com/whatevertogo/astrcodey/commit/80ede230a4411cccd8f45b402bb17319c0af228c))
- 添加 LLM 事件流消费逻辑，支持工具调用与消息处理 ([ed0c98b7](https://github.com/whatevertogo/astrcodey/commit/ed0c98b78722468fe05e15222b909da744afa35e))
- 优化 OpenAI API 端点处理，添加官方 API 检测逻辑；重构 CLI 执行流程，改进事件接收与处理；调整传输层广播通道容量以支持高频事件流；修复工具管理逻辑以提高性能 ([433b8526](https://github.com/whatevertogo/astrcodey/commit/433b85263d7fd1473c83ddc4d1a55f59525ec91c))
- Implement background task handling for tool execution ([cbf619b7](https://github.com/whatevertogo/astrcodey/commit/cbf619b78a618f7b271614926eecb0328fd3433a))
- 添加终端自适应调整和清理宽字符续行的逻辑，优化工具展示格式 ([85d81188](https://github.com/whatevertogo/astrcodey/commit/85d8118865d70b475de6ee1839f98f8a5b992d7b))
- 重构系统提示构建逻辑，添加贡献者支持并优化部分结构 ([fe4f5461](https://github.com/whatevertogo/astrcodey/commit/fe4f5461a25a775f257a233204f2b9e2127b11e1))
- 添加工具定义支持，优化系统提示组装逻辑 ([57e58c4c](https://github.com/whatevertogo/astrcodey/commit/57e58c4c17acc1d85a687e7db20d69a2378bb0f7))
- 修复过期的工具调用，确保在会话恢复时正确处理未完成的工具调用 ([4b856bdd](https://github.com/whatevertogo/astrcodey/commit/4b856bdd30f4dbea278b5dbef5a1969eaa32a2ad))
- Feat: 添加 CI 工作流，支持 Rust 工具链的格式检查和测试
refactor: 优化 OpenAiProvider 中的 prompt_cache_retention 处理逻辑
fix: 修复 TUI 中的状态更新信息，添加重建状态的命令
feat: 增强传输层，支持 JSON-RPC 消息的初始化和命令处理
refactor: 简化前言解析工具列表的测试代码 ([c0f24275](https://github.com/whatevertogo/astrcodey/commit/c0f24275968d883f308d7350590ebc689c91a0fc))
- **mcp**: 引入 MCP 扩展并支持按需发现加载工具 ([1b01019a](https://github.com/whatevertogo/astrcodey/commit/1b01019a69d28b0440302e096530e2817c35651f))
- Add session snapshot handler and comprehensive tests ([ca49d3ad](https://github.com/whatevertogo/astrcodey/commit/ca49d3ad6e5b72c7720f284cd6cc335b8e8c766a))
- 重构 agent 主循环，优化上下文准备和事件处理逻辑 ([9009ce6e](https://github.com/whatevertogo/astrcodey/commit/9009ce6e9f12fb47da7b7b32315f74bad38618fd))
- Add compact snapshot functionality to event storage ([5d788d31](https://github.com/whatevertogo/astrcodey/commit/5d788d3108bbcaec572937b62b2a4597e8f2c8e0))
- 添加对压缩请求的支持，优化上下文处理和工具调用机制 ([e81aaed4](https://github.com/whatevertogo/astrcodey/commit/e81aaed41fecc8f8ac1a8cc2d8c88ca9cac105f0))
- 添加对上下文压缩的改进，优化消息处理和回退机制 ([9024a45c](https://github.com/whatevertogo/astrcodey/commit/9024a45cfd3296c27fe16be03d966455af92ceed))
- **settings**: 更新上下文窗口设置，添加 micro-compact 相关参数并调整默认值 ([d27fb0b3](https://github.com/whatevertogo/astrcodey/commit/d27fb0b39bebf12875c1ffa38f5a3b3d45f15156))
- 添加对多重编辑操作的支持，优化文件编辑工具的功能 ([cfb155d4](https://github.com/whatevertogo/astrcodey/commit/cfb155d46be25ba7507c9aa65739b0251e68b9c0))
- Implement ContextManager for improved message handling and compaction ([906a5297](https://github.com/whatevertogo/astrcodey/commit/906a52971756c8618700f711a6eaa6bc6cadf180))
- 更新扩展订阅机制，添加事件优先级支持 ([e80ae7b8](https://github.com/whatevertogo/astrcodey/commit/e80ae7b8b1aba0d6509e7e75a0982df9766fcbb1))
- 添加 AppendMessages HookEffect 以支持消息追加功能 ([e85b0b29](https://github.com/whatevertogo/astrcodey/commit/e85b0b2921f71500b9234c22a38fc917b0c3b449))
- 添加进度待办提醒功能，重构相关逻辑以支持状态跟踪 ([714481af](https://github.com/whatevertogo/astrcodey/commit/714481aff1a20b0d1b04903d68164dc760a9b250))
- Add progress todo list extension ([e4195bd8](https://github.com/whatevertogo/astrcodey/commit/e4195bd86486e12b855fe48c19947edfdfe77c03))
- Enhance session-local task tracking tools ([16568624](https://github.com/whatevertogo/astrcodey/commit/16568624e060713900acae532cd5a9ed7aba2a6a))
- **tui**: Update theme colors and add tool display module ([09293c6c](https://github.com/whatevertogo/astrcodey/commit/09293c6ccece689710bcdf991fb191783e444f34))
- **tui**: 添加 bracketed paste 支持和改进状态管理 ([4007437a](https://github.com/whatevertogo/astrcodey/commit/4007437a3ea8dc998e7d3ce432f022f45c15ed4f))
- **logging**: Introduce astrcode-log crate for enhanced logging capabilities ([fd7d5690](https://github.com/whatevertogo/astrcodey/commit/fd7d569007dc6255213fa0937492422bc3a28704))
- **prompt**: 更新 PromptContext 结构，添加技能、代理和用户规则字段 ([8ab81a85](https://github.com/whatevertogo/astrcodey/commit/8ab81a8594667dd74d407ab13bf0a0c78160ae16))
- **tui**: 添加消息记录区滚动功能，支持鼠标滚动和键盘翻页 ([dec42f0c](https://github.com/whatevertogo/astrcodey/commit/dec42f0c63f8d905233dfde708d68131d0c249c9))
- **extension**: Add task tools extension and modernize agent extension support ([0333eca7](https://github.com/whatevertogo/astrcodey/commit/0333eca734277f79e3882c392b4924102a10b8c8))
- Enhance turn lock with timeout functionality and add tests ([9347dafe](https://github.com/whatevertogo/astrcodey/commit/9347dafe0ad8535d452ffb82ca7928fd056f11c9))
- Introduce native extension support and enhance extension loading ([6b33fd0e](https://github.com/whatevertogo/astrcodey/commit/6b33fd0e88e3f9bc1ffaabb8ee5a1c9c24979354))
- 添加流控制功能，支持中止当前操作并更新状态；重构事件日志以支持序列化 ([79353b46](https://github.com/whatevertogo/astrcodey/commit/79353b461b36a9ec71eb49acbd9e8050a94c616d))
- Enhance file tools and shell command execution ([89c62175](https://github.com/whatevertogo/astrcodey/commit/89c621750c30944f0aa5665722dfcac7edc7dd2e))

### 🐛 Bug Fixes

- **tui**: Merge tool label + result into single line ([2bed61a4](https://github.com/whatevertogo/astrcodey/commit/2bed61a49c5ee1f5492c2b77a721182c5b3255c9))
- **tui**: Compact tool display + quiet agent spawn ([2134b530](https://github.com/whatevertogo/astrcodey/commit/2134b53039016eecdd668f843784ac2bc77552ca))
- **tui**: Clear scrollback buffer on reflow to prevent duplicate lines ([95e4a1d1](https://github.com/whatevertogo/astrcodey/commit/95e4a1d1525b9010534729538a5ca8a54d82a5fd))
- **tui**: Restore codex-style inline viewport architecture ([78b4017e](https://github.com/whatevertogo/astrcodey/commit/78b4017e4fb2301f370785a031ed3f726cdb4be4))
- **session_manager**: Cleanup runtime after recycling ephemeral sub-sessions ([9993005a](https://github.com/whatevertogo/astrcodey/commit/9993005a8f946fcb494cb5633510abd558a26ce3))
- **tui**: Switch to alternate screen + full redraw model ([250bfdc9](https://github.com/whatevertogo/astrcodey/commit/250bfdc90bc182f68eab53b945f9f74e4fa01119))
- **tui**: Rewrite flush_scrollback — use ScrollUp to make room above panel ([0b971db7](https://github.com/whatevertogo/astrcodey/commit/0b971db7fbec1b9030bf098806382479ffea4bba))
- **tui**: Fix resize viewport drift — adopt codex-rs resize-reflow best practice ([2416dace](https://github.com/whatevertogo/astrcodey/commit/2416dacedf6ba5d6b6b57f852130c7cb8189c813))
- **extensions**: 修复 execution_mode i32→u8 溢出导致 Parallel 误判，添加 WASM 资源限制 ([12b1f059](https://github.com/whatevertogo/astrcodey/commit/12b1f059ca578b569899fd8ac4445cf7c80665ea))
- Upgrade wasmtime 28 → 43 to resolve critical security vulnerabilities ([9afb6f70](https://github.com/whatevertogo/astrcodey/commit/9afb6f708a1b40be536aa2f1a5315dad84d935cb))
- 修复 router 函数的错误处理并更新相关调用以确保正确性 ([bf525c21](https://github.com/whatevertogo/astrcodey/commit/bf525c2108c5d7261946904614a2ccff20552049))
- 修正 tauri 命令路径以确保正确执行 ([b7806366](https://github.com/whatevertogo/astrcodey/commit/b7806366d25092c2804f9921eba09fa854bb2626))
- 更新最大快照数量为 4，确保足够的快照存储 ([d1e7ffd3](https://github.com/whatevertogo/astrcodey/commit/d1e7ffd343e9c40377dc25ba44b49f1fe77a448d))
- Address PR review comments ([d61f7da0](https://github.com/whatevertogo/astrcodey/commit/d61f7da01d96947a418ca4f84572c492f2d93a36))
- Add error logging for AgentEvent persistence in actor ([dfe69a47](https://github.com/whatevertogo/astrcodey/commit/dfe69a47973a8d179f0c87c89027a7b85d474768))
- Add error logging for background task completion persistence ([1da87318](https://github.com/whatevertogo/astrcodey/commit/1da873185a8c14a0bb4dd29cde2c5d2de60a8789))
- **persist**: Carry taskId through background task completion to wire DTO ([c7bf7fd1](https://github.com/whatevertogo/astrcodey/commit/c7bf7fd12273a9967d57d477a37af14fe318ba38))
- Harden background task panel and PostToolUseFailure dispatch ([ebbca7b3](https://github.com/whatevertogo/astrcodey/commit/ebbca7b38918ae9f968211103119ccfcb89f20af))
- **frontend**: Use hook selector for switchSession + click-based agent dropdown ([bb1178e5](https://github.com/whatevertogo/astrcodey/commit/bb1178e5e935019ee4702b1cdf7d38584bb3cfe8))
- Clear agent_sessions on SessionDeleted + document child_session_id semantics ([f79bcad1](https://github.com/whatevertogo/astrcodey/commit/f79bcad1aa9e9639c4b9dbcf4d828546e0068235))
- Security, code quality, tests, architecture + feat: parent-child session relation ([21313a91](https://github.com/whatevertogo/astrcodey/commit/21313a9191ca75f53b6a8f62d9bec53e753ab207))
- 修复 tauri 命令以确保正确的工作目录 ([fc3106e3](https://github.com/whatevertogo/astrcodey/commit/fc3106e34b2fe494985ddc9ee9cc490ca84501dd))
- 优化 dev-server 启动逻辑以支持自定义主机和增加重试次数 ([17163b2d](https://github.com/whatevertogo/astrcodey/commit/17163b2db02bd00da83363cd72b39912275c5638))
- 优化 dev-server 启动逻辑以避免 Windows 上的连接拒绝错误 ([56af29c2](https://github.com/whatevertogo/astrcodey/commit/56af29c278acada335bd717dbacde5aeb5491ce0))
- 将 useHttpsScheme 设置为 false，以修复 HTTPS 配置问题 ([57250c42](https://github.com/whatevertogo/astrcodey/commit/57250c427d2386ef814d83587882cedf94c63345))
- 优化错误处理，简化错误响应代码 ([93d0eaed](https://github.com/whatevertogo/astrcodey/commit/93d0eaedb958b8a7355eaeff86ff7f83d077cd95))
- 优化 ModelSelector 组件的点击事件处理，增强用户交互体验 ([56bc6518](https://github.com/whatevertogo/astrcodey/commit/56bc6518da526d305a9f7798f237cc10fd9a1ab9))
- 优化模型选择器和工具调用块的状态管理，确保在关闭时重置搜索查询 ([eb8903ac](https://github.com/whatevertogo/astrcodey/commit/eb8903aca36c4aab78230f9134a0f857d8dc9391))
- 修正计划所需标题中的拼写错误 ([1ab59dd9](https://github.com/whatevertogo/astrcodey/commit/1ab59dd97c1d997b28622b84cb2b5e53a5099b83))
- 修复 extractThinkingBlocks 函数以处理非字符串输入，确保返回有效值；更新 patchAssistantBlock 函数以处理未定义的文本 ([4666bc0b](https://github.com/whatevertogo/astrcodey/commit/4666bc0bc3b1b0d12d1234de291b1567fe6f2390))
- 更新计划模板和工具定义，替换“开放问题”为“假设” ([66abcabf](https://github.com/whatevertogo/astrcodey/commit/66abcabf80996bddda77d149e7d646df9641c588))
- 更新 ShellTool 描述，包含默认超时时间信息 ([f76fefbc](https://github.com/whatevertogo/astrcodey/commit/f76fefbcf6011b6297af95fdd3a3e65f39f2dd2e))
- 优化事件处理逻辑，使用 inspect 方法简化代码 ([046f99de](https://github.com/whatevertogo/astrcodey/commit/046f99def339894232297972d9c6f5fffff7a139))
- 更新 OpenCode 链接，修正项目致谢部分的描述 ([fb92b5fa](https://github.com/whatevertogo/astrcodey/commit/fb92b5fac1b4eef0c89512c3936e123f24806b52))
- 注释掉工具使用建议，避免误导用户 ([065e0046](https://github.com/whatevertogo/astrcodey/commit/065e00467edc69afecb0ba249abd55a16311c995))
- 优化提醒逻辑，使用模式匹配处理 HookEffect，简化错误处理 ([7bacc970](https://github.com/whatevertogo/astrcodey/commit/7bacc9705cd2510f961f63f92c2724f2b8b5adc6))
- 更新 AgentError 处理逻辑，统一错误类型为 Internal，简化错误信息传递 ([e208d9d2](https://github.com/whatevertogo/astrcodey/commit/e208d9d2e7f4babf770b250a8be9edef819e0523))
- 简化端到端测试中的事件匹配逻辑；添加新的文档文件以描述 agentloop 类 ([7c87940f](https://github.com/whatevertogo/astrcodey/commit/7c87940fc8ce1cc4e67e63aa214582dd057d4f23))
- 更新任务指导方针，添加关于保密和多文件更改的说明 ([a59be72e](https://github.com/whatevertogo/astrcodey/commit/a59be72e6b41945001cf69f69e4ad6704dae009b))
- 移除未使用的字段，简化 RenderSpec::List 的匹配逻辑 ([17ca0216](https://github.com/whatevertogo/astrcodey/commit/17ca021691991d47af99e5b7f71ddbdb427aa448))
- 更新 PowerShell 和 Cmd 的命令延迟，调整超时时间以确保测试稳定性 ([99edec5e](https://github.com/whatevertogo/astrcodey/commit/99edec5eb262de7f9bf975d9fa7646427e90e277))
- **extension**: Preserve modified provider messages across provider hooks ([acf28ab5](https://github.com/whatevertogo/astrcodey/commit/acf28ab505c5f5e6a3837a96af265cd87aacfcd4))

### ♻️ Refactoring

- **tui**: 删除 TUI 重写相关的设计、需求和任务文档 ([5e0b8f85](https://github.com/whatevertogo/astrcodey/commit/5e0b8f85f8d68b5b9f16c45390c441a0760c8c5a))
- **tui**: Switch to pi-style terminal — no DECSTBM, no inline viewport ([0d980adf](https://github.com/whatevertogo/astrcodey/commit/0d980adf611302d683fd657c262b86e2194421fd))
- Unify ConfigManager/Capabilities storage and simplify ToolRegistry ([ab09d5ab](https://github.com/whatevertogo/astrcodey/commit/ab09d5abb3d08decff9a56dc8083ae1dae6d015f))
- **server**: Split http.rs into http/ submodules ([338a2d0e](https://github.com/whatevertogo/astrcodey/commit/338a2d0e62f9c8a0a3f5abbfa1962d59690d1ce4))
- 将多个依赖项更新为工作区引用以简化管理 ([65a1f3fe](https://github.com/whatevertogo/astrcodey/commit/65a1f3febee1db8358fa385e0ee30439c6947de3))
- 更新计划模式文档，删除冗余文件并简化模式切换上下文 ([4185fa39](https://github.com/whatevertogo/astrcodey/commit/4185fa3955ddb71fe3abe92d847e79b93db2e962))
- 更新会话创建逻辑，添加子会话工具集策略支持 ([270a3e58](https://github.com/whatevertogo/astrcodey/commit/270a3e585f6d41a919d77f85c3cd69e9db71140d))
- 更新子 agent 工具策略，添加递归限制以防止无界扩散 ([3a06fc6a](https://github.com/whatevertogo/astrcodey/commit/3a06fc6ab9677f2d5c5cde51ea272d47b6c93772))
- 更新子 agent 最大嵌套深度默认值为 2 ([41ba79c0](https://github.com/whatevertogo/astrcodey/commit/41ba79c00305bea5ee0c71e81b9c43a78c240132))
- 更新 SpawnRequest 结构体，添加 Default 派生以简化构造 ([e14bc1ca](https://github.com/whatevertogo/astrcodey/commit/e14bc1ca4b7c79b5092d9b836eddf358281b117f))
- 添加子会话工具集策略支持，更新相关逻辑和文档 ([4342b016](https://github.com/whatevertogo/astrcodey/commit/4342b01667132551aad50a9d380901ab835cb0c5))
- 添加 Agent 行为限制配置，更新相关文档和测试用例 ([c47a9253](https://github.com/whatevertogo/astrcodey/commit/c47a9253bf88f486a015e31dcf6a93b5900616de))
- 更新扩展系统以移除过时字段并优化执行模式处理 ([d791c29d](https://github.com/whatevertogo/astrcodey/commit/d791c29d9fc4c568dd10721020d386357eb371f1))
- 更新文档中的模块名称以提高一致性 ([00f3c0ae](https://github.com/whatevertogo/astrcodey/commit/00f3c0aeb7ed3d045ecfae209c0b1be179af4e84))
- 更新文档以反映会话运行时的功能和代码行数变化 ([0451814d](https://github.com/whatevertogo/astrcodey/commit/0451814da7c09fb4e46acbcb3b4ea37be2ad5cf6))
- 优化代码结构和注释，增强可读性和错误处理 ([565b095f](https://github.com/whatevertogo/astrcodey/commit/565b095f2b550d6ca5c87e41e378719aab5fedf7))
- 优化 TCP_NODELAY 设置的注释格式 ([ec472db9](https://github.com/whatevertogo/astrcodey/commit/ec472db9e07f7da94d033f1bfe53a7eb8a4d6b78))
- Replace transient system instructions with user message for skill commands ([ec0b9544](https://github.com/whatevertogo/astrcodey/commit/ec0b95445c71b07e74379b63bc2e5af9332da9d8))
- Replace event_tx with event_bus for unified event handling ([7e99fc82](https://github.com/whatevertogo/astrcodey/commit/7e99fc826bebb03a33891af439480e536bfd2115))
- 优化模块导入顺序，简化代码结构 ([cc3d1b21](https://github.com/whatevertogo/astrcodey/commit/cc3d1b215afe1cf67e4819bea863413a78d0b06e))
- Keep compact extension hooks, drop unused instructions binding ([b35fb820](https://github.com/whatevertogo/astrcodey/commit/b35fb8200c60dfc31f6f16d253bf6e7ed60f796c))
- Simplify auto-compact and clean up module architecture ([eb2b04b2](https://github.com/whatevertogo/astrcodey/commit/eb2b04b2e672937afb49d9664a293340b433ca20))
- 优化锁定处理，使用 unwrap_or_else 处理错误情况 ([0fff9ab1](https://github.com/whatevertogo/astrcodey/commit/0fff9ab1d8393113b7b7fb9479edef892ef062ff))
- 更新 Compact 的描述，移除冗余引号 ([f7cad43a](https://github.com/whatevertogo/astrcodey/commit/f7cad43a6a2bfddb28367e4791da45be4e01d946))
- 注释掉不再需要的待办事项，优化 TODO 文档结构 ([cd571819](https://github.com/whatevertogo/astrcodey/commit/cd571819e4be5215fc053bccb5825bedcb06ff2a))
- 简化代码格式，合并多行语句为单行 ([4dc1be1a](https://github.com/whatevertogo/astrcodey/commit/4dc1be1affc2357d41186fdada09527d1b00516c))
- 移除 Kimi 提供商相关代码，简化提供商模块 ([ae735075](https://github.com/whatevertogo/astrcodey/commit/ae7350750261d7b72644a84965f565bc059b14b9))
- 为 tokio 任务添加错误处理，确保任务崩溃时记录错误日志 ([270e7313](https://github.com/whatevertogo/astrcodey/commit/270e73134ecd944a55dbba960b6ac74d0629daa6))
- 清理 send 工具相关的注释，优化代码可读性 ([7226aef8](https://github.com/whatevertogo/astrcodey/commit/7226aef8591236566198730aec6a337878268ad3))
- 修复 CodeBlockRenderer 中的代码文本处理逻辑，确保正确去除首尾换行符 ([bfff1e3f](https://github.com/whatevertogo/astrcodey/commit/bfff1e3f593358082467d009ac50ddb91527931a))
- 暂时禁用 send 工具，待 session 管理完善后重新启用 ([a640cfbb](https://github.com/whatevertogo/astrcodey/commit/a640cfbbc942a37532b3abf1fad9a2568d14c9ac))
- 使用常量替代硬编码的键名，优化 AgentSessionControl 的延迟注入逻辑 ([ca48936b](https://github.com/whatevertogo/astrcodey/commit/ca48936b8df2326646818acb641970000146a1bc))
- 优化 Agent 配置和发现逻辑，更新文档注释 ([b2aaf69e](https://github.com/whatevertogo/astrcodey/commit/b2aaf69efdcc3cc9141e547e10e3cbf3d7d8a076))
- 优化配置加载和保存逻辑，使用异步任务处理文件操作 ([d1afa978](https://github.com/whatevertogo/astrcodey/commit/d1afa9784fd7b66510ec7fc0fbde1454255c5bfd))
- 优化 DEFAULT_IDENTITY 常量的格式，提高可读性 ([8d1fef4d](https://github.com/whatevertogo/astrcodey/commit/8d1fef4db72896f4ca01593099f4d8900531be4e))
- 精简默认身份描述，提升可读性 ([0099c3db](https://github.com/whatevertogo/astrcodey/commit/0099c3db6eb66cbfdb236dc7b0d3e5b8fb5487fd))
- 优化错误处理信息格式，提升代码可读性 ([056739dd](https://github.com/whatevertogo/astrcodey/commit/056739dd075b70e52abd5c057b076ba27ac683ff))
- 扩展 FFI 接口，支持 ReplaceMessages 和 AppendMessages 功能 ([e99aa294](https://github.com/whatevertogo/astrcodey/commit/e99aa2948ca64c1c2d9f16b1b77e4c25ec6c5e3f))
- 更新任务指导原则，明确处理用户请求的策略和代码验证要求 ([a3983b40](https://github.com/whatevertogo/astrcodey/commit/a3983b400c8d7911c5a15f3e1123c84e2d04eb9a))
- 优化非阻塞任务派发逻辑，减少不必要的变量使用 ([25eacbd2](https://github.com/whatevertogo/astrcodey/commit/25eacbd2ce253f6b88634babef2ae55fe7cbeddb))
- 简化方法参数格式，提升代码可读性 ([5df2c074](https://github.com/whatevertogo/astrcodey/commit/5df2c0748bae249d1a82050b29249850344589fb))
- 添加 futures 依赖并优化 MCP 工具发现逻辑，提升性能 ([13c2652c](https://github.com/whatevertogo/astrcodey/commit/13c2652c4af051e5f921075f2add9bbdde3f1f01))
- 增强 PostToolUseResult 处理逻辑，添加修改标志以优化返回结果 ([a978c2b8](https://github.com/whatevertogo/astrcodey/commit/a978c2b8db4ec1445be2e20d555a89e61f4babf4))
- 使用 getter 方法替代直接访问 Registrar 结构体字段，增强封装性 ([d94a0ebf](https://github.com/whatevertogo/astrcodey/commit/d94a0ebf5b9f88b8699b6cf04006ba5520c5eb84))
- 优化代码格式，简化函数参数和结构体定义 ([509ecb20](https://github.com/whatevertogo/astrcodey/commit/509ecb2080a35c58becf14d20002ebc82bb6cf64))
- Introduce shared caching mechanism across extensions for improved performance and reduced redundant discovery calls ([1960993f](https://github.com/whatevertogo/astrcodey/commit/1960993fcbba09125eff7dd00f8387e209be93f0))
- 移除不必要的 HashMap 导入，简化代码 ([fe6f5f34](https://github.com/whatevertogo/astrcodey/commit/fe6f5f340844ce7ee52de91d34aac4e67a5afc39))
- 移除不必要的配置字段，简化扩展上下文 ([015a5f0f](https://github.com/whatevertogo/astrcodey/commit/015a5f0fead563dba2e6455f4bb69184790cb8de))
- 移除不必要的配置初始化，简化工具调用上下文 ([192b4c7e](https://github.com/whatevertogo/astrcodey/commit/192b4c7ef6b6f9f0af56dce95e168811a65853d9))
- 重构扩展系统为类型化注册模型 ([cf120f6a](https://github.com/whatevertogo/astrcodey/commit/cf120f6ab0020171cab7f108d9ea73c159b44380))
- 移除嵌套深度计算逻辑和相关测试，简化子会话派生流程 ([6763de75](https://github.com/whatevertogo/astrcodey/commit/6763de75edf5a81fcf28c1c1eeb1b8f19100483a))
- 更新文档描述，简化可用代理说明；调整测试用例以匹配新格式 ([e11ed175](https://github.com/whatevertogo/astrcodey/commit/e11ed175210f8dc3320600971dd131d15bc1575d))
- 简化代码逻辑，合并重复的消息块处理 ([36635896](https://github.com/whatevertogo/astrcodey/commit/36635896d1583d9f6c02928d3473fb81f8a2edfe))
- 优化系统提示获取逻辑，简化错误处理；更新子会话派生器结构注释 ([b52b0655](https://github.com/whatevertogo/astrcodey/commit/b52b0655513e76a7cec7dfdb286e4050cc162843))
- 统一使用 parking_lot::Mutex，优化锁的使用 ([7a6bddb9](https://github.com/whatevertogo/astrcodey/commit/7a6bddb9aa57ea01a7a9fc55a606b7817638f095))
- 使用 parking_lot::Mutex 和 RwLock 替换 std::sync::Mutex 和 RwLock，优化锁性能 ([b9d11127](https://github.com/whatevertogo/astrcodey/commit/b9d11127ea19869feed579d0c3aae7c2d02c43f2))
- Simplify built-in agent configuration and improve subsession menu handling ([9a0d3ee5](https://github.com/whatevertogo/astrcodey/commit/9a0d3ee545650ea487e3fa163f86a771b00a504b))
- Simplify auth token generation and update one_line_summary to use compact_inline ([3d4d28bd](https://github.com/whatevertogo/astrcodey/commit/3d4d28bd6572d3adbcd7538d39a4c7d719b11294))
- Extract BackgroundTaskCompletion helper methods and simplify pipeline ([78c602a2](https://github.com/whatevertogo/astrcodey/commit/78c602a249e033f14bb9ce79331acf1e6b6e8022))
- Cleanup background task pipeline ([d7b801d0](https://github.com/whatevertogo/astrcodey/commit/d7b801d06682808172d52376b932cd4a416777ce))
- 优化代码格式，调整错误处理和函数调用的排版 ([d26740ec](https://github.com/whatevertogo/astrcodey/commit/d26740ec30264e1866c5978d709777707ca31814))
- 优化代码格式，调整导入顺序和函数参数格式 ([bc47b156](https://github.com/whatevertogo/astrcodey/commit/bc47b156efc3711107bc35ac619cd90aff4f6610))
- 优化模块导入，合并 std 库的引入 ([8d3d846e](https://github.com/whatevertogo/astrcodey/commit/8d3d846e63a7553b6eaed7ca7b0e2e9c611be4c7))
- 移除 CLAUDE.md 中关于 Tauri v2 桌面应用的描述 ([582fecdb](https://github.com/whatevertogo/astrcodey/commit/582fecdb3bc399d4836e0b2d9b0dfa0890e7d296))
- Standardize code formatting and remove unnecessary semicolons ([9c140b71](https://github.com/whatevertogo/astrcodey/commit/9c140b7112dc4473342bd67fa71fe3681251734a))
- 添加 TODO 注释以改进 sidecar 可执行文件定位方法 ([48305045](https://github.com/whatevertogo/astrcodey/commit/48305045de96d51d360a566a73c5f85b23f5d05c))
- 添加 stream_request 方法，允许更多参数并优化请求处理 ([f21aada5](https://github.com/whatevertogo/astrcodey/commit/f21aada54268d8b3348a67d853e55a7cd94cdd0e))
- 统一代码格式，优化多处代码排版 ([7be9d523](https://github.com/whatevertogo/astrcodey/commit/7be9d5231638accc6d0ece61f80023d579e544da))
- 限制历史记录条目数量，优化 ComposerState 的历史管理 ([7286b4c1](https://github.com/whatevertogo/astrcodey/commit/7286b4c171d611da8785426043c92f8cfb60be7e))
- Refactor: 优化系统提示快照构建逻辑，移除冗余函数并简化代码
feat: 增加工具调用背景状态处理，扩展事件阶段逻辑 ([5573aedd](https://github.com/whatevertogo/astrcodey/commit/5573aeddf965dc1da417245f33774be0a28067be))
- 移除未使用的工具和逻辑，简化代码结构 ([13b8ac30](https://github.com/whatevertogo/astrcodey/commit/13b8ac30b928a11d42bd3f3935785e37e62c52da))
- 替换 ConversationReadModel 为 SessionReadModel，简化会话快照处理 ([743f0005](https://github.com/whatevertogo/astrcodey/commit/743f0005b2d3507dac5382d41dd668f36e0a6577))
- 移除不再使用的工具列表和相关逻辑，简化扩展和代理配置 ([884799fe](https://github.com/whatevertogo/astrcodey/commit/884799fe5434292cedb2c7a39cf29b3cfe7f1c30))
- 移除不再使用的切换代理模式命令 ([300ea95b](https://github.com/whatevertogo/astrcodey/commit/300ea95bba747aca099af15dfcb7a32182f5b589))
- 优化 TUI 模块的导入，调整 ratatui 的使用方式 ([20cb6477](https://github.com/whatevertogo/astrcodey/commit/20cb64772992e649662b168f2ec3646623ea59ee))
- 优化代码格式，合并重复的 use 声明，简化函数调用 ([05bbd778](https://github.com/whatevertogo/astrcodey/commit/05bbd7786356b20bc1ef92283b97b2ea3ced671c))
- 重构 TUI 事件系统并添加 JSON 修复逻辑 ([f380dae3](https://github.com/whatevertogo/astrcodey/commit/f380dae38a21d1cad4f29afb0a1522ee2a0a3a5c))
- 更新依赖项和优化 TUI 渲染逻辑，简化状态管理 ([247a5f80](https://github.com/whatevertogo/astrcodey/commit/247a5f80838252a3f01bcb670ec4ae6dd586b5df))
- 优化代码格式，简化响应处理和导入顺序 ([1205075a](https://github.com/whatevertogo/astrcodey/commit/1205075ad3d8f2f36e3752e0f0e2de72ace81887))
- 重构项目路径处理，使用可读的项目标识符替代哈希值 ([19f02ee2](https://github.com/whatevertogo/astrcodey/commit/19f02ee2feb79e4ade10cfcacef3ece4e7a73fe9))
- 移除 ToolOrigin 枚举中的冗余变体 Mcp，简化代码 ([1ab8d8b0](https://github.com/whatevertogo/astrcodey/commit/1ab8d8b0f3ff61df2cea5526114b7890d6f4076b))
- 更新 Skill Tool 描述和参数说明，优化技能内容格式 ([78466750](https://github.com/whatevertogo/astrcodey/commit/78466750704cc5597294b5c9e30bb42f98cb4114))
- 优化代码格式，调整 compact_messages_with_render_options 调用的换行 ([9378dde6](https://github.com/whatevertogo/astrcodey/commit/9378dde6892d46e3f514ed8eb651f835921530a3))
- 更新压缩模块以支持分析和摘要结构，增强输出格式 ([21c42d0b](https://github.com/whatevertogo/astrcodey/commit/21c42d0bd99bbdbe065b19fc13fb7c2004d2a48e))
- 重构压缩相关结构，简化代码逻辑并移除冗余检查 ([b885a041](https://github.com/whatevertogo/astrcodey/commit/b885a041a48f8b18c254a936746dc8d8729ef00a))
- 将 Agent 重命名为 AgentLoop，更新相关引用以提高一致性 ([e1482ff7](https://github.com/whatevertogo/astrcodey/commit/e1482ff7e8d5185321ac50f732ea1bdd4fe198a4))
- **server**: 同步会话与事件持久化链路 ([cd1db7cc](https://github.com/whatevertogo/astrcodey/commit/cd1db7cc25d9906ca1985c63202598b6c3eb1f03))
- **repo**: Remove legacy root adapters and consolidate implementation into crates ([21454500](https://github.com/whatevertogo/astrcodey/commit/21454500e4f32aa378cc9c3b742b602f95337648))

### 📝 Other

- 🐛 fix(test): 增加 abort 测试超时时间以修复 CI flaky test

CI 环境下 tokio::time::timeout 1 秒不够用，导致
abort_stops_inner_turn_before_late_provider_events_are_persisted
间歇性失败。将超时从 1s 增加到 5s，等待间隔从 100ms 增加到 200ms。 ([9723c8b5](https://github.com/whatevertogo/astrcodey/commit/9723c8b5ea906d5540b459e9a3da12ea2d31724f))
- ✨ feat(extension): 将内置模式系统迁移到插件并新增快捷键绑定与状态栏项注册

crates/astrcode-cli/src/tui/
- 移除内置 AppMode 枚举和模式切换逻辑（新增 status_items 和 keybindings 字段支持插件注册）
- 新增 keybinding.rs 模块定义插件快捷键运行时
- 实现 slash palette UI（滑动窗口）和动态高度 panel 渲染
- 支持 Shift+Tab 快捷键分发给插件命令

crates/astrcode-core/src/extension.rs
- 扩展 Registrar 支持 status_item 注册
- 新增 StatusItem 和 StatusItemUpdatePayload 类型

crates/astrcode-extension-mode/src/lib.rs
- 将内置模式逻辑迁移到插件（注册 /mode 命令、Shift+Tab 快捷键、状态栏项）

crates/astrcode-protocol/src/events.rs
- ExtensionCommandList 通知新增 keybindings 和 status_items 字段
- 新增 StatusItemUpdate 通知

crates/astrcode-protocol/src/http.rs
- SlashCommandListResponseDto 新增 keybindings 和 statusItems 字段

crates/astrcode-extensions/src/runner.rs
- 新增 collect_keybindings 和 collect_status_items 方法

crates/astrcode-server/src/handler/
- 广播 ExtensionCommandList 时包含快捷键和状态栏信息
- /mode 命令成功时推送 StatusItemUpdate 通知

frontend/src/services/
- protocol.ts 新增 KeybindingInfo 和 StatusItemInfo 解码器
- types.ts 新增对应类型定义
- conversation.ts 新增 statusItems 状态字段 ([3e8dfc41](https://github.com/whatevertogo/astrcodey/commit/3e8dfc4192f8376338ebf507edb575d384073a38))
- Add todo ([9fa4bf5f](https://github.com/whatevertogo/astrcodey/commit/9fa4bf5f6aa4010bce3216f200955d6b9d31813d))
- Fix frontend Prettier formatting in protocol and Vite config

Agent-Logs-Url: https://github.com/whatevertogo/astrcodey/sessions/3c895a39-a2ae-4f4f-ac3e-1de837d3fa5b

Co-authored-by: whatevertogo <149563971+whatevertogo@users.noreply.github.com> ([172fee74](https://github.com/whatevertogo/astrcodey/commit/172fee744fe0dd4065f5919f21b773e6248e5523))
- ✨ feat: 支持一次性子 session 的自动回收

子 agent 创建的子 session 默认标记为 ephemeral，在完成后自动回收存储，
避免一次性子 session 持续占用磁盘空间。

crates/astrcode-core/src/extension.rs, storage.rs
- 新增 `SpawnSession.ephemeral` 字段和 `EventStore::recycle_session` 方法

crates/astrcode-extension-agent-tools/src/lib.rs
- 子 agent 创建的 session 默认标记为 ephemeral

crates/astrcode-extensions/src/runner.rs, runtime.rs
- 向下透传 ephemeral 字段至 SpawnRequest

crates/astrcode-server/src/session_manager.rs, session_spawner.rs
- 新增 recycle_session 包装；child session 完成/失败时均执行回收

crates/astrcode-storage/src/session_repo.rs
- 实现回收：将子 session 目录移至 .recycled/ 下保留原始数据，非子 session 回退删除 ([ea441314](https://github.com/whatevertogo/astrcodey/commit/ea441314381c7d23a07d9a8a30354e777b992431))
- Tool_pipeline 注释 ([108331e4](https://github.com/whatevertogo/astrcodey/commit/108331e4e80c7b0f5b8169ba5ef5451ad84e9143))
- Fmt ([4404151a](https://github.com/whatevertogo/astrcodey/commit/4404151a71516f8fc14aac2275477a2627d8ca44))
- Fmt ([6236add0](https://github.com/whatevertogo/astrcodey/commit/6236add04f20da1bd13bc8f8db339195a4d33a68))
- Potential fix for pull request finding

Co-authored-by: Copilot Autofix powered by AI <175728472+Copilot@users.noreply.github.com> ([11392225](https://github.com/whatevertogo/astrcodey/commit/113922252e8b98971ab68353644fddea31d91963))
- Refactor session runtime and event handling

- Moved session runtime event broadcasting to `SessionRuntimeState` with a dedicated broadcast channel.
- Removed `SessionServices` struct and integrated its functionality into the session runtime.
- Added new module `session_setup` for building tool registry snapshots and system prompts.
- Introduced `TurnHandle` for managing active turns, allowing for completion and abortion of turn tasks.
- Updated `drive_agent` to handle event dispatching through the session's emit method and optional sinks.
- Enhanced event handling in `turn_runner` to support new event structures and lifecycle hooks.
- Updated projections to include extra system prompts and fingerprints in the session read model. ([7e0a3599](https://github.com/whatevertogo/astrcodey/commit/7e0a3599717f769f8bcd4c1ece1a520a72fc0d46))
- Update README_CN.md ([0501a4b3](https://github.com/whatevertogo/astrcodey/commit/0501a4b3fe7cd7d5171f099e865464555c01b93c))
- Update README.md ([a3010ebe](https://github.com/whatevertogo/astrcodey/commit/a3010ebe04d648a808ad08f71eeedaa95f460be5))
- Refactor extension handling and improve JSON parsing

- Updated `ExtensionRunner` to ensure consistent extension insertion before releasing locks, reducing contention.
- Simplified event emission in `run_agent_turn_task` by consolidating event creation into a single method.
- Introduced `HttpServerError` enum for better error handling in HTTP server operations.
- Enhanced JSON parsing and repair functionality in `json_repair.rs` to handle common formatting issues from LLM providers.
- Added new module `mcp_visibility.rs` to manage MCP tool visibility and discovery.
- Refactored session repository methods in `session_repo.rs` to use asynchronous file operations for improved performance.
- Updated snapshot management in `snapshot.rs` to utilize asynchronous file handling.
- Minor code cleanups and optimizations across various modules for better readability and performance. ([ae77df02](https://github.com/whatevertogo/astrcodey/commit/ae77df02937d5c7fc8983777b832bd1e3a21afbd))
- Png ([036fd4cb](https://github.com/whatevertogo/astrcodey/commit/036fd4cb320b1eb1caf86e7d033d23e21a57180f))
- Png ([9941b7c7](https://github.com/whatevertogo/astrcodey/commit/9941b7c710eb7c061981a844decdef822bf4fc90))
- Refactor session management in the server

- Introduced a new `SessionManager` struct to encapsulate session lifecycle management, including creation, opening, and deletion of sessions.
- Updated command handlers to utilize the new `SessionManager` for session operations instead of directly interacting with the event store.
- Refactored the `ServerRuntime` to include the `SessionManager` and adjusted related tests accordingly.
- Removed redundant background task cleanup methods from command handlers, delegating this responsibility to the `SessionManager`.
- Enhanced session runtime state management by introducing `SessionRuntimeRegistry` and `SessionRuntimeState` to handle transient session-specific data.
- Updated HTTP routes to leverage the new session management structure, ensuring consistent session handling across the application. ([8515fd81](https://github.com/whatevertogo/astrcodey/commit/8515fd81f7cea93bd0f653c07828c517160dfa5c))
- Implement feature X to enhance user experience and optimize performance ([4f7b16ca](https://github.com/whatevertogo/astrcodey/commit/4f7b16ca2710dde78cc95e0f0d22f88fd9c2d49b))
- Refactor code structure for improved readability and maintainability ([69447763](https://github.com/whatevertogo/astrcodey/commit/694477630fb86d30311d049cffc8c0f8c9730f7d))
- Refactor session management to use EventStore directly

- Replaced SessionManager with direct EventStore usage across the codebase.
- Updated session handling in CommandHandler, ServerSessionSpawner, and HTTP routes.
- Introduced a new Session struct that encapsulates session operations and interacts with EventStore.
- Adjusted tests to align with the new session management approach. ([b45d4817](https://github.com/whatevertogo/astrcodey/commit/b45d481704eab7ce48277df5be28e22e24e0e6a7))
- Implement feature X to enhance user experience and optimize performance ([d9400339](https://github.com/whatevertogo/astrcodey/commit/d9400339dca7a0f3073e57bf06e258f2d3b45cd8))
- Refactor extension runtime handling and remove unnecessary runtime references

- Removed the `ExtensionRuntime` from the `ExtensionLoader` and `ExtensionRunner` constructors, simplifying the extension loading process.
- Updated the `ExtensionRunner` to manage session spawning and event bus communication directly, enhancing modularity.
- Refactored tests and integration points to align with the new runtime structure, ensuring all tests pass without runtime dependencies.
- Cleaned up unused code related to the previous runtime management, improving overall code clarity and maintainability. ([a10dade7](https://github.com/whatevertogo/astrcodey/commit/a10dade71d2f6d6877b8c5d37d6d0b744ef41fbf))
- Fmt ([dc707dba](https://github.com/whatevertogo/astrcodey/commit/dc707dbab31902614ae2730d0beddd5c6361ed3f))
- Plan view ([9826221d](https://github.com/whatevertogo/astrcodey/commit/9826221d73975bf13ba264b126797ad5b3356639))
- Refactor reasoning content handling across multiple modules

- Renamed `thinking_text` to `reasoning_content` in various structs and functions to improve clarity and consistency.
- Updated serialization and deserialization logic to accommodate the new field name.
- Adjusted tests and event payloads to reflect the changes in field naming.
- Enhanced the FindFilesTool to skip build output directories by default and added tests for this functionality.
- Introduced a new markdown document comparing AstrCode and kimi-cli, outlining strengths, weaknesses, and strategic recommendations for improvement. ([a5c2054a](https://github.com/whatevertogo/astrcodey/commit/a5c2054ac87740da21da5787780cb5cc07481155))
- Refactor tool definitions to use OnceLock for lazy initialization

- Updated the definition methods in various tools (EditFileTool, FindFilesTool, GrepTool, ApplyPatchTool, ReadFileTool, WriteFileTool, ShellTool, TaskTool) to utilize OnceLock for defining tool metadata, improving performance by avoiding redundant allocations.
- Consolidated tool definition logic into separate functions for better readability and maintainability.
- Adjusted the ToolRegistry to cache tool definitions and prompt metadata, enhancing lookup efficiency.
- Ensured that execution modes are correctly set and retrieved for each tool. ([610198b9](https://github.com/whatevertogo/astrcodey/commit/610198b92b8d892ba93cf316887d10a20fb70664))
- Refactor transport and TUI state management

- Introduced a `BootstrapState` enum to manage the bootstrap process in `InProcessTransport`.
- Added a `wait_until_ready` method to ensure commands are sent only when the transport is ready.
- Refactored the `apply` method in `TuiState` to delegate specific notification handling to dedicated methods for better readability and maintainability.
- Consolidated session management logic into separate methods for clarity.
- Improved message handling by creating utility functions for message role and label extraction.
- Enhanced the handling of tool calls and their results, ensuring proper state updates and message logging.
- Cleaned up the rendering logic in the TUI by extracting message body rendering into dedicated functions. ([0df54cdd](https://github.com/whatevertogo/astrcodey/commit/0df54cdd58541eb1221cf322cc7da9f005a16562))
- Refactor error handling in CommandHandler to use structured HandlerError enum

- Introduced a new HandlerError enum to replace ad-hoc string error handling.
- Updated methods in CommandHandler to return Result types using HandlerError.
- Modified error handling in HTTP routes to respond with appropriate error messages based on HandlerError.
- Removed unused completeBlock delta handling from frontend and adjusted related types and services.
- Ensured all error messages are consistent and provide clear context for failures. ([c9739f01](https://github.com/whatevertogo/astrcodey/commit/c9739f016617c5bfdcc895291a425bd5444029e2))
- Fmt ([1204d521](https://github.com/whatevertogo/astrcodey/commit/1204d5210439d8eb633fe202fe4f2c10bddfb358))
- 简化命令名称和标签的定义，提升代码可读性 ([50084152](https://github.com/whatevertogo/astrcodey/commit/50084152756d214cc9491164bd53c5fa7f8a9d3c))
- Format ([b163e54d](https://github.com/whatevertogo/astrcodey/commit/b163e54d533d138bd7c0e1f7c4f101572e1f13eb))
- Refactor agent module: Introduce shared_context for common types and signals

- Added `shared_context.rs` to encapsulate shared types and signals across agent components.
- Updated imports in `loop_tests.rs`, `mod.rs`, `tool_exec.rs`, `tool_pipeline.rs`, `tool_types.rs`, and `util.rs` to use the new `shared_context` module.
- Moved `AgentSignal` and `send_event` functions to `shared_context.rs`.
- Adjusted tool execution logic in `tool_pipeline.rs` to utilize the new shared context.
- Improved organization and clarity of the agent module by reducing direct dependencies on the loop module. ([b0be6ca7](https://github.com/whatevertogo/astrcodey/commit/b0be6ca72826cdfd346eb23d1281656ac07de8fb))
- Refactor session management to use SessionId type

- Updated the SessionManager and related functions to accept and return SessionId instead of string for parent_session_id.
- Modified the SessionSpawner to handle SessionId for parent_session_id and related operations.
- Adjusted event handling in ProgressTx and append_child_payload functions to work with SessionId.
- Refined tests to ensure compatibility with the new SessionId type.
- Cleaned up legacy code related to session path handling in FileSystemSessionRepository.
- Enhanced error handling in EventLog for better clarity on missing event logs.
- Updated various tests to reflect changes in session ID handling and ensure correctness. ([175ec47b](https://github.com/whatevertogo/astrcodey/commit/175ec47b48250e37d4312b4bcf7333d9fca6281a))
- Remove deprecated tools and associated test support

- Deleted `taskWrite` tool implementation and its tests, which managed execution-task snapshots.
- Removed `tool_search` tool implementation and its tests, responsible for searching external tools.
- Eliminated `writeFile` tool implementation and its tests, which handled file creation and overwriting.
- Removed the main library file that contained references to the deleted tools.
- Deleted test support functions that were used for testing the removed tools. ([fd3caf82](https://github.com/whatevertogo/astrcodey/commit/fd3caf824de18521343c1a1e815fe542dcfd18fa))
- Remove Skill Tool and Related Code

- Deleted the Skill tool implementation from the adapter-tools module, including its tests and references.
- Removed the skill specification definitions from the adapter-skills module.
- Updated the adapter-tools module to remove references to the Skill tool.
- Introduced a new crate `astrcode-extension-skill` for Claude-style skill discovery and on-demand skill loading.
- Added a new extension that contributes a skill index during prompt building and allows for skill execution.
- Updated the server bootstrap process to register the new skill extension.
- Cleaned up unused fields in the HTTP protocol related to skill invocation. ([38dabad6](https://github.com/whatevertogo/astrcodey/commit/38dabad6ab5c315c2e04b8487756c620f9b23918))
- Remove context window management modules and related functionality

- Deleted the following modules: `lib.rs`, `micro_compact.rs`, `mod.rs`, `prune_pass.rs`, `request.rs`, `settings.rs`, `token_usage.rs`, `tool_result_budget.rs`, `tool_results.rs`.
- Removed associated structs, functions, and logic related to context window management, including micro compacting, pruning, and tool result budgeting.
- Eliminated template files for compact summaries, including `base.md` and `incremental.md`. ([51b287f5](https://github.com/whatevertogo/astrcodey/commit/51b287f5595b6b012cbf5ab44c15a7e6fcef2f31))
- Remove obsolete specifications for configuration system, extension system, headless execution, LLM providers, prompt composition, server runtime, session-first architecture, session storage, tool system, and TUI frontend. These changes are part of the archiving process for the astrcode-v2-architecture, ensuring that outdated documentation is cleared to maintain focus on current development efforts. ([25013760](https://github.com/whatevertogo/astrcodey/commit/25013760fac7aca4f424b33243b766f3f947e89c))
- Refactor tool names and descriptions for consistency and clarity

- Renamed `findFiles` to `find` and updated related descriptions and parameters.
- Updated `grep` tool to remove deprecated aliases and improve error messages.
- Changed `applyPatch` to `patch` with corresponding updates in error handling and metadata.
- Refactored `readFile` to `read`, enhancing its description and adding support for reading persisted tool results.
- Adjusted `writeFile` to `write`, clarifying its usage and error messages.
- Enhanced `ShellTool` to include an optional `intent` field for better auditing.
- Updated tests to reflect the new tool names and ensure functionality remains intact. ([58bc3dcc](https://github.com/whatevertogo/astrcodey/commit/58bc3dcc1b8c7f8d3d8e83241fb2de5ca0b87598))
- Remove obsolete protocol fixture files and related tests

- Deleted protocol fixture files for plugin and terminal v1, including JSON files for initialization, invocation, cancellation, and error handling.
- Removed corresponding test cases that relied on these fixtures, ensuring a clean codebase without unused resources. ([f2e71b25](https://github.com/whatevertogo/astrcodey/commit/f2e71b25105904f82feb877a353fab0d13f5e0a4))
- Align server internals around explicit agent, session, transport boundaries

This staging batch normalizes the server-side module topology by moving compact, loop, session, and transport logic into focused submodules, while adding HTTP payload/types and routing surfaces that make HTTP mode an explicit boundary instead of file-local plumbing. The goal is to keep behavior equivalent but reduce coupling and make future extension points (agent/session/http) discoverable.

Constraint: Module reorganization must keep existing behavior for agent loop, session flow, and transport entrypoints
Constraint: New HTTP/session/payload paths must stay inside crate boundaries defined in AGENTS and protocol docs
Rejected: Keep old flat module names with compatibility aliases | would preserve duplicated ownership and weaken boundary clarity
Confidence: medium
Scope-risk: moderate
Reversibility: messy
Directive: 后续改动应优先在对应子模块补全实现，避免把新逻辑回填到旧平铺文件名以免再次引入边界回退
Not-tested: Not run (direct commit requested) ([8d51a283](https://github.com/whatevertogo/astrcodey/commit/8d51a283f000eb0623b188694459458503500fef))
- Refactor context management and prompt composition

- Updated `astrcode-context` to improve context window management and remove system prompt assembly responsibilities.
- Introduced `astrcode-prompt` crate for system prompt composition, including a new `PromptComposer` and a pipeline for building prompts.
- Simplified the `LlmContextAssembler` by removing direct dependencies on prompt assembly, delegating this to the new `PromptComposer`.
- Enhanced the `Agent` logic to utilize the new prompt composition pipeline and refactored compacting logic to streamline message preparation.
- Updated tests to reflect changes in context and prompt handling. ([9b9854da](https://github.com/whatevertogo/astrcodey/commit/9b9854da46be820678ecf63aadc411fb00e7a7d9))
- Refactor agent loop tests and bootstrap process to utilize LlmContextAssembler

- Consolidated LlmProvider implementations to streamline message handling and context management.
- Removed unused structures and redundant code in agent loop tests.
- Updated bootstrap process to initialize LlmContextAssembler instead of separate prompt provider.
- Enhanced error handling during message compaction in CommandHandler.
- Adjusted test cases to reflect changes in system prompt handling and context assembly.
- Improved overall code readability and maintainability by reducing complexity in session management. ([809e6dfb](https://github.com/whatevertogo/astrcodey/commit/809e6dfb4a2440e11fb40fa6a48ac6f149d70d48))
- Refactor agent module structure: move agent logic to agent_loop, remove agent_turn and agent_types

- Introduced a new file `agent_loop.rs` to encapsulate agent-related functionality.
- Removed `agent_turn.rs` and `agent_types.rs` as their contents have been integrated into `agent_loop.rs`.
- Updated references in `handler.rs`, `lib.rs`, and `session_spawner.rs` to use the new `agent_loop` module.
- Added comprehensive tests for agent loop functionality in `agent_loop_tests.rs`. ([442e8065](https://github.com/whatevertogo/astrcodey/commit/442e80653ce19bf00339b504d9887987ff834002))
- 清理工具与提示词架构，统一基础能力并稳定缓存策略

本次提交聚焦于前一阶段的架构收敛：工具能力加载从抽象 source 切换为显式注册快照，移除冗余工具来源层，保留内置与扩展的清晰边界；提示词流水线也按缓存友好顺序重组，并改为以 API tools schema 作为工具能力来源，降低 prompt 与协议重复源导致的漂移。

同时将 OpenAI 的提示词缓存能力纳入通用 LLM 配置路径，通过 capability 触发 key/保留时长注入，并补齐关键测试与文档，使后续迁入 SDK 的基础能力边界更干净。

Constraint: 用户要求后续不保留兼容层、以更干净无歧义的基础能力形式演进
Constraint: 现有 crates 分层约束要求保持能力边界与已有 provider 能力开关一致
Constraint: 仅在实现目标范围内改动，避免新增外部依赖
Rejected: 保留 ToolSource 插件源抽象 | 与目标“基础能力内聚”冲突，增加无效耦合
Rejected: 在 prompt 中手工拼接工具清单 | 与模型 tools schema 重复，难以保证长期一致
Confidence: high
Scope-risk: moderate
Reversibility: clean
Directive: 若再引入新能力，请先落到 ToolRegistry 快照与扩展目录，不要回退到重复的能力来源层
Tested: cargo fmt --check; cargo test -p astrcode-prompt --lib; cargo test -p astrcode-core --lib; cargo test -p astrcode-ai --lib; cargo test -p astrcode-extensions --lib; cargo test -p astrcode-server --lib; cargo clippy -p astrcode-server --all-targets -- -D warnings
Not-tested: 未执行全量跨 crate 的 all-features 集成测试
Related: 会议与讨论中明确的工具加载清理方向 ([d34ca5a4](https://github.com/whatevertogo/astrcodey/commit/d34ca5a449b39932042d14335b935fdf8a7b2fc9))
- Refactor system prompt handling and improve session management

- Moved the rendering of the system prompt to occur after project rules in `render_system_prompt`.
- Updated the `add_plugin_system` function to clarify the purpose of the `custom` key.
- Replaced the `PromptProvider` trait with a direct string for the system prompt in the `Agent` struct.
- Refactored the session management to store the system prompt directly in the `SessionState`.
- Enhanced the `build_system_prompt_snapshot` function to construct the system prompt from various sources.
- Updated the `CommandHandler` to manage system prompts more effectively during session creation and submission.
- Added tests to ensure the system prompt is configured correctly and reused across sessions.
- Sorted tool definitions by name in the `ToolRegistry`.
- Created a TODO file for future improvements in handler and prompt system design.

Co-authored-by: Copilot <copilot@github.com> ([6b0880ca](https://github.com/whatevertogo/astrcodey/commit/6b0880ca3aa9a9ff635ff08b1ff17640195ef044))
- Add file handling tools and shell execution improvements

- Introduced `WriteFileTool` for creating and overwriting files with complete content.
- Added tests for file reading and writing functionalities, including pagination and inline image handling.
- Enhanced `ShellTool` to support streaming stdout and stderr with event notifications.
- Implemented timeout handling in shell execution, returning partial output if the command exceeds the specified duration.
- Updated tests to verify shell command output and timeout behavior. ([30d9b7db](https://github.com/whatevertogo/astrcodey/commit/30d9b7db842b5dd3da0cd41f008ee3b8099cf96a))
- Enhance retry policy with exponential backoff and jitter; refactor TUI session handling and state management; improve tool result budget management and file access tracking; update configuration error handling; refine extension event structure and logging; optimize session repository for better performance; streamline path resolution utilities; and various code cleanups and optimizations across multiple modules. ([37108830](https://github.com/whatevertogo/astrcodey/commit/37108830a865f64ae616ea74a3d031511279a394))
- 删除了对中止命令的支持，更新相关解析逻辑 ([06e3f0bc](https://github.com/whatevertogo/astrcodey/commit/06e3f0bc5b2d89e6eed1ad8f4a248f48ee1832d2))
- Refactor and enhance tool definitions and implementations

- Updated descriptions in `astrcode-prompt` to clarify functionality.
- Translated and refined comments in `astrcode-tools` for better clarity.
- Improved parameter descriptions in `readFile`, `writeFile`, `editFile`, and `apply_patch` tools for better usability.
- Implemented detailed error handling and metadata for `apply_patch` tool.
- Added normalization for grep arguments to support adapter-style aliases.
- Enhanced test coverage for file operations and tool functionalities.
- Fixed tool registry to ensure proper exposure of built-in tools.

Co-authored-by: Copilot <copilot@github.com> ([751db89c](https://github.com/whatevertogo/astrcodey/commit/751db89cb35cdb69a2e5b9beda99e6dda6c0a804))
- Refactor EventStore implementation in NoopEventStore and FileSystemSessionRepository

- Updated NoopEventStore to use Event instead of SessionEvent, modifying methods to handle Event creation and appending.
- Enhanced create_session to return the created Event.
- Adjusted append_event to return the appended Event and manage sequence numbers.
- Modified replay_events and replay_from to work with Event instead of SessionEvent.
- Refactored FileSystemSessionRepository to align with the new Event structure, updating session creation and event appending logic.
- Improved session listing to include sessions from the filesystem.
- Updated tool results in various tools to include error handling and duration metrics.
- Cleaned up code formatting and improved readability across multiple files. ([8f09ed38](https://github.com/whatevertogo/astrcodey/commit/8f09ed38b205c5631760e6cc104217adfd30493e))
- 添加会话管理功能，支持从磁盘打开会话并注册元数据；实现内存中的无操作事件存储；更新文档和测试文件。 ([0d7a0f16](https://github.com/whatevertogo/astrcodey/commit/0d7a0f1618df99d8cdbbd795dfb9fe3495146119))
- 1 ([7a2160a0](https://github.com/whatevertogo/astrcodey/commit/7a2160a0ea9068ecd091014da204bc3393ed7080))


