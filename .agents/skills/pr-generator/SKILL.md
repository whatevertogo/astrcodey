---
name: pr-generator
description: "generate well-structured Pull Requests following project templates and best practices. TRIGGER when: user asks to \"create PR\", \"open PR\", \"submit PR\", \"create pull request\", \"open a pull request\", \"make a PR\", or similar requests about creating pull requests."
---

# PR Generator

Generate and submit Pull Requests that are clear, complete, and follow project conventions using GitHub CLI (`gh`) or GitHub MCP.

## Workflow

### Step 1: Check for Project Template

First, check if the project has a PR template:

1. Look for `.github/PULL_REQUEST_TEMPLATE.md`
2. Also check for `.github/PULL_REQUEST_TEMPLATE/` directory (multiple templates)
3. If a template exists, use it as the base structure

### Step 2: Gather PR Information

Before drafting the PR, collect the following information safely:

1. **Current branch & head SHA**:
   - `git branch --show-current`
   - Record `HEAD` SHA via `git rev-parse HEAD` so you can verify the branch has not moved before creating the PR.
2. **Target branch**: Usually `main` or `master` (e.g., check `git symbolic-ref --short refs/remotes/origin/HEAD` or `git remote show origin`).
   - Validate `<target>` as a safe Git ref (`git rev-parse --verify --quiet -- "<target>"`) before using it in subsequent commands, and always pass it as a quoted argument (or via an argument-array API rather than unquoted shell interpolation).
3. **Commits in this PR**: `git log --oneline -- "<target>..HEAD"`
4. **Changed files**: `git diff --name-status -- "<target>...HEAD"`
5. **Change statistics**: `git diff --stat -- "<target>...HEAD"`
6. **Actual diff contents**: Inspect real patch hunks with `git diff -- "<target>...HEAD"` (or per-file `git diff -- "<target>...HEAD" -- "<file>"`, focusing on key `@@` hunks for large diffs) so implementation details are grounded in real code rather than inferred from filenames alone.
7. **Related issues**: Check commit messages for issue references (e.g., `fixes #123`, `closes #456`)

### Step 3: Draft PR Content

If a project template exists, follow its structure. Otherwise, use the default template below. Always include changed-file counts and a per-file summary table.

### Step 4: Create or Submit the PR (When Requested)

When the user asks to create, open, or submit a PR (rather than only previewing a draft):

1. **Re-verify branch head**: Run `git rev-parse HEAD` and confirm it still matches the SHA captured in Step 2. If new commits landed in between, refresh Step 2 and update the draft before opening the PR.
2. **Ensure branch is pushed**: Push the current feature branch to the remote if needed (`git push -u origin "<branch>"`).
3. **Create the PR**: Submit via `gh pr create --base "<target>" --head "<branch>" --title "<title>" --body-file "<body-file>"` (prefer `--body-file` to avoid shell-quoting issues) or the GitHub MCP tool, then return the created PR URL and status.
4. Only return draft text without opening a PR when the user explicitly asks for a draft/preview or when remote/auth is unavailable.

## Default PR Template

When no project template exists, use this structure:

````markdown
## 一、PR 概述
<!-- 一句话说明这个 PR 做了什么、解决了什么问题 -->

---

## 二、背景 / 动机
<!-- 为什么要改？原先有什么痛点/缺陷/需求？ -->

- **问题现象**：
- **影响范围**：
- **复现方式**（可选）：

---

## 三、改动内容
<!-- 本次具体改了哪些东西 -->

- <!-- 改动点1 -->
- <!-- 改动点2 -->

**改动类型（可多选）：**
- [ ] 新功能
- [ ] 缺陷修复
- [ ] 重构/整理
- [ ] 性能优化
- [ ] 文档更新
- [ ] 测试补充
- [ ] 依赖/配置变更

**文件变更统计：**
- 新增文件：X 个
- 修改文件：Y 个
- 删除文件：Z 个

