# 项目审计报告：orphan-pack-monitor（2026-12-03）

## 一、现状描述

- 代码规模：20 个 Rust 文件、约 1.63 万行；24 个 Markdown 文件、约 4 千行。
  最大文件为 `gui/src/main.rs`（约 3,450 行）、`crates/core/src/inventory.rs`
  （约 1,600 行）、`etw-capture/src/main.rs`（约 1,480 行）。
- 结构：core 负责清单、信号、判定、存储；CLI 负责命令输出；GUI 是独立
  workspace，内嵌采集端；`etw-capture` 是另一个独立 workspace，负责 ETW 与
  4688 采集。依赖方向清楚，core 不依赖 GUI。
- 质量水平：测试 179 个（core 138 / CLI 3 / GUI 27 / etw-capture 11），
  三个 workspace 的 fmt/clippy 已清零；CI 在 Windows 上跑测试、clippy、
  etw-capture release 构建，并在 PR 阶段定位 fxc 后真编 GUI release。
  文档密度高，规划、实施记录、README、AGENTS 四套文档并存。
- 最近改造：覆盖账本、import 精确归属、全量包与依赖图、进程角色、ETW v2
  身份字段、4688 身份补齐、身份进入 JSON v2/`why`/GUI、事件落库迁移、GUI 四档
  视图筛选、GUI release CI。真实审计 369 个包，release 复跑约 5 秒，可删候选 0；
  `usage_events` 约 5 千行（采集端运行中持续增长）。

## 二、七维排查结论

1. **文档一致性**：已修。README 构建章节补了 GUI 的 fxc 前置；
   `etw-capture/DESIGN.md` 补了 v2 身份字段和 4688 边界；AGENTS 测试基线已改为
   179。`coverage.rs`、`role.rs` 仍只有代码注释和 AGENTS 摘要，没有独立设计说明。
2. **文档缺漏**：构建/采集文档已补；`coverage.rs`、`role.rs` 的设计说明仍缺，
   对应问题 6 的剩余部分。
3. **架构优化点**：core 与 GUI/采集端的依赖方向清楚，但三个大文件职责过载，
   测试和并行开发受限。对应问题 4。
4. **代码写法**：4688 身份字段已补齐；根 Cargo.toml 的 `authors` 已删除；
   `process_user_sid` 的权限失败负路径仍只靠代码分支，没有测试。对应问题 1、8。
5. **测试覆盖率**：179 个测试覆盖 core 判定、store、GUI 视图层和采集端解析；
   JSON v2 完整快照、身份边界和 GUI 身份传递已补，缺口只剩 GUI 事件循环与
   ETW 回调级集成。对应问题 5。
6. **测试严谨性**：`compact_events` 多身份合并、旧库六列迁移、4688 的
   `SubjectUserSid`/`ProcessId` fixture 已有回归测试；`process_user_sid` 只测了
   本进程可读，没有测“权限不足返回 None”的负路径；ETW 字段名靠真实采样确认，
   没有 schema fixture 测试。对应问题 1、5。
7. **工程规范**：CI 的 PR 作业现在会构建 GUI release，tag 发布作业也补了 fxc；
   `dist/` 已忽略；`authors` 警告已清。对应问题 2、7。

## 三、问题清单

### 问题 1（高，已修复）4688 路径没有 session/user，解释器事件无法按用户归属

- 位置：`etw-capture/src/main.rs` 的 `Sec4688`、`parse_4688_xml`、4688 轮询写入段。
- 原问题：legacy ETW Process 事件已补 `SessionId`，并按 PID 查令牌补
  `UserSID`；但 4688 路径仍调用 `append_at`，只写 binary/parent/cmd，不写
  session/user。python/node 的命令行主要靠 4688 补，正好是 import 归因最关心的
  进程。
- 严重程度：高。
- 影响范围：多用户或多会话机器上，解释器使用证据只能回到“某个 python 跑过”，
  无法回答“哪个用户/会话跑的”；按用户清理或审计时结论不完整。
