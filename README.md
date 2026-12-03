# orphan-audit

Windows 上的孤儿包审计器：找出你装了却长期不用的全局包，并给出可反驳的证据。
主路线 B（最近调用追踪），辅助路线 A（项目依赖静态审计接口预留）。

## 与竞品的差异

| 维度 | shelfware / dusty / dronagiri | UniGetUI / DevTool Manager | **orphan-audit** |
|---|---|---|---|
| 平台 | macOS / Linux | Windows（但无使用追踪） | **Windows 原生** |
| 核心信号 | shell 历史 + atime | 无 | **ETW 事件日志消费 + import 钩子 + 4688 命令行 + 历史 + atime + 配置 + alias** |
| 归因能力 | 只知道"跑过" | — | **事件日志就绪时知道谁跑的（父进程）、跑几次** |
| 删除方式 | 生成脚本 / 交互 | 直接卸载 | **脚本审阅或两步确认勾选卸载，绝无静默删除** |

## 架构

```
crates/core/    核心引擎（无 GUI 依赖）
  model.rs       数据模型：Package / UsageEvent / Verdict / Evidence
  inventory.rs   采集 cargo / npm（多 prefix）/ pip（多 python 环境）/ uv / pipx
                 全局包、winget 便携包与 bin 映射；依赖图正反向边
  coverage.rs    观测覆盖账本（ETW 会话 / import 钩子实际看了多久）
  role.rs        进程角色（人工 / 服务 / 代理 / 构建 / 扫描器 / 安装器）
  signals.rs     PSReadLine/bash/Atuin 历史解析、alias、shell 配置、atime
  imports.rs     import 事件解析、模块到发行包的精确归属（按解释器环境）
  verdict.rs     五档判定引擎（active/indirect/rare/integration/unused）
  store.rs       SQLite 持久化 + 月度快照（漂移对比）
  actions.rs     卸载脚本与报告生成
  etw.rs         ETW 事件日志消费（JSONL 读取 + 追加写入，与采集端共用契约）
crates/cli/     CLI
gui/            GPUI 桌面界面（独立 workspace，避免拖累 CLI 编译）
etw-capture/    ETW 采集端（独立 workspace；GUI 内嵌并持有生命周期，前台/诊断子命令保留）
spikes/         技术验证（GPUI Windows 编译 spike）
```

## 判定规则（顺序即正确性）

1. `active` — 交互命中 ≥ 自适应阈值（历史每千条计 1，钳制 3..50）
2. `indirect` — 近期执行过（含 ETW/atime 归因），即使不是用户敲的
3. `rare` — 历史出现过，但 `--since` 窗口内无执行
4. `integration` — 没跑过，但被 shell 配置引用
5. `unused` — 审计窗口内所有信号全静默，**唯一进入清理候选**

每个判定附带 evidence，可在 GUI 证据面板逐条反驳。ETW 事件带会话/用户 SID 时，
结果还会带 `identity`（会话号 + SID 列表）；没记到就省略，不拿别的字段猜。
`why` 会打印同一份身份摘要，GUI 证据面板在历史/执行证据上方显示“使用身份”卡。

两条安全增强（不改变档位，只影响清理候选与证据链）：

- **新装观察期**：安装时间在 `--since` 窗口内的包不进入清理候选——装了还没来得及用
  很正常，不足一个月的静默不构成弃用证据。CLI 脚本与 GUI 预览都会跳过并留痕。
- **长期未用证据**：连续 ≥3 个月快照均判 unused 的包，证据链追加「连续 N 个月快照均判
  unused」——长期没人用比单月恰好没跑更接近可删（月度快照机制的内部名是 drift）。
- **atime 扫盘折扣**：安全软件定期扫盘会把一批包的文件访问时间聚在同一日——「同日
  ≥5 个命令的 atime」或「同一分钟 ≥4 个命令的 atime」（扫盘是秒级连碰，真实使用
  不会一分钟用 4 个全局 CLI）且无其他信号的，被识别为扫盘，相关 atime 证据剔除并
  打警告，不会把真 unused 包误判成近期使用。atime 本就是最弱的执行信号（无法归因
  谁触发），真实使用总有 ETW / import / 历史证据兜底。