**详细变更：**
| 文件 | 变更类型 | 说明 |
|------|---------|------|
| <!-- path/to/file --> | 新增 / 修改 / 删除 | <!-- 简述变更内容 --> |

---

## 四、实现说明
<!-- 讲清楚"怎么做的"，方便 reviewer 快速理解关键逻辑。若改动涉及架构/流程/状态变化，可按需附 mermaid 图（见下方 Diagrams 章节） -->

- **核心思路**：
- **关键设计/权衡**：
- **主要涉及文件/模块**：
  - <!-- file1 -->
  - <!-- file2 -->

---

## 五、行为变化（对外影响）
<!-- 从使用者角度，本次改动会带来哪些可见变化 -->

- **之前是**：
- **现在是**：
- **兼容性影响**（如有）：

---

## 六、测试与验证
<!-- 你是怎么确认它没问题的 -->

**自测结果：**
- [ ] 已本地验证通过
- [ ] 已跑单测
- [ ] 已跑集成测试/端到端测试（如有）

**测试命令 / 步骤：**
```bash
# 例：cargo test -p <crate>
# 例：pytest -q
```

---

## 七、Checklist

- [ ] 代码风格符合项目规范
- [ ] 已添加必要的注释
- [ ] 已更新相关文档
- [ ] 已添加/更新测试用例
- [ ] 无 Breaking Changes（或已明确说明）
- [ ] 已关联相关 Issue
````

## Content Generation Guidelines

### PR Title

Generate a clear, concise title following these patterns:

1. If project uses conventional commits:
   - `feat(scope): add new feature`
   - `fix(scope): resolve bug description`
   - `refactor(scope): what was refactored`
   - `docs: update documentation`
   - `test: add tests for X`

2. Otherwise, use a descriptive sentence:
   - "Add user authentication with JWT"
   - "Fix memory leak in data processing"

### Changed Files Section

Always include a clear summary of changed files:

```markdown
**文件变更统计：**
- 新增文件：X 个
- 修改文件：Y 个
- 删除文件：Z 个

**详细变更：**
| 文件 | 变更类型 | 说明 |
|------|---------|------|
| src/auth.py | 修改 | 添加 JWT 验证逻辑 |
| tests/test_auth.py | 新增 | 认证相关测试用例 |
```

### Auto-fill What You Can

Automatically fill in information from git:

1. **Commits**: Extract from `git log`
2. **Changed files & patches**: Extract from `git diff`
3. **Related issues**: Parse from commit messages
4. **Change type**: Infer from commit prefixes or file changes

### Ask for Missing Information

If you cannot determine certain information from the code, ask the user:

1. Background/motivation (why this change was needed)
2. Testing performed
3. Breaking changes (if any)
4. Any additional context for reviewers

## Diagrams (Mermaid, 按需自主选择)

A diagram earns its place only when it conveys the change faster than prose.
**你自主判断、逐个 PR 决定** —— 既不强制每篇都画，也不一刀切禁止。唯一目标是让 reviewer 更快看懂，而不是装饰。

### 画图判定（满足任一条即值得画）
- 涉及跨组件 / 跨服务交互，或引入新的数据/控制流
- 架构或模块边界发生变化（before/after 结构不同）
- 存在非平凡的状态机、生命周期或多分支决策逻辑
- 一张图能替代数段绕口的文字描述

### 不画的情况（满足任一条就不画）
- 单文件、局部改动，因果一目了然
- 无行为变化、无结构迁移的纯重构
- 改动从文件列表就能直接看懂
- 画出来只是重复文字、不增加信息

### 按改动形状选对图型
| 改动形状 | 推荐图型 |
|---|---|
| 跨服务/跨组件的时序交互 | `sequenceDiagram` |
| 决策分支、处理流水线、流程步骤 | `flowchart` |
| 模块/包结构、类型关系 | `classDiagram` |
| 生命周期、模式、状态流转 | `stateDiagram-v2` |
| 分阶段发布的甘特时间线 | `gantt` |