- 修复：`Sec4688` 增加 `ppid`、`user_sid`；`parse_hex_pid` 按 16 进制解析
  `NewProcessId`/创建者 `ProcessId`；`parse_4688_xml` 读 `SubjectUserSid`；
  新增 `process_session_id(pid)` 按 PID 查会话；4688 写入改 `append_at_v2`，
  写 `pid/ppid/image/session_id/user_sid`，`parent_image` 留空。进程已退出时
  session 留空，不编造。新采集会话已真实写入 8 条 python 4688 事件，带
  pid/ppid/image/user_sid；详见 `doc/IMPLEMENTATION-2026-12-03-usage-graph.md` 第十节。

### 问题 2（高，已修复）PR CI 不构建 GUI release，release-only 问题会漏到打 tag

- 位置：`.github/workflows/ci.yml` 的 `test` 作业；`gui/build.rs`；
  `README.md` 构建章节。
- 原问题：test 作业只跑 GUI 的 fmt/test/clippy，不跑 `cargo build --release`；
  GUI release 依赖先构建 `etw-capture/target/release/orphan-audit-etw-capture.exe`
  作为内嵌输入，构建顺序和 `fxc.exe` 环境都没有在 PR 门禁里验证。真正构建 GUI
  release 只在 tag 的 `release-artifacts` 作业发生。
- 严重程度：高。
- 影响范围：GUI 子系统切换、内嵌采集端缺失、fxc/SDK 缺失这类只在 release
  暴露的问题，PR 全绿也可能打不出包；本机已经实际遇到过 fxc 缺失。
- 修复：test 作业在 etw-capture release 后增加 `Locate fxc (Windows SDK)`，
  再真编 `gui --release`；tag 的 `release-artifacts` 作业同样补 fxc 步骤；
  README 写清 Windows SDK / NuGet 提取方式。首次 Actions 实跑暴露 GUI 单测
  先于采集端构建而失败，已把 etw release 构建和 fxc 定位移到 GUI 步骤之前，
  第二次运行 `test` 作业成功（Actions run 47051905723）；unix-check 后来暴露
  CLI 无条件引用 Windows-only `hooks` 模块，已按 `cfg(windows)` 修复，Linux
  check/clippy 通过（run 47127421619）。

### 问题 3（中，已修复）session/user 只落库，没有被判定、报告或 GUI 消费

- 位置：`crates/core/src/lib.rs` 的 `to_json_v2`；`crates/cli/src/main.rs` 的
  `why` 输出；`gui/src/view.rs` 的 `Row`/证据面板。
- 原问题：`UsageEvent` 和 `usage_events` 已有 `session_id/user_sid`，但审计
  结论、JSON v2、`why` 和 GUI 都没有展示或使用这两个字段。当前只能直接查
  SQLite 才能看到身份。
- 严重程度：中。
- 影响范围：阶段 6 的“身份真正用起来”只完成了采集与存储；产品层仍回答不了
  “谁用的”。后续做按用户统计、多用户冲突提示时会缺接口。
- 修复：`VerdictResult` 增加可选的 `identity`（`sessions` 升序去重、
  `user_sids` 字典序去重），只从窗口内非噪声的 ETW/import 事件收集；没有就留
  `None`，不推断。JSON v2 的 `results[*].identity`、CLI `why` 的 `identity :`
  行、GUI 证据面板的“使用身份”卡都消费同一字段。真实数据 `astral-sh.uv`
  显示会话 1，`ruff` 显示会话 1 + 用户 SID。

### 问题 4（中，已修复）三个大文件承担过多职责，测试和并行开发都受限

- 位置：`gui/src/main.rs`（约 3,450 行）、`crates/core/src/inventory.rs`
  （约 1,600 行）、`etw-capture/src/main.rs`（约 1,480 行）。
- 问题描述：GUI 主文件同时放应用状态、审计调度、卸载流程、托盘、面板和大量
  渲染函数；采集端主文件同时放安装/卸载、ETW 回调、4688 轮询、诊断和 XML
  解析；inventory 同时放 pip/npm/cargo/winget 等多管理器采集。