- **探测爆发折扣**：agent / 安全工具批量「冒烟测试」CLI 时（实测：某 agent 用
  timeout 在 6 秒内逐个启动 9 个命令），每个命令恰好 1 次的执行会被记成使用证据。
  同一非交互父进程在一分钟内拉起 ≥5 个不同命令、且这些命令无其他证据的，整簇剔除
  并打警告；重复使用（如某工具被 agent 每天 78 次调用）不受影响。
- **命令行归因边界**：ETW/4688 捕获的命令行按「包安装路径」归因时要求路径落在目录
  边界上（`node_modules\lodash` 不会误吃 `node_modules\lodash-cli` 的执行）；pip 包
  的 site-packages 是全部包共享的根，路径归因对 pip 不适用（由 `python -m 模块`
  映射承担）。

### 判定字段语义

- **Typed Nx**：在 shell 历史中用户亲手敲过的次数（交互信号）。
- **Last run / never**：距最近一次**执行类证据**（ETW / import 钩子 / 文件访问时间）的天数；
  无执行证据时显示 `never`。注意"Typed 25x · Last run never"是正常状态，不是数据错误：
  纯文本 shell 历史（PSReadLine 等）没有逐条时间戳，历史命中计入 Typed 但不更新 Last run
  （无时间戳历史按文件创建/修改时间与行位**线性插值**出每行的估计使用时间，观察窗口
  过滤可用；有真实时间戳的来源（ETW / import 钩子 / Atuin）仍优先）。

## import 钩子与 4688（准确性增强）

- **import 钩子**（`orphan-audit hooks install`，无需管理员）：为机器上每个 python
  解释器部署 `.pth` 观察钩子、为 node 写用户级 `NODE_OPTIONS --require` 钩子——进程
  加载顶层包时追加 import 事件（`orphan-audit/imports/events.jsonl`），审计时映射回
  发行包名作为执行类证据。覆盖 IDE / agent 直接 `node x.js`、`python -c` 这类终端历史
  看不到的使用。钩子运行在一切业务进程内部：吞掉一切异常、零依赖、每进程每包只记
  一次；`hooks status` / `hooks uninstall` 对称管理。uv/pipx 工具自带的 venv
  （`uv tools` / `pipx`）也一并直播 .pth（`UV_TOOL_DIR` / `PIPX_HOME` 重定向生效），
  status 显示 `tool venvs hooked` 计数。装完后**重开终端**生效。
  日志被安全软件整文件隔离时（钩子在装而日志只剩 `.IPGSD` 影子）审计会显式警告
  「import evidence unavailable」——证据降级不静默；`OA_IMPORT_LOG` 环境变量可把
  日志整体重定向到不受管控的目录（读写两侧共用同一变量）。
- **钩子可随时开关，但不是零污染**：
  - 开关：GUI「钩子」面板或 `hooks install` / `hooks uninstall`；`hooks purge` 在卸载之外
    再删 `%APPDATA%\orphan-audit\hooks` 与 `imports\events.jsonl`，回到「没装过」。
  - 回滚范围：`.pth` 与 `NODE_OPTIONS` 里的 `--require` 会成对删除，第三方 `--require`
    保留；**已经运行的 Python/node 进程不会反向卸载**，重开进程/终端才生效。
  - 污染面（本机实测装/卸/清一轮）：6 个 Python 解释器 + 2 个 uv 工具 venv 各写一个
    `oa_import_hook.pth`；HKCU `NODE_OPTIONS` 多一段 `--require`；钩子文件 2 个、import
    日志 1 个。Python 侧只是在 `sys.meta_path` 插一个恒返回 `None` 的只读 finder，
    每个新顶层模块追加一次日志；Node 侧会 patch `Module._load` 并在每次 require 多做
    一次 resolve + 同步 append，**所有新 node 进程都会加载**，是污染和性能代价最大的
    一部分。异常全部吞掉，但不能保证与所有 loader/安全软件零冲突。
  - 建议：需要 import 证据时再装，Audit 完 `hooks uninstall`；不想留痕就 `hooks purge`。
    日常常驻采集不需要钩子也能跑（pip 库无钩子覆盖时标「无法判断」，不会误进清理候选）。
