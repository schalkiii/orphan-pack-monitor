# 使用图改造实施记录（2026-12-03）

对应规划：`doc/PLAN-2026-12-03-usage-graph.md`。
目标不是再加一路信号，而是把“装了什么、谁在用、看了多久、删了会影响谁”拆开。

## 结论

本机 30 天窗口的实测结果：

| 项目 | 改造前 | 改造后 |
|---|---|---|
| 审计结果 | 34 个（有入口的包） | **369 个**（pip 358 / npm 5 / cargo 4 / uv 1 / winget 1） |
| 隐藏依赖 | 56 个被过滤 | **0 个隐藏**；283 个标“被依赖” |
| import 命中 | 4,996 条 | **31,897 条**；`fitz → PyMuPDF` 18 次，`pywin32` 3,842 次 |
| usage_events 行数 | 约 29 万 | **约 5,200**（按二进制/来源/父进程/日期压缩） |
| DB 大小 | 102.2 MB | **1.45 MB** |
| 审计耗时 | 147–159 秒 | **11.2 秒**（debug 构建，已编译后单跑） |
| 清理候选 | 0（依赖被隐藏，结论不可信） | **0**（227 个 unused 全部覆盖不足，标“无法判断”） |

结论：诊断能力从“34 个命令行包的粗略五档”变成“369 个真实包的身份 + 依赖关系 +
覆盖说明”；性能提升一个数量级，但规划里的 5 秒目标没有达到，原因见第五节。

## 一、覆盖账本（阶段 0）

新增 `crates/core/src/coverage.rs`：

- 解析 `capture.log` 的 `capture session started` / `capture session stopped` /
  `heartbeat`，得到 ETW 实际覆盖区间；
- 解析 import 钩子安装时间与日志存在性，得到 import 覆盖；
- `CoverageStatus`：`Sufficient` / `Partial` / `Unobserved` / `NotApplicable`；
- 阈值：窗口覆盖 ≥80%，最大连续空洞 ≤3 天；
- 历史与 atime 只展示，不参与“缺席即没用”的判断。

判定层新增 `usage_unverifiable`：覆盖不足的 `unused` 保留档位，但报告单列
`UNVERIFIED`，GUI 显示“无法判断”，`actions` 不生成卸载命令、不进候选。

本机实测警告：

```
执行观测覆盖 1.64/30.00 天（5%）；执行观测只覆盖 5%，最大空洞 20.6 天
（需要 ≥80% 且 ≤3 天）— 覆盖不足的 unused 会标成“无法判断”，不进入清理候选
```

这不是判定变严，而是采集器从 2026-11-26 13:11 后停了 7 天；覆盖账本拒绝把
“没看见”当成“没用”。

## 二、import 精确归属（阶段 1）

### 钩子侧

- `crates/core/assets/oa_import_hook.py`
  - 事件字段：`{kind:"py", module, origin, interp, prefix, ts}`；
  - 用 `PathFinder.find_spec(top, None)` 取模块真实 `origin`，不再递归 `meta_path`；
  - 跳过标准库；排除标准库根下的 `site-packages` / `dist-packages`；
  - 补 `<prefix>\DLLs` 下的 C 扩展（`_socket.pyd` 等）噪声过滤；
  - `_record` 的目录创建改为 `OA_IMPORT_LOG` 所在目录，支持重定向。
- `crates/core/assets/oa_node_hook.cjs`
  - 事件字段：`{kind:"js", module, resolved, exe, ts}`；
  - `registerHooks.resolve` 先调用 `nextResolve` 再记录；
  - `Module._load` 按解析路径归包，`seen` 去重。

### 消费侧

新增 `imports::ModuleIndex`：

- pip/uv/pipx：按 `site-packages` 根分组一次扫描，读 `*.dist-info/METADATA` 的
  `Name`、`top_level.txt`、`RECORD`；`by_origin` 存完整路径，`by_module` 存顶层名；
- npm/cargo：用 `install_path` 前缀 + 包名/bin 建路径归属；
- `resolve(module, origin)`：先精确 `by_origin`，再按路径最长前缀；origin 明确落在
  site-packages/node_modules 却没命中时返回 `None`（不跨环境猜），旧日志没有
  origin 才退回 `by_module`；
- `read_import_events_since_indexed` 只有归因成功的模块才生成使用事件。

修复了两个实测 bug：