- 严重程度：中。
- 影响范围：单文件改动容易冲突；纯逻辑难以脱离 UI/ETW 环境做单测；新接手的
  Agent 需要通读很长文件才能定位。
- 已拆分（无行为变化的提取）：
  - `crates/core/src/inventory.rs` → 父模块保留命令执行、采集器表和排序，
    子模块为 `inventory/{cargo,npm,pip,winget}.rs`；测试随实现进子模块。
  - `etw-capture/src/main.rs` → `diagnostics.rs`（诊断/轮转）、`poll4688.rs`
    （4688 启用、轮询、XML 解析）、`deep.rs`（深度模式与包名归因）；
    `main.rs` 保留 ETW 回调、采集循环、install/uninstall/status/probe。
  - `gui/src/main.rs`（3,585 行）→ `app_state.rs`（应用状态与行为，551 行）、
    `render.rs`（根视图，175 行）、`panels.rs`（右栏证据/对比/钩子面板，883 行）；
    `main.rs` 降到 1,981 行，保留帮助文本、工具栏、表格和事件循环。

### 问题 5（中，已修复）JSON v2 没有快照测试，schema 漂移不会被发现

- 位置：`crates/core/src/lib.rs` 的 `to_json_v2` 与
  `json_v2_candidate_requires_unused_observable_and_removable`；
  `crates/cli/src/main.rs` 的 `--json-v2` 分支。
- 原问题：现有测试只验证“可删候选”的布尔条件，没有固定一份完整 JSON
  断言 `schema/results/coverage/removal/warnings` 的键和形状；CLI 也没有
  `--json-v2` 的输出测试。
- 严重程度：中。
- 影响范围：下游消费者依赖 schema 2 时，字段改名或缺失可能直到集成阶段才暴露。
- 修复：新增 `json_v2_snapshot_keeps_schema_identity_and_removal_shape`，用固定
  `AuditReport` 断言 schema=2、`results[0].identity`、`removal` 完整对象、
  coverage 的通道状态/窗口时间、warnings。另加 `identity_collects_only_real_usage_events_inside_window`
  和 GUI `row_carries_identity_for_evidence_panel`，覆盖身份收集边界与视图传递。

### 问题 6（中，构建部分已修复）构建与设计文档有缺口，读文档的人会得到过期信息

- 位置：`README.md` 的“构建与运行”；`etw-capture/DESIGN.md` 的字段与部署段；
  `AGENTS.md` 的构建前置说明。
- 原问题：README 没有写 GUI release 需要 `fxc.exe`（只有 AGENTS 提到）；
  `etw-capture/DESIGN.md` 讲了父进程缓存和 install 退役，但没有 v2 的
  `pid/ppid/image/parent_image/session_id/user_sid` 字段说明，也没写
  “legacy 事件不带 UserSID、按 PID 查令牌”的兜底。
- 严重程度：中。
- 影响范围：新环境按 README 构建 GUI 会在 fxc 处失败；读 DESIGN 的人不知道
  v2 字段契约和 SID 的来源。
- 修复：README 补 fxc/Windows SDK/NuGet 说明；DESIGN 新增“v2 身份字段”一节，
  写清 legacy 与 4688 两条来源、空值边界；AGENTS 测试基线与 4688 身份同步。
  **剩余**：`coverage.rs`、`role.rs` 仍没有独立设计说明，列为 P2 文档项。

### 问题 7（低，已修复）`dist/` 未忽略，36MB 二进制有误提交风险

- 位置：仓库根 `.gitignore`、`dist/`。
- 原问题：`dist/orphan-audit-gui.exe`（约 32MB）和
  `dist/orphan-audit.exe`（约 4.6MB）处于未跟踪状态，`.gitignore` 没有
  `dist/`。当前没有被提交，但一次 `git add -A` 就会把大二进制带进历史。
- 严重程度：低。
- 影响范围：仓库体积、克隆速度、后续二进制冲突。
- 修复：`.gitignore` 增加 `dist/`，`git status` 不再出现该目录；发布包走
  GitHub Release 附件或本地 `dist/`，不进源码历史。