- **4688 命令行**（采集端每次启动幂等启用，需管理员）：Windows「进程创建」审计 +
  命令行包含开启后，采集端轮询 Security 日志把 node/python 进程的完整命令行并入
  事件日志，命令行经安装路径 / `python -m 模块` 归因到包。注册表标志
  `ProcessCreationIncludeCmdLine_Enabled` 可能被安全软件/域策略回写删除——采集端
  每 10 分钟自动核对两个注册表位置并重写，无需人工盯守。
- **深度模式（opt-in spike）**：`etw-capture.exe deep` 前台短时运行，把 site-packages /
  node_modules 下的文件打开事件归因成包写入 import 日志。CPU 代价可感知、噪音大，
  只作技术验证。

## 观测覆盖：先证明“看过”，再说“没用”

判定 `unused` 的前提不是“窗口内没有事件”，而是“窗口内确实有人在看”。新增的覆盖
账本把这件事显式化：

- **执行覆盖**：解析 `capture.log` 的 `capture session started/stopped` 与 `heartbeat`，
  算 ETW 实际覆盖的天数、占窗口比例、最大连续空洞。低于 80% 或空洞超过 3 天即视为
  覆盖不足。
- **import 覆盖**：钩子安装时间 + import 日志是否存在，决定“库没被 import”能不能当证据。
- **历史 / 文件访问**：只能证明“发生过”，永远不能证明“没发生”，只展示、不参与缺席判断。

覆盖不足时，`unused` 仍保留档位，但标 `usage_unverifiable`（界面显示“无法判断”），
**不进入清理候选**。报告会打印具体原因，例如：

```
执行观测只覆盖 5%，最大空洞 20.6 天（需要 ≥80% 且 ≤3 天）
```

`orphan-audit coverage` 单独打印四个通道的覆盖区间；`why <包名>` 会带上同一份说明。
覆盖不足不是代码 bug，而是采集器没跑够——先让 GUI/采集端常驻，再看可删结论。

## 全量包、依赖图与“被依赖”

以前清单里只保留“有命令行入口”的包，56 个纯库被隐藏，`torch`、`numpy`、`pymupdf`
这些真实存在的包在审计里“消失”。现在：

- pip 返回**全部发行包**（含无入口的纯库），并解析 `Requires-Dist`；
- npm 读每个全局包 `package.json` 的 `dependencies` / `optionalDependencies` /
  `peerDependencies`，只连接本机全局清单里真实存在的包；
- 每条包记录带 `requires`（它依赖谁）和 `required_by`（谁依赖它）；`is_dependency`
  不再等于“隐藏”，而是“被别的包依赖”；
- GUI 包名旁标“被依赖”或“库”，证据面板显示反向依赖名单；CLI 报告行追加
  `required by N pkg(s)` / `library (not removable)`。
- GUI 工具条提供四档视图：**全部 / 根包 / 可删 / 未知**，按钮上带当前行数；
  默认根包。可删 = 未用 + 证据可观测 + 能生成卸载命令；未知 = 覆盖不足或没有
  import 观测者。切档只改可见行，不重跑审计、不改判定。

安全边界不变：依赖包、纯库、`usage_unverifiable` 都不生成卸载命令，也不进清理
候选。`orphan-audit deps <包名>` 可以单独查正反向边。

## 命令行：coverage / deps / why

```bash
orphan-audit coverage          # 四个观测通道的覆盖区间和原因
orphan-audit deps numpy        # numpy 依赖谁、谁依赖 numpy（同名多环境分别列）
orphan-audit why pymupdf       # 判定、覆盖说明、依赖关系、逐条证据
```