1. 旧 `_is_stdlib` 用 `startswith(<prefix>\Lib)`，把 `Lib\site-packages` 也当标准库，
   导致 `aiofiles` 这类包**从不落盘**；
2. 标准库 C 扩展在 `<prefix>\DLLs`，旧代码把 `_socket.pyd` 等当第三方模块记录。

钩子已重新部署：6/6 Python 解释器、2/2 uv 工具 venv、Node `NODE_OPTIONS`。
`hooks install` 输出与 `hooks status` 一致。

## 三、进程角色与 ETW v2 字段（阶段 2，部分）

新增 `crates/core/src/role.rs`：

- `ProcessRole::{Human, Service, Agent, Build, Scanner, Installer, Unknown}`；
- 按父进程名归类：shell/explorer 为 Human；services/svchost/MoviePilot 等为 Service；
  Trae/Doubao/Codex/Cursor 等为 Agent；cargo/rustc/msbuild 等为 Build；
  MsMpEng/360/QQPCMgr 等为 Scanner；msiexec/winget 及 `pip/npm install` 为 Installer；
- 扫描器与安装器 `is_noise()`，其事件在 verdict 前直接丢弃，不计 hit、不进证据；
- 其它非 Human 父进程的 indirect 证据格式为 `“父进程 (角色)”`，例如
  `executed 12x via OneDragon-Launcher.exe (未知)`。

新增 `is_self_tool_event`：二进制名或父进程名含 `orphan-audit` / `orphan_audit` /
`collect_timing` 的事件在判定前剔除。本机实测剔除 **6,260** 条自测事件；
`astral-sh.uv` 不再因 `orphan-audit-fixed.exe` 的 102 次执行判 active。

已补 ETW schema v2 的前四个字段：`pid`、`ppid`、`image`、`parent_image`（完整路径
尽量取，legacy 通道只有 basename 时保留 basename）；旧 v1 日志缺字段按 None 兼容。
角色分类优先用 `parent_image`，比只看父进程名更稳。仍未做：用户 SID、session、
进程 End/duration——这些要等换到带 `ProcessId`/`UserSID`/`SessionId` 字段的 provider
或补进程句柄查询；“同名父进程不同用户/会话”目前仍分不开。

## 四、全量包与依赖图（阶段 3）

### 全量 pip 发行包

`inventory::pip_packages_for` 的探测脚本改成输出全部 `distributions()`，包括没有
`console_scripts` 的纯库；不再在采集层过滤 `is_dependency`。纯库仍可见，但
`Package.binaries` 为空，GUI 标“库”，`actions::uninstall_command` 返回 `None`。

### 正反向边

`Package` 新增：

```rust
pub requires: Vec<String>;    // 它依赖谁
pub required_by: Vec<String>; // 谁依赖它
```

- pip：解析 `Requires-Dist`，剔除 extra 依赖与环境 marker，截断版本约束，按
  PEP 503 归一化；先保留正向边，再按本环境已安装包反推反向边；`requires` 排序去重。
- npm：读 `package.json` 的 `dependencies` / `optionalDependencies` /
  `peerDependencies`，只连接本机全局清单里真实存在的包。
- cargo：`.crates2.json` 没有依赖元数据，暂不生成边。

`is_dependency = !required_by.is_empty()`；依赖包、纯库、覆盖不足的包都不进清理候选。

本机实测：

- `typing_extensions` 被 39 个包依赖，`numpy` 36，`packaging` 16，`pillow` 14，
  `requests` 12，`PyYAML` 9，`tqdm` 9，`urllib3` 9；
- `torch` 没有使用证据，但 `required_by = easyocr, openai-whisper,
  sentence-transformers, torchvision`——不会被当成孤立可删包。

### 持久化

`store.rs` 的 packages 表新增 `requires` / `required_by` 两列，默认 `'[]'`；
`migrate_dependency_columns` 幂等补列；`replace_inventory` 写 12 列；`packages()`
读回 JSON。旧库自动迁移。

### 界面与 CLI

- GUI：`Row` 增加 `is_dependency` / `required_by` / `is_library`；包名旁标“被依赖”
  或“库”；证据面板显示“被依赖：names 等 N 个”。
- CLI 报告：unused/integration 行追加 `required by N pkg(s)` 与
  `library (not removable)`。