### 问题 8（低，已修复）根 Cargo.toml 的 `authors` 字段每次构建都告警

- 位置：`Cargo.toml` 的 `[workspace.package]`。
- 原问题：`authors` 没有被任何成员包使用，`cargo check/clippy` 每次都输出
  `unused field authors in workspace.package`。不影响功能，但会稀释真正的警告。
- 严重程度：低。
- 影响范围：构建日志噪音；CI 日志可读性。
- 修复：删除该字段，`cargo check` 告警消失。

## 四、改进建议

### 建议 1：补齐 4688 的 session/user（已实施）

- 状态：已落地，见问题 1 的“修复”和 `doc/IMPLEMENTATION-2026-12-03-usage-graph.md` 第十节。
- 具体做法：给 `Sec4688` 增加 `user_sid: Option<String>`，在
  `parse_4688_xml` 里解析 `SubjectUserSid`；为 `EtwAppender` 增加
  `append_at_v2`（或在 4688 写入处复用 `append_now_v2` 的字段组装），把
  session/user 写进 JSONL。4688 没有稳定 SessionId 时留空，不硬造；如果进程
  仍在，可用 `process_user_sid(pid)` 兜底。
- 修改涉及的文件：`etw-capture/src/main.rs`（`Sec4688`、`parse_4688_xml`、
  4688 写入段、测试模块）。
- 验证方式：用带 `SubjectUserSid` 的 4688 XML fixture 断言字段；真实运行
  `audit` 后查 `usage_events`，确认 `source='etw'` 且 binary 为 python/node 的
  行有 user_sid。

### 建议 2：把 GUI release 构建加进 PR CI（已实施）

- 状态：已落地，CI 待 GitHub Actions 首跑；见问题 2 的“修复”。
- 具体做法：在 `.github/workflows/ci.yml` 的 `test` 作业里，先执行
  `cargo build --release --manifest-path etw-capture/Cargo.toml`，再执行
  `cargo build --release --manifest-path gui/Cargo.toml`；如果 windows-latest
  不自带 fxc，增加一步安装/定位 Windows SDK 或把 fxc 作为构建前置写入文档。
  也可以在 job 里显式设置 `OA_CAPTURE_SOURCE`，避免依赖上一步的输出路径。
- 修改涉及的文件：`.github/workflows/ci.yml`、`gui/build.rs`（如需要更明确的
  错误提示）、`README.md`。
- 验证方式：开一个 PR 触发 CI，确认 GUI release 步骤真实执行并产出 exe；
  在没有 fxc 的干净 Windows 环境复现一次失败提示。

### 建议 3：让身份字段进入报告和 GUI（已实施）

- 状态：已落地，见问题 3 的“修复”。
- 具体做法：JSON v2 的每个 result 增加可选 `identity.sessions`（会话 ID 列表）
  和 `identity.user_sids`（SID 列表）；CLI `why` 打印同样的摘要；GUI 证据面板
  增加“使用身份”卡，不在主表堆列。只展示 SID 和会话号，不反查用户名。
- 修改涉及的文件：`crates/core/src/model.rs`（`UsageIdentity`）、
  `crates/core/src/verdict.rs`（窗口内收集）、`crates/cli/src/main.rs`（`why`）、
  `gui/src/view.rs`、`gui/src/main.rs`（证据面板）。
- 验证方式：固定事件断言只收窗口内、非噪声的身份；真实数据 `why astral-sh.uv`
  显示 `sessions=[1]`，`why ruff` 显示会话 1 + 用户 SID；GUI 实机截图确认。

### 建议 4：拆大文件，先做无行为变化的提取（已实施）

- 状态：`inventory`、`etw-capture`、`gui` 均已拆并推送；GUI 主文件从 3,585 行
  降到 1,981 行，测试基线仍为 179。