## 构建与运行

需要 Rust 1.85+（实测 1.99.1）。

GUI release 额外需要 `fxc.exe`（Windows SDK 的 Direct3D Shader Compiler）在
PATH；没有 Windows SDK 时，可从 NuGet `microsoft.windows.sdk.cpp` 提取
`fxc.exe` 和 `d3dcompiler_47.dll` 放进同一目录。CI 会自动定位 SDK 里的 x64
版本，找不到就明确失败。

```bash
# CLI
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p orphan-audit -- audit           # 完整报告
cargo run -p orphan-audit -- status          # 统计摘要
cargo run -p orphan-audit -- clean           # 生成卸载脚本（只输出，不执行）
cargo run -p orphan-audit -- --json audit    # JSON 输出（旧版：results 数组）
cargo run -p orphan-audit -- --json-v2 audit # schema v2：results（含 identity）+ coverage + removal
cargo run -p orphan-audit -- drift           # 列出可用快照
cargo run -p orphan-audit -- coverage        # 四个观测通道覆盖区间
cargo run -p orphan-audit -- deps numpy      # 包的依赖与被依赖
cargo run -p orphan-audit -- why pymupdf     # 判定解释：身份 + 证据 + 覆盖 + 依赖
cargo run -p orphan-audit -- hooks install   # 部署 python/node import 钩子（重开终端生效）

# GUI（判定分布条仪表盘 + 管理器标签行 + 检测环境行 + 包表格 + 证据面板 + 勾选卸载；
# 支持分布条/图例点击按档位筛选/管理器标签按来源分类（可与档位叠加）/工具条四档
# 视图筛选（全部/根包/可删/未知，默认根包）/点击表头排序
# /查看判定证据/窗口档位切换/会话级忽略包；勾选卸载 = 行首勾选框 + 两步确认后直接
# 执行卸载命令并自动重审计核验；卸载残骸操作条 = 两步确认逐文件删除 + 重审计核验
# 清零；工具条「导出脚本」= clean 脚本写桌面（CLI clean 同源）；右栏面板可切
# 「长期对比」（月度快照增删，CLI drift 同源）与「钩子」（CLI hooks 同源，安装/
# 卸载/状态）；多环境时「环境」行列出全部 npm prefix 与
# python 解释器（悬停看完整路径），同名包跨多环境时行内标注归属、证据面板显示完整
# 安装路径；说明不设集中面板，「？」悬停就地融入各控件；exe 内嵌程序化生成图标）
cd gui && cargo run
```

## ETW 与降级

- 审计端**只消费** ETW 事件日志（数据目录 `orphan-audit/etw/events.jsonl`，v1 字段
  `binary` / `ts` / `parent` / `cmd`；v2 追加 `pid` / `ppid` / `image` / `parent_image` /
  `session_id` / `user_sid`，旧日志缺字段按 v1 兼容；legacy 事件没有 `UserSID` 时
  采集端按 PID 查进程令牌补齐），
  采集端是随仓库提供的 `etw-capture/` 独立 crate（设计见 `etw-capture/DESIGN.md`）。
- **一个 GUI 产物即完整部署**：`orphan-audit-gui.exe` 内嵌采集端（`include_bytes!`）。
  GUI 启动时以 `runas` 提权，把内嵌采集端释放到 `%APPDATA%\orphan-audit\etw\etw-capture.exe`
  并拉起；采集端 `--parent-pid` 绑定 GUI 生命周期，GUI 退出/崩溃后 2 秒内自行退出。
  不再注册登录计划任务。关闭窗口只是隐藏到托盘，托盘菜单有「显示主界面 / 暂停·恢复监控 / 退出」。
  首次启动默认开启 ETW、默认开启 atime；设置落 `%APPDATA%\orphan-audit\gui-settings.json`。
  单实例锁 `gui.lock`：重复启动只会把已有窗口叫到前台，不会出现两个采集端争抢同名 ETW 会话。
  **本机已删除旧任务 `orphan-audit-etw-capture`**；`etw-capture install` 已退役，只打印迁移提示。
  旧机器若残留计划任务，可用 `orphan-audit-etw-capture.exe uninstall`（需管理员）清掉。
  只装 GUI 时审计仍可运行；采集端未启动时报告标 `degraded`。
