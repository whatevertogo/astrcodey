# AstrCode 发布指南

本文记录 AstrCode 的版本策略、Release PR 流程、元数据和锁文件同步规则以及多平台分发链路。

## 1. 版本策略（SemVer）

- **主仓 Rust Workspace / CLI / Desktop / npm**：共享根 `Cargo.toml` 中 `[workspace.package].version` 作为唯一版本号来源。
  - 在 `0.x.y` 阶段遵循 Cargo 语义化版本约定：**破坏性变更**（协议/存储格式/配置/公开行为不兼容，Conventional Commits 中使用 `feat!:` / `fix!:` 或 `BREAKING CHANGE:` footer）升级 `minor`（`0.x.0`）；其余向后兼容的修复与演进升级 `patch`（`0.x.y`）。
  - 达到 `1.0.0` 后遵循标准 SemVer（breaking → `major`，`feat` → `minor`，`fix`/`perf` → `patch`）。
- **crates.io 发布策略**：当前全仓 28 个 workspace 成员统一通过 `[workspace.package].publish = false`（`publish.workspace = true`）显式禁用 crates.io 发布，仅以预编译二进制、桌面安装包与 npm 包分发。
- **Python SDK（`sdks/python`）**：`astrcode-s5r` 维护与 S5R 3.0 协议绑定的独立版本线（当前 `0.1.x`），不随主应用发版联动；其版本号唯一来源为 `sdks/python/pyproject.toml`（`s5r.__version__` 动态读取）。
- **测试 Fixture**：`crates/astrcode-extensions/tests/s5r-guest` 固定为 `version = "0.0.0"`，不参与主产品版本号递增（其 `Cargo.lock` 中引用的本地 `astrcode-*` 路径依赖版本由 `cargo update --workspace` 同步刷新）。

## 2. 标准发版流程（Release PR 模式）

推荐始终通过 **Prepare Release PR → 审核合并 → 自动打 Tag 与发布** 完成发版：

1. **创建 Release PR（`Prepare Release PR` workflow，`.github/workflows/weekly-release.yml`）**
   - 每周一 UTC 08:00（北京时间 16:00）自动触发，或通过 GitHub Actions `workflow_dispatch` 手动触发（可选 `auto` / `patch` / `minor` / `major` 与 `skip_ci_check`）。
   - 使用 `scripts/next-release-version.py` 基于严格 SemVer 排序（不依赖 tag 时间戳）找到最新 `v*` tag，并校验 `Cargo.toml` 版本与其一致。
   - 检查 `main` 当前 `HEAD` 的 `CI` workflow 是否已经全绿（未通过时定时任务自动跳过，手动触发报错中止，避免从红盘切版）。
   - 调用 `scripts/bump-release-version.sh <version>` 同步元数据，并用 `git-cliff --config cliff.toml` 更新 `CHANGELOG.md`。
   - 推送分支 `release/v<version>` 并自动创建或更新指向 `main` 的 Release PR（标题 `chore(release): prepare v<version>`）。
   - > 仓库设置提示：若使用默认 `GITHUB_TOKEN` 创建 PR，需在仓库 `Settings → Actions → General → Workflow permissions` 中开启 **Allow GitHub Actions to create and approve pull requests**（或配置 `RELEASE_PR_TOKEN` secret）。
2. **人工审核与合并**
   - 审核 Release PR 中的目标版本号（确认 `patch` / `minor` 语义是否正确）和 `CHANGELOG.md` 变更摘要，等待 PR 上的 `CI` 门禁通过后合并至 `main`。
3. **自动打 Tag 与发布（`Tag Merged Release` → `Release`）**
   - 合并至 `main` 后，`.github/workflows/tag-release.yml` 检测到 `Cargo.toml` 引入了尚未打 tag 且在 `CHANGELOG.md` 中存在 `## [<version>]` 条目的新版本。
   - 运行 `scripts/bump-release-version.sh --check <version>` 严格校验元数据与锁文件一致性。
   - 使用 `git-cliff` 生成注释并通过 `git tag -a v<version> --cleanup=verbatim` 保留完整 Markdown 标题后推送 tag，再经 `workflow_call` 调用 `.github/workflows/release.yml` 构建并发布。