### 画图质量规范
- 用 GitHub 可渲染的 Mermaid，放在 `mermaid` 代码块里。
- 控制规模：节点建议 ≤ 8–10 个；过大就拆分或聚焦关键路径。
- 节点/连线用领域命名，不要贴裸标识符。
- 当改动的价值是「结构变化」时，给 **before → after** 两张图最直观。
- 画了图，正文要引用它（如「见下方流程图」），别让它成为孤岛。
- 绝不为对称性而编造关系 —— 只画 diff 真实引入的内容。

## Best Practices

1. **Be specific**: Don't use vague descriptions like "fixed bug" or "updated code"
2. **Provide context**: Explain WHY, not just WHAT
3. **Link issues**: Always reference related issues
4. **Small PRs**: If the PR is large, suggest splitting it
5. **Self-review**: Before finalizing, re-read the PR as if you were a reviewer

## Example Output

For a PR that adds JWT authentication:

````markdown
## 一、PR 概述
添加基于 JWT 的用户认证功能，解决当前系统无身份验证的问题。

---

## 二、背景 / 动机
- **问题现象**：当前 API 接口无身份验证，任何人都可以调用
- **影响范围**：所有 API 端点
- **复现方式**：直接调用任意 API 即可返回数据

---

## 三、改动内容
- 新增 JWT token 生成与验证模块
- 添加登录接口返回 token
- 为需要认证的接口添加 token 验证中间件
- 添加认证相关测试用例

**改动类型：**
- [x] 新功能
- [ ] 缺陷修复
- [ ] 重构/整理
- [ ] 性能优化
- [ ] 文档更新
- [x] 测试补充
- [ ] 依赖/配置变更

**文件变更统计：**
- 新增文件：1 个
- 修改文件：3 个
- 删除文件：0 个

**详细变更：**
| 文件 | 变更类型 | 说明 |
|------|---------|------|
| `src/auth/jwt_handler.py` | 修改 | 实现 JWT 签发与校验 |
| `src/middleware/auth.py` | 修改 | 添加认证拦截中间件 |
| `src/routes/auth.py` | 修改 | 新增登录返回 token 接口 |
| `tests/test_auth.py` | 新增 | 添加认证单元测试 |

---

## 四、实现说明
- **核心思路**：使用 PyJWT 库生成和验证 token，通过中间件拦截需要认证的请求
- **关键设计/权衡**：
  - token 有效期设为 24 小时，可配置
  - 使用 HS256 算法，后续可升级为 RS256
- **主要涉及文件/模块**：
  - `src/auth/jwt_handler.py` - JWT 核心逻辑
  - `src/middleware/auth.py` - 认证中间件
  - `src/routes/auth.py` - 登录接口
  - `tests/test_auth.py` - 测试用例
- **认证流程示意**（改动引入了新的跨组件交互，值得用图说明）：
```mermaid
sequenceDiagram
    participant C as Client
    participant A as Auth API
    participant M as Auth Middleware
    C->>A: POST /login (credentials)
    A-->>C: JWT (HS256, 24h)
    C->>M: GET /protected (Bearer JWT)
    M->>M: verify signature & expiry
    M-->>C: 200 protected data
```

---

## 五、行为变化（对外影响）
- **之前是**：所有 API 无需认证即可访问
- **现在是**：需要提供有效 JWT token 才能访问受保护接口
- **兼容性影响**：现有调用方需要先获取 token，为 Breaking Change

---

## 六、测试与验证
**自测结果：**
- [x] 已本地验证通过
- [x] 已跑单测
- [ ] 已跑集成测试/端到端测试

**测试命令：**
```bash
pytest tests/test_auth.py -v
```

---

## 七、Checklist
- [x] 代码风格符合项目规范
- [x] 已添加必要的注释
- [x] 已更新相关文档
- [x] 已添加/更新测试用例
- [ ] 无 Breaking Changes（或已明确说明）
- [ ] 已关联相关 Issue
````