- **诊断入口仍在**：独立 `orphan-audit-etw-capture.exe` 保留 `status` / `probe` / `deep`（前台诊断），
  无参数前台运行仍可手动采集；release 为 GUI 子系统，终端里跑子命令的输出经 AttachConsole 可见，
  GUI 拉起的采集端不会把日志刷进启动它的终端。守护侧诊断（会话启停、轮转、4688 标志自愈）
  落 `%APPDATA%\orphan-audit\etw\capture.log`。
- **日志治理**：采集下日志超 64MB 自动轮转（`events.jsonl.1`，覆盖旧档）；
  审计端只读 `--since` 窗口内的事件（`read_etw_log_since`），窗口外事件不进判定。
- **atime 默认开**：GUI 默认 `atime_enabled=true`，采集端启动时以管理员执行
  `fsutil behavior set disablelastaccess 0`（幂等；失败只落 capture.log）。这会改变系统级
  最后访问时间策略；不需要时可在 `gui-settings.json` 把 `atime_enabled` 设为 `false`。
  本机已验证 `DisableLastAccess=0`。atime 仍是最弱执行信号，且有扫盘折扣，见下文。
- **4688 命令行审计**：采集端每次启动幂等开启「进程创建」成功审计 + 命令行标志（需管理员），
  失败只落 `capture.log`，不阻断采集。它是 node/python 命令行归因的依赖。
- **采集通道（2026-11-23 修正）**：使用 legacy 内核 Process provider（系统日志器 `KernelTrace`），
  不再使用 `Microsoft-Windows-Kernel-Process` 的 manifest provider + `UserTrace`。Win11 26H2
  build 26300 实测：manifest 通道 `EnableTraceEx2` 成功、`logman` 显示会话与 provider 都在、
  “缓冲区已写入”持续增长，但进程内 `process_from_handle` 一个事件都收不到
  （`etw-capture.exe probe` 实测 `trace events handled: 0`）；同一台机器换系统日志器后 8 秒收到
  682 条（opcode 1=进程创建）。代价：系统日志器全机唯一，与 WPR 等同时运行会冲突，
  `start` 失败会明确报错。`orphan-audit-etw-capture.exe probe` 可随时做 10 秒连通性自检。
- 报告中的 `ETW: available/unavailable` 反映运行环境（是否提权）与日志可读性；`audit` 本身不开启任何追踪，
  在采集器写入 `events.jsonl` 之前，ETW 信号集为空，判定只依赖 shell 历史 + atime。
- 无事件日志时报告明确标注 `degraded`，不会静默给出弱证据结论。
- NTFS atime 自 Win10 1803 默认为 System Managed（启用，60 分钟粒度）；GUI 现在默认把它设为
  `DisableLastAccess=0`（启用），若采集端无管理员权限则失败并跳过该信号、报告警告。
  atime 探测会剔除「安装期触碰」：二进制创建后 24h 内的访问视为安装动作本身，不算执行证据。

## 实测数据（2026-11-18，本机）

- 采集：28 个全局包（pip 24 / cargo 2 / uv 2），历史源 PSReadLine + bash 共 7020 条
- 判定：1 active / 11 indirect / 16 unused（A1 修复 + ETW 常驻前为 1/1/26：
  atime 信号恢复后 `cargo-update`、`httpx` 获得访问时间证据；常驻采集的 ETW 事件
  为 9 个包补上 `executed 1x via timeout.exe` 执行证据，全部从 unused 救出）
- 新装观察期实测：`cargo-binstall`（二进制创建时间在 30 天内）被标记，
  不进入清理候选