- 具体做法：按现有模块边界拆，不重写逻辑：
  - `gui/src/main.rs` → `gui/src/app_state.rs`（应用状态与审计/卸载/钩子流程）、
    `gui/src/render.rs`（根视图）、`gui/src/panels.rs`（右栏面板）；原建议里的
    `audit_flow` 合在 `app_state.rs`，没有单独建目录；
  - `etw-capture/src/main.rs` → `diagnostics.rs`、`poll4688.rs`、`deep.rs`
    （原建议里的 install/process_etw 仍留在 `main.rs`，因为二者与 ETW 会话
    生命周期强耦合，单独抽出会跨模块传大量回调状态）；
  - `crates/core/src/inventory.rs` → `inventory/{pip,npm,cargo,winget}.rs`。
- 修改涉及的文件：上述新文件与对应 `mod` 声明；`gui/src/main.rs`、
  `etw-capture/src/main.rs`、`crates/core/src/inventory.rs`。
- 验证方式：拆分前后 `cargo test` 数量与结果一致；`cargo clippy -D warnings`
  通过；真实审计结果 diff 为 0 个 verdict 变化。

### 建议 5：补 JSON v2 快照测试（已实施）

- 状态：已落地，见问题 5 的“修复”。
- 具体做法：用固定输入构造 `AuditReport`，序列化 `to_json_v2`，用
  `serde_json::json!` 断言 schema、identity、removal、coverage、warnings；
  另加判定层身份边界测试与 GUI 视图传递测试。
- 修改涉及的文件：`crates/core/src/lib.rs`、`crates/core/src/verdict.rs`、
  `gui/src/view.rs`。
- 验证方式：`cargo test` 通过；改 JSON 键名、identity 收集条件或 Row 字段映射
  时对应测试会失败。

### 建议 6：补齐构建与设计文档（构建部分已实施）

- 状态：README、DESIGN、AGENTS 已同步；`coverage.rs`/`role.rs` 的独立说明待补。
- 具体做法：README 构建章节增加“GUI release 需要 fxc.exe（Windows SDK
  或 NuGet 提取），并把路径放进 PATH”；`etw-capture/DESIGN.md` 增加 v2
  字段表、session/user 来源、legacy 无 UserSID 的令牌兜底、4688 的缺口；
  AGENTS 只保留索引，不重复细节。
- 修改涉及的文件：`README.md`、`etw-capture/DESIGN.md`、`AGENTS.md`。
- 验证方式：在干净环境按 README 执行到 GUI release 成功；文档中的字段与
  `crates/core/src/model.rs`、`etw-capture/src/main.rs` 逐项对照一致。

### 建议 7：忽略 dist 并清理构建产物策略（已实施）

- 状态：`.gitignore` 已加 `dist/`。
- 具体做法：`.gitignore` 增加 `dist/`；如果确实要把发布包纳入仓库，改用
  GitHub Release 附件或 `docs/releases/` 并明确版本命名，不要留未跟踪的
  36MB 目录。
- 修改涉及的文件：`.gitignore`、`README.md`（发布说明）。
- 验证方式：`git status --short` 不再出现 `?? dist/`；从干净 clone 执行
  release 构建仍能产出包。

### 建议 8：清掉根 Cargo.toml 的无用 authors（已实施）

- 状态：字段已删除，`cargo check` 告警消失。
- 具体做法：删除 `[workspace.package]` 的 `authors`，或让成员包真正继承；
  删除后跑一次全 workspace check，确认告警消失。
- 修改涉及的文件：`Cargo.toml`。
- 验证方式：`cargo check --workspace` 不再出现
  `unused field authors`。

## 五、优先级与并行性