4. **已有 Tag 恢复/重跑**
   - 若某次发布的构建或 npm 上传中途失败，可在 GitHub Actions 手动运行 `Release` workflow 并传入已有 `tag`（如 `v0.4.0`）。npm 发布步骤会先检查目标版本是否已存在，支持安全幂等重试。

## 3. 同步的版本文件

`scripts/bump-release-version.sh <version>` 与 `--check <version>` 共同维护以下文件：

| 文件 | 同步方式 |
|------|----------|
| `Cargo.toml` | `[workspace.package].version`（全部 28 个 workspace 成员通过 `version.workspace = true` 继承） |
| `Cargo.lock` | `cargo update --workspace`（仅更新本地 workspace 包，不触碰第三方依赖） |
| `crates/astrcode-extensions/tests/s5r-guest/Cargo.lock` | `cargo update --manifest-path ... --workspace`（刷新本地 `astrcode-*` 路径依赖版本） |
| `src-tauri/tauri.conf.json` | 省略 `"version"` 字段，由 Tauri v2 自动继承 `src-tauri/Cargo.toml` |
| `frontend/package.json` / `frontend/package-lock.json` | `npm version <version> --no-git-tag-version --allow-same-version --prefix frontend` |
| `npm/astrcode/package.json` | 主包 `version` 及所有平台 `optionalDependencies` 版本 |

`CHANGELOG.md` 与 GitHub Release Notes 统一由根目录 [`cliff.toml`](../cliff.toml) 驱动的 `git-cliff` 生成，覆盖 `feat`、`fix`、`perf`、`refactor`、breaking changes 及其他未分类提交。

## 4. 工具链与锁定构建策略

- **构建/测试/发布工具链**：根目录 `rust-toolchain.toml` 固定在已验证的 **stable** 版本（当前 `1.100.1`），所有 CI 构建、测试、Clippy 以及 `release.yml` 的 CLI / 桌面端正式产物均使用该 stable 工具链，并统一启用 `--locked`（含 `frontend/scripts/prepare-sidecar.mjs --release`）。
- **格式化工具链**：`rustfmt.toml` 使用了若干 nightly 格式化选项，因此仅在 `ci.yml` 的 `Rust fmt` job 中单独指定 `RUSTUP_TOOLCHAIN: nightly-2026-07-27`（本地格式化可执行 `cargo +nightly-2026-07-27 fmt --all`）。
- **MSRV 与 Resolver**：根 `Cargo.toml` 启用 `resolver = "3"`（MSRV-aware）并声明 `rust-version = "1.89"`，全部 28 个 workspace 成员均通过 `rust-version.workspace = true` 显式继承，由 CI `msrv` job 验证（PR 跑 `ubuntu-latest`，推 `main` 与手动触发跑 Linux/macOS/Windows 三端）。

## 5. npm 与桌面端分发

`scripts/prepare-npm-packages.sh` 从 CI 构建产物生成 6 个 CLI 平台包（桌面端 `release.yml` 构建 4 个安装包目标：Linux `x86_64`、macOS `x86_64`/`aarch64`、Windows `x86_64`）：

- `@whatevertogo/astrcode-linux-x64`
- `@whatevertogo/astrcode-linux-arm64`
- `@whatevertogo/astrcode-darwin-x64`
- `@whatevertogo/astrcode-darwin-arm64`
- `@whatevertogo/astrcode-win32-x64`
- `@whatevertogo/astrcode-win32-arm64`

主包 `@whatevertogo/astrcode` 通过 `optionalDependencies` 选择对应平台包。主包和平台包许可证统一为 `AGPL-3.0-only`。安装命令：

```bash
npm install -g @whatevertogo/astrcode@<version>
```

## 6. 发版前本地自检

```bash
cargo +nightly-2026-07-27 fmt --all -- --check
python3 scripts/check-deps.py
python3 -m unittest discover -s scripts/tests
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings
cargo test --workspace --locked --all-features
bash -n scripts/bump-release-version.sh scripts/prepare-npm-packages.sh
bash scripts/bump-release-version.sh --check "$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')"
```