- 长期未用信号：当前库只有本月快照，连续月数不足 → 正确不触发（下月起生效）
- 交叉验证：`binstall`、`llvm-cov`、`headroom` 在历史中确实 0 次出现 → unused 判定正确；
  `numpy` 仅出现在 `pip install numpy` 安装命令中，解析器取首个命令词 `pip`，未把安装误算为使用 → 判定正确。
- npm atime 补盲（2026-11-19）：IDE（Trae CN）以 node 直接运行包内 `bin/tracker.js`
  调用 tokentracker-cli、完全不触碰 prefix 下的 .cmd/.ps1 shim——atime 探测现按包
  枚举 `bin/` 下的 .js/.mjs/.cjs 入口脚本（命令名与脚本名不同的 bin 映射也覆盖），
  此类「一直在用却被判 unused」的直调工具正确改判 indirect。
- 多环境检测（2026-11-19）：npm 枚举全部全局 prefix（默认 + nvm/fnm + 指纹扫描，
  实测捕获 QClaw 的独立 `%APPDATA%\QClaw\npm-global`，+3 个包）；python 枚举全部
  环境（`py -0p` + 安装根目录 + PATH，实测 4 处：Python313 / CodeBuddy py311 /
  uv 3.12 ×2）。检测到的环境在 CLI `audit` 输出与 GUI「环境」行列出（每枚悬停
  显示完整路径）；各环境自带的 pip/setuptools/wheel 引导设施不参与审计。
- 清理脚本 Windows 化（2026-11-19）：`clean` 生成 PowerShell 脚本（此前是 bash）。
  pip 卸载按包所在环境定位（venv/系统布局直接调解释器；用户级 site-packages 经
  `py -3.13` 版本标签）；npm 非 prefix 包显式 `--prefix`——多环境下不会卸错位置。
- ETW 采集端闭环：采集器运行期间执行 `cargo-binstall --help`，停止后 `audit` 即依据
  `events.jsonl` 的执行证据（executed 1x）将其从 unused 改判 indirect，父进程正确归因为 `bash.exe`。
- **旧形态历史记录（已退役）**：早期 `install` 曾注册计划任务并立即启动；任务默认
  「电池模式停止 + 72h 执行时限」导致首次部署意外停止，后来加了 PowerShell 加固。
  2026-11-23 起不再注册任务，采集端随 GUI 托盘进程启停，本机旧任务已删除。
- 本机复测（2026-11-23，Win11 26H2 build 26300，ETW 通道修正后）：33 个全局工具
  （cargo 4 / npm 5 / pip 22 / uv 1 / winget 1）——pip 侧 Python313 的 332 个 distributions
  中 49 个基础依赖被排除、22 个顶层 CLI 包因 import 不可观测标「待验」；手动执行
  `headroom` / `minidump-stackwalk` 后二者从 unused 改判 indirect；`pnpm`（36 次）/
  `astral-sh.uv`（11 次）为 active；`clean` 仅剩 4 个 npm 候选，均有 0 次执行证据。
- clippy `-D warnings` 与 `cargo fmt --check` 在三个 workspace 全部通过（etw-capture 另跑
  release 配置 clippy）；**147 个单元测试**通过（core 112 + cli 3 + gui 24 + etw-capture 8，
  2026-11-24 复核）。push / PR 由 CI 自动跑同一套门禁（`.github/workflows/ci.yml`）。
- **2026-11-24 优化复测**（同一份 ETW 日志、同一台机器）：
  - 旧/新 CLI 交错 3 轮中位数 **7.25s → 5.55s（-23%）**，静默单轮 6.14s → 3.56s；
    两种口径下均为 33 个包、0 verdict 差异。峰值工作集约 37–38MB，基本持平。
  - 单管理器前置选择：cargo **6.06s → 1.17s**、npm **7.58s → 1.46s**、
    pip **6.01s → 4.15s**（旧 CLI 的 `--manager` 只在结果层过滤，仍跑全部采集器）。
  - 体积：GUI **43.68MB → 31.80MB**、CLI **5.99MB → 4.38MB**、采集端
    **5.77MB → 4.15MB**（release `strip = "symbols"`；LTO 未启用）。
  - 采集端新增系统噪声过滤与 4688 轮询 15s；首批 60s 心跳 `written=152 filtered=139`
    （291 个具名进程事件过滤 139 个）。采集端私有内存 5.8MB → 3.8–5.1MB（随缓存增长）。
  - GUI release 改为 **GUI 子系统**（此前漏声明，启动时多一个黑色 console）；
    实测 PE `Subsystem=2`、无 `conhost.exe` 子进程。
  - 实现细节与阶段耗时见 `doc/OPTIMIZATION-2026-11-24.md`。