| 优先级 | 建议 | 状态 | 并行性 | affected_files（写作用域） |
|---|---|---|---|---|
| P0 | 1. 4688 session/user | 已修复 | 已完成 | `etw-capture/src/main.rs`、`crates/core/src/etw.rs` |
| P0 | 2. GUI release CI | 已修复，Actions 实跑通过 | 已完成 | `.github/workflows/ci.yml`、`README.md` |
| P1 | 3. 身份进入报告/GUI | 已修复 | 已完成 | `crates/core/src/model.rs`、`verdict.rs`、`crates/cli/src/main.rs`、`gui/src/view.rs`、`gui/src/main.rs` |
| P1 | 4. 拆大文件 | 已修复：inventory/etw-capture/gui 均已拆 | 已完成 | `gui/src/main.rs`、`gui/src/app_state.rs`、`gui/src/render.rs`、`gui/src/panels.rs`、`etw-capture/src/main.rs`、`crates/core/src/inventory.rs` 及新文件 |
| P1 | 5. JSON v2 快照 | 已修复 | 已完成（identity/removal/coverage 快照） | `crates/core/src/lib.rs`、`crates/core/src/verdict.rs`、`gui/src/view.rs` |
| P2 | 6. 构建/设计文档 | 构建部分已修复；coverage/role 说明待补 | 可并行 | `README.md`、`etw-capture/DESIGN.md`、`AGENTS.md`、`crates/core/src/coverage.rs`、`role.rs` |
| P2 | 7. 忽略 dist | 已修复 | 已完成 | `.gitignore` |
| P2 | 8. 清 authors | 已修复 | 已完成 | `Cargo.toml` |

并行门禁说明：P0 的建议 1 与建议 2 文件集不相交，已同时完成；建议 3、4、5 都触碰
`crates/core/src/lib.rs` 或 `gui/src/main.rs`，不能并行，按 3 → 5 → 4 串行；
建议 6 的剩余部分只改 `coverage.rs`/`role.rs` 的说明文档，可与 3 并行。

## 六、本轮已修复（不计入待办）

- `compact_events` 的合并 key 原先只有 `(binary, source, parent, 日期)`，
  同一天同一程序被两个用户/会话跑过会合并成一行，只留第一个 SID。现已把
  `session_id`、`user_sid` 加入 key，并增加 `compact_events_keeps_distinct_sessions_and_sids`
  回归测试。
- `usage_events` 从 6 列迁移到 12 列的路径原先只有真实库手工验证；现增加
  `legacy_usage_events_table_gets_v2_columns`，用临时旧库断言六列补齐、写入
  v2 字段后读回不丢。
- 4688 解释器事件补 `pid/ppid/image/session_id/user_sid`，`SubjectUserSid`
  优先、session 按 PID 查，进程已退出留空；fixture 断言 `ppid`/`user_sid`，
  新增本进程 session 读取测试（etw-capture 10→11）。
- PR CI 与 tag 发布作业都定位 Windows SDK 的 x64 `fxc.exe` 并真编 GUI release；
  README 补 fxc 前置；`.gitignore` 加 `dist/`；根 `Cargo.toml` 删无用 `authors`。
- 测试总数 176→179；三 workspace fmt/clippy 清零，release 三产物构建通过。
- 继续拆大文件：`inventory` 拆成 `cargo/npm/pip/winget` 四个子模块，
  `etw-capture` 拆出 `diagnostics/poll4688/deep`，`gui` 拆出
  `app_state/render/panels`；只移动代码和测试，不改判定逻辑。
- GUI 拆分后 `cargo test --workspace` 仍为 179 个，`Clippy (gui)` 与
  `Build (gui, release)` 在 Actions 实跑通过（run 47121533155）。

## 七、审计结论

项目已经具备可核对的使用证据链：覆盖账本、import 归属、依赖图、角色过滤、
ETW v2 身份、4688 身份和落库迁移都在代码里闭环，179 个测试和三 workspace 门禁
是可信的。两个 P0 已完成：4688 的身份字段不再缺，GUI release 也进了 PR CI。
下一步最值得做的是给 `coverage.rs` / `role.rs` 补独立设计说明；GUI 主文件已拆到
1,981 行，表格与帮助文本若继续增长可再按同样方式提取。
身份字段已进入 JSON v2、`why` 和 GUI 证据面板，JSON v2 也有完整形状断言；
“谁用的”不再只存在于数据库和采集端日志里。CI 的 Windows 作业已实跑通过，
unix-check 也已转绿（仍保留 `continue-on-error` 观察，连续绿后转正）。