- 新增子命令：
  - `orphan-audit coverage`：四通道覆盖区间与原因；
  - `orphan-audit deps <包名>`：正向/反向依赖、安装路径、是否纯库；
  - `orphan-audit why <包名>`：判定、覆盖说明、依赖关系、逐条证据。

未做：`identity.rs` 的完整 `PackageId / Artifact / CommandBinding / ModuleBinding`
结构、PATH 赢家与 `shadowed` 标注。当前同名多环境包按 `install_path` 分别记录，
GUI 用“环境”列区分，但没有计算“PATH 上实际赢的是哪一个”。

## 五、存储与性能（阶段 4）

### 判定

`evaluate_all` 先按 `basename(binary).to_ascii_lowercase()` 分桶事件，单包只取相关桶，
不再 369 × 29 万全扫；verdict 从 95s/83s 降到 **0.10–0.18s**。

### 命令行归因

`attribute_cmdline` 只处理 `SignalSource::Etw`，且只处理解释器/外壳/cargo 类 binary
（python/node/cmd/powershell/pwsh/bash/cargo*），跳过 msedge 等长命令行；不再对
29 万 import 事件做路径扫描。cmdline 阶段从 6.6–7s 降到 **1.2–2.7s**。

### 事件压缩与 VACUUM

`compact_events` 按 `(binary 小写, source, parent, 日期)` 合并计数、保留最大时间；
落盘前压缩。数据库 freelist ≥30% 时 `vacuum_if_bloated`。DB 102.2MB → **1.45MB**，
usage_events 29 万 → **约 5,200** 行。

### atime 去重探测

已有 ETW/import 强证据的包不再探 atime。多环境 369 包时 atime 阶段从
**12.8s → 0.45s**；atime 本来就是最弱信号，强证据已足够。

### 本机阶段耗时（debug，已编译后单跑）

```
inventory            1.78s
history + shims      0.53s
etw-read             0.78s
module-index         1.60s
cmdline-attribution  2.66s
atime                0.45s
discounts            0.99s
verdict              0.19s
store                0.72s
detected-envs        1.06s
总                   11.2s
```

规划目标 <5s 未达到。剩余大头是 Windows 安全代理下的文件元数据访问、子进程探测
（6 个 Python 环境的 pip 探测）和命令行归因；继续压需要缓存环境探测结果或改采集
协议，属于下一轮，不在本轮硬凑。

## 六、验证

```
cargo test --workspace                          136 + 3 通过
cd gui && cargo test                            26 通过
cd etw-capture && cargo test                    11 通过
cargo clippy --workspace --all-targets -- -D warnings   通过
cd gui && cargo clippy --all-targets -- -D warnings     通过
cd etw-capture && cargo clippy --all-targets -- -D warnings 通过
cargo fmt（三个 workspace）                     通过
```

合计 **176 个测试**；第二轮另加 5 个（v2 落库往返、旧库六列迁移、压缩保留多会话身份、
GUI 四档筛选、采集端进程 SID 读取），第三轮另加 1 个 4688 身份 fixture 断言与本进程
session 读取测试（etw-capture 10→11）。上一轮新增覆盖：

- coverage 8 个；role 3 个；ModuleIndex 3 个；npm 反向边 1 个；
  compact 1 个；依赖持久化 1 个；actions 1 个；GUI 依赖标注 1 个；
  ETW v2 字段 1 个；采集端镜像路径归一 1 个；JSON v2 可删资格 1 个。

真实审计（2026-12-03 10:35，debug）：

- `--since 30d --json-v2`：schema 2，369 results，removal 369——227 条
  `usage unverifiable`、109 条 `dependency`、23 条 `library`、10 条
  `not unused`，可删候选 0；耗时约 18.9s（含 cargo run 启动）。
- `coverage`：process partial 1.64d（5%）、import partial 9.07d、
  history partial 27.40d、file-touch partial 2.38d；采集端已恢复，覆盖会随常驻增长。
- `deps torch`、`why pymupdf` 实跑通过；`hooks install` 6/6 Python + 2/2 工具 venv。
- GUI 实测：369 行默认只显示根包，依赖/库隐藏；“依赖/库”按钮和
  “PATH 遮住”标记在界面可见；`etw-capture.exe` 以 `etw-capture` 进程名常驻。

## 七、未完成项与风险