- **2026-12-03 使用图改造复测**（Win11 26H2，369 个包，30 天窗口）：
  - 清单从 33 个“有入口的全局工具”变成 **369 个包**（pip 358 / npm 5 / cargo 4 /
    uv 1 / winget 1）；其中 283 个被别的包依赖、279 个是纯库；原来的 56 个隐藏
    依赖全部可见。
  - import 证据从 4,996 条提升到 31,897 条命中；`fitz` 正确归到 `PyMuPDF`（18 次），
    `pywin32` 3,842 次；不再出现“同一 site-packages 首包通吃”。
  - ETW 覆盖只有 1.64/30 天（5%，采集端 11-26 后停了 7 天），因此 227 个 unused
    全部标“无法判断”，清理候选 0；这不是判定变严，是覆盖账本不肯拿沉默当证据。
  - 审计端从 147–159s 降到 **11.2s**（inventory 1.78s、ETW 0.78s、module-index 1.60s、
    cmdline 2.66s、atime 0.45s、verdict 0.19s、store 0.72s、环境检测 1.06s；
    剩余大头是 Windows 安全软件下的文件元数据/子进程探测，未再压到规划里的 5s）。
  - DB 从 102.2MB 降到 **1.45MB**（事件按二进制/来源/父进程/日期压缩，freelist ≥30%
    时 VACUUM）；`usage_events` 从 29 万行降到约 5,200 行。
  - 测试 **170 个**通过（core 133 + cli 3 + gui 25 + etw-capture 9）；三个 workspace
    clippy/fmt 清零；release CLI 实测审计约 5.97s。实现记录见
    `doc/IMPLEMENTATION-2026-12-03-usage-graph.md`。

## 安全

- 工具**从不静默卸载**任何包。两条清理路径都由你显式触发：`clean` 生成带证据
  注释的脚本（Windows 下为 PowerShell），审阅后自行执行；GUI 勾选卸载需先勾选
  再经两步确认（按钮变红点名数量），执行后自动重审计核验包是否真的消失。
- 依赖包（`is_dependency`）永不进入清理候选；纯库（没有任何命令行入口）与
  覆盖不足的 `usage_unverifiable` 同样不生成卸载命令。
- npm 的 bin 映射读 `package.json` 的 bin 字段（而非按包名猜测），低置信度在报告中标注。
- 多环境下的卸载精确性：pip 按包所在环境定位解释器（venv/系统直调、用户级
  site-packages 经 `py -<版本>`）；npm 非 prefix 的包显式 `--prefix`——不会卸错位置。
- **卸载残骸可见**：npm 卸载半途失败会在 prefix 根留下孤儿启动器
  （`X` / `X.cmd` / `X.ps1` 三件套及安全代理的 `.IPGSD` 副本）——死文件躺在
  PATH 目录上，敲命令即报错，且不属于任何包、不进五档判定。审计单独点名
  这类残骸（报告 ORPHAN SHIMS 节 + 警告），`clean` 脚本附带逐文件删除行；
  GUI 有「卸载残骸」操作条（两步确认逐文件删除 + 重审计核验清零，
  与脚本同一删除命令），也可用工具条「导出脚本」先生成脚本审阅；
  node 自管命令（npm/npx/corepack）与 `.bat` 脚本（用户自建转发脚本）永不触碰，
  有归属证据的启动器一律保留。