1. **ETW schema v2 已补全核心字段**：`pid/ppid/image/parent_image/session_id/user_sid`
   已落盘；legacy Process 事件解析 `SessionId`/`UserSID`，4688 路径也用
   `SubjectUserSid`、`ProcessIdToSessionId` 补齐（见第十节）。4688 的 session 按 PID
   查，进程已退出时为空；`parent_image` 仍为空。进程 End/duration 未做。
2. **JSON schema v2 已实施但没有快照测试**：`audit --json-v2` 输出
   `{schema,results,coverage,removal,warnings}`，旧 `--json` 数组保留；下游消费者
   尚未确认。
3. **PATH shadowed 只做了展示层**：同名包按 PATH 目录序号标“PATH 遮住”，但没有
   完整 `PackageId / Artifact / CommandBinding / ModuleBinding` 身份表。
4. **GUI 视图筛选**：第二轮已从单一“依赖/库”开关升级为“全部 / 根包 / 可删 /
   未知”四档，默认根包；只改可见集，不改判定与勾选语义。
5. **规划阶段 2 的 trial 会话与删除两个折扣规则没有做**：`discount_probe_bursts` 与
   `discount_swept_atimes` 仍保留作为兜底；角色过滤只挡住了扫描器/安装器，没有把
   “同一会话多个 --help”归成 trial。实测 136 条探测爆发仍被折扣剔除，没有造成误判，
   所以本轮不冒险删规则。
6. **阶段 5 可选补盲未做**：Sysmon/BAM/Prefetch/项目静态 import 都没有接入。
7. **npm 依赖边只覆盖全局清单内真实存在的包**；嵌套在包内 `node_modules` 的依赖
   不单独成为节点。cargo 没有依赖元数据。

## 八、下一步（按收益排序）

1. 让采集端常驻，把执行覆盖从 5% 拉到 ≥80%——这是当前 227 个“无法判断”的根因，
   比继续改判定更值钱。
2. 让身份字段进入报告和 GUI：JSON v2 的 `used_by`/`sessions`、CLI `why`、GUI 证据
   面板的“用户/会话”行；空值显示“未知”，不要归到当前用户。
3. GUI 四档视图已上线（根包 / 可删 / 未知 / 全部）；依赖/库折叠已完成。
4. `--json-v2` 快照测试；确认下游消费者。
5. trial 会话与两个折扣规则的取舍；阶段 5 Sysmon/BAM/Prefetch。

## 九、第二轮：v2 身份落库与视图筛选（2026-12-03 下午）

### 改动

- `crates/core/src/model.rs`：`UsageEvent` 增加 `session_id: Option<u32>`、
  `user_sid: Option<String>`；旧日志缺字段按 `None`。
- `crates/core/src/etw.rs`：JSONL 读写同步扩展；`append_now_v2` 从 7 参数
  扩到 9 参数；`etw_v2_fields_roundtrip` 断言 session/user 不丢。
- `etw-capture/src/main.rs`：legacy Process 事件解析 `SessionId`（兼容
  `SessionID`）和 `UserSID`（兼容 `UserSid`）；4688 路径暂不补。
- `crates/core/src/store.rs`：`usage_events` 新增六列 `pid/ppid/image/
  parent_image/session_id/user_sid`，启动时幂等 `ALTER TABLE`；写入和读取
  都保留；`compact_events` 的合并 key 加入 `session_id/user_sid`，避免把
  同一天不同用户/会话的同一程序合并成一行、只留第一个身份。此前 v2 字段
  落库即丢的缺口一并补上。
- `gui/src/view.rs`：新增 `RowFilter`（全部/根包/可删/未知）与 `ViewCounts`；
  可删 = 未用 + 可观测 + 有卸载命令，未知 = `usage_unverifiable`。
- `gui/src/main.rs`：工具条改成四档分段控件，按钮带当前行数；默认根包；
  切档清空勾选与确认态，只重建视图不重跑审计。
- 测试：新增 `usage_event_v2_fields_survive_store_roundtrip` 和
  `view_filter_counts_and_matching`。

### 验证

- `cargo test -p orphan-audit-core`：136 passed。
- `cargo test`（gui）：26 passed。
- `cargo test`（etw-capture）：11 passed，含本进程令牌 SID/session 读取测试与旧库迁移测试。
- `cargo check`（core / workspace / etw-capture / gui）与三 workspace
  `clippy -D warnings`：通过。
- ETW 真实采样：新版采集端拉起后，`events.jsonl` 出现
  `"session_id":1,"user_sid":"S-1-5-21-…-1002"`；服务进程（postgres）只有
  `session_id:0`，令牌查不到 SID 时留空，不编造。
- 真实审计：`--since 30d --json-v2` 首轮 12.75s（GUI 审计并发、磁盘冷），
  复跑 3.12s；369 results，候选 0。
- 落库：`usage_events` 5499 行，其中 `pid/image` 217 行、`session_id` 126 行、
  `user_sid` 54 行；旧库 6 列迁移后第一次审计即完成。
- GUI：1196×799 实机截图，工具条显示「全部 369 / 根包 34 / 可删 0 / 未知 227」，
  默认根包；截图见 `doc/gui-v2-2026-12-03.png`，前后对比见
  `doc/gui-filter-compare-v2.png`。

### 风险

- legacy Process 事件本身只给 `SessionId`，不给 `UserSID`；用户 SID 由回调里
  `OpenProcess` + `OpenProcessToken` 读取。对其他用户/高完整性进程可能权限不足，
  此时保留 `None`，不阻塞判定。
- `usage_events` 新增列后，旧 DB 首次打开会做 6 次 `ALTER TABLE`；表只有
  约 5 千行，实测瞬时完成。

## 十、第三轮：4688 身份与 GUI release CI（2026-12-03 下午）

### 改动

- `crates/core/src/etw.rs`：新增 `EtwAppender::append_at_v2(...)`，显式接收事件时间
  和 10 个字段；`append_now_v2` 改为调用它，旧 `append_at` 保留给 v1 调用方。
- `etw-capture/src/main.rs`：
  - `Sec4688` 增加 `ppid`、`user_sid`；
  - `parse_hex_pid` 按 16 进制解析 `NewProcessId` 和创建者 `ProcessId`；
  - `parse_4688_xml` 读 `SubjectUserSid`、`ParentProcessName`；
  - 新增 `process_session_id(pid)`（`ProcessIdToSessionId`），进程已退出返回 `None`；
  - 4688 写入从 `append_at` 改为 `append_at_v2`，写 `pid/ppid/image/session_id/
    user_sid`，`parent_image` 留空；
  - 测试 fixture 补 `SubjectUserSid`/`ProcessId`，断言 `ppid`、`user_sid`；新增
    本进程 session 可读测试。
- `etw-capture/Cargo.toml`：增加 `Win32_System_RemoteDesktop` 特性。
- `.github/workflows/ci.yml`：`test` 作业在 etw-capture release 后定位 Windows SDK
  的 x64 `fxc.exe` 写入 `GITHUB_PATH`，再真编 `gui --release`；tag 的
  `release-artifacts` 作业同样补 fxc 步骤。
- `README.md`：构建章节写清 fxc 前置与 NuGet 提取方式。
- `.gitignore`：加 `dist/`；`Cargo.toml` 删除未使用的 `authors`，构建告警清零。

### 验证

- 三个 workspace 测试：core 136 + cli 3 + gui 26 + etw-capture 11 = **176 全过**；
- 三 workspace `cargo fmt`、`clippy --all-targets -D warnings` 通过；
- release 构建通过：CLI 4,598,784 字节、采集端 4,349,440 字节、GUI 32,162,304 字节；
  新 GUI 于 14:29 启动，内嵌采集端新会话开始，`capture.log` 可见
  `capture session started (pid 75552)` 和首条事件；
- 真实 4688 端到端：新采集会话在 06:29:15–16 写入 8 条 python 解释器事件，
  带 `pid/ppid/完整 image/user_sid`，`session_id` 为空（进程已退出，按设计留空），
  `parent` 是 GUI 的完整路径，证明 4688 的 `SubjectUserSid` + `ProcessId` 解析、
  会话查询和 `append_at_v2` 写入都在真实链路上生效；
- 14:33 复跑 `audit --since 30d --json-v2`：4.80s，schema 2，369 results，
  warnings 6，候选 0；`usage_events` 5571 行，其中 289 行带 pid/image、
  197 行带 session_id、89 行带 user_sid（比第二轮增长，采集端在新会话里继续写）；
- CI YAML 用 PyYAML 解析通过；首次 push 的 GitHub Actions 实跑暴露了顺序问题：
  `Test (gui)` 先于 `Build (etw-capture, release)`，而 `gui/build.rs` 要嵌入采集端
  release，导致 GUI 单测在 build.rs 处失败。已把 etw release clippy/build 和 fxc
  定位移到 GUI 全部步骤之前，第二次运行 `test` 作业成功（包含 `Locate fxc` 与
  `Build (gui, release)`）；unix advisory 作业仍按预期失败（`continue-on-error`，
  libsqlite3-sys 的 C 交叉工具链问题）。

### 风险与边界

- 4688 的 `session_id` 只能在事件到达时按 PID 查；解释器短命退出时为空。`user_sid`
  优先用 `SubjectUserSid`（发起创建的用户），服务/计划任务创建时可能显示为服务账户，
  不是最终使用者的交互账户。
- `parent_image` 在 4688 路径没有来源，保持空；消费端角色分类会退回 `parent` 短名。
- 真实 4688 事件已经出现，但 `session_id` 因进程退出为空是这条链路的常态；
  需要会话归属时应依赖同 PID 的内核事件或让进程活到查询时刻。没有为了验证
  去改生产采集流程。
- CI 的 fxc 定位已随 GitHub Actions 实跑通过；如果 runner 镜像未来换 SDK
  布局，`Program Files (x86)\Windows Kits\10\bin` 外还需要补候选根。unix advisory
  仍失败，不阻塞合并，连续绿后再去掉 `continue-on-error`。

## 十一、第四轮：身份进入 JSON v2、why 与 GUI（2026-12-03 傍晚）

### 改动

- `crates/core/src/model.rs`：新增 `UsageIdentity { sessions, user_sids }`，
  `VerdictResult` 增加可选的 `identity`。两个列表都去重排序；`identity` 为
  `None` 时序列化省略，旧快照没有该字段也能反序列化。
- `crates/core/src/verdict.rs`：`evaluate` 在窗口判断之后、噪声过滤之后收集
  身份。ETW 的扫描器/安装器事件、窗口外事件、没有 `session_id/user_sid` 的事件
  都不进集合；import 事件同窗口规则。没有真实字段就留空，不按父进程或 PID 猜。
- `crates/core/src/lib.rs`：`to_json_v2` 的 `results[*]` 自动带 `identity`；
  新增 JSON v2 形状快照测试。测试固定 schema=2、identity、removal 完整对象、
  coverage 通道状态与窗口时间、warnings。
- `crates/cli/src/main.rs`：`why` 增加 `identity : sessions=[...] | users=[...]`；
  没记到打印 `identity : not recorded`，不省略这一行，避免读者误以为工具没实现。
- `gui/src/view.rs`：`Row` 携带 `Option<UsageIdentity>`；`build_rows` 直接克隆。
- `gui/src/main.rs`：证据面板在安装路径/反向依赖之后、证据卡之前渲染
  “使用身份”卡。只显示会话号和 SID，不反查用户名；`None` 不渲染空卡。
- `README.md`：JSON v2 与 `why` 的说明补 identity。

### 验证

- core 138 + CLI 3 + GUI 27 + etw-capture 11 = **179 测试全过**；三 workspace
  `fmt`、`clippy --all-targets -D warnings` 通过。
- release 重建：CLI 4,598,784 字节、采集端 4,349,440 字节、GUI 32,189,440 字节；
  新 GUI 于 16:26 启动，内嵌采集端 PID 124308 持续心跳。
- 真实数据：`uv --version`、`ruff --version` 触发 ETW 后，
  `why astral-sh.uv` 输出 `identity : sessions=[1]`；
  `why ruff` 输出 `sessions=[1]` 和
  `users=[S-1-5-21-2337042423-4220840457-2195088455-1002]`。
- GUI 实机：选中 `astral-sh.uv`，证据面板显示“使用身份 / 会话：1”卡，
  同时出现 ETW “执行 1 次”证据。对比图
  `doc/gui-identity-compare-2026-12-03.png`。

### 风险与边界

- 身份只覆盖 `UsageEvent` 已有的字段。4688 短命解释器仍可能没有 `session_id`；
  这时身份卡只显示 SID，或完全不出现，不拿父进程名补。
- `identity` 是“窗口内真实使用事件带到的身份”，不是“这个包只被这些人用过”。
  多用户机器上仅凭 ETW 采样不能证明其他用户没使用，判定仍受覆盖账本约束。
- GUI 的身份卡只在选中包时出现，不增加主表列；这是有意的信息分层。

