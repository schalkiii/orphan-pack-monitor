# orphan-pack-monitor 情况说明与改进建议

- 审计日期：2026-11-24
- 审计对象：`D:\workspace\orphan-pack-monitor`（main，HEAD `9f23c4c`，工作树未提交）
- 审计范围：全部 Rust 源码、三个构建单元（根 workspace / `gui` / `etw-capture`）、文档与 CI
- 审计性质：只读审计；本文件不修改任何产品代码
- 后续执行记录：审计后的代码修改、基准、测试与部署见
  [`OPTIMIZATION-2026-11-24.md`](OPTIMIZATION-2026-11-24.md)；本报告保留审计时点的事实
  与问题清单，不追写执行状态。

## 1. 现状描述

### 1.1 规模与结构

| 项目 | 事实 |
|---|---|
| Rust 源文件 | 18 个（不含 `target/`、`spikes/` 之外的临时产物） |
| Rust 代码行 | 13,324 行 |
| 构建单元 | 根 workspace（core + CLI）、`gui` 独立 workspace、`etw-capture` 独立 workspace |
| 主要模块 | `crates/core/src/{lib,inventory,etw,signals,verdict,store,imports,hooks,actions,model}.rs`；`crates/cli/src/main.rs`；`gui/src/{main,view,capture_host,tray}.rs`；`etw-capture/src/main.rs` |
| 最大单文件 | `gui/src/main.rs` 3,340 行；其次 `inventory.rs` 1,434 行、`etw-capture/src/main.rs` 1,292 行 |
| 文档 | 根目录 README / CHANGELOG / AGENTS / 旧审计报告；`doc/` 下 2026-11-18 至 2026-11-20 共 15 份历史审计报告；`etw-capture/DESIGN.md` |
| CI | `.github/workflows/ci.yml`：Windows test / fmt / clippy，GUI 与 etw-capture 分别跑；etw-capture 额外跑 release clippy + build；Unix 仅 advisory check/clippy |

架构是清晰的“core + 两个外壳”分层：判定、采集、存储、清理建议集中在 core，CLI 是薄壳，GUI 复用 core，采集端只负责 ETW 落盘。GUI 的托盘与采集端生命周期已拆到 `capture_host.rs` / `tray.rs`，但 `main.rs` 仍承担设置、单实例、视图状态与消息循环，体量偏大。

### 1.2 当前运行与资源基线

2026-11-24 本机实测（Windows 11 26H2 build 26300；GUI 与采集端在跑）：

| 指标 | 观测值 |
|---|---|
| GUI 进程 | WS 约 92.3 MB；Private 约 99.3 MB |
| 采集端进程 | WS 约 16.1 MB；Private 约 3.4 MB；5 秒 CPU 增量约 0.047 s（约单核 0.9%） |
| ETW 日志 | 2,659,322 B；7,486 行 |
| 日志内进程名 Top | `QQPYTask` 2,035、`conhost` 1,701、`run_helper` 570、`powershell` 545、`wevtutil` 514、`python` 323、`file_utils_host` 253、`msedge` 241 |
| 审计（`audit --json --db bench-before.db`） | 首轮 9.735 s / 峰值 11.6 MB / JSON 21,828 B / DB 4,689,920 B；同命令复跑 25.628 s / 峰值 25.7 MB / JSON 21,822 B / DB 5,210,112 B |
| 分采集器顺序耗时（临时 harness） | cargo 0.698 ms、npm 779.6 ms、pip 4,376.2 ms、uv 409.2 ms、pipx 58.1 ms、winget 1.3 ms；合计 5.625 s |

结论：**单次审计耗时波动很大（9.7 s 与 25.6 s），当前基线不能直接用于证明优化收益**；必须先建立可复现基准（固定预热、固定 DB、多轮取中位数），再比较改动。采集器内部 `pip` 一项占 5.625 s 的 77.8%，是最明确的性能热点。

### 1.3 质量水平

- 判定规则集中在 `verdict.rs`，注释写明了规则顺序与保守方向；ETW / atime / import 三类证据都有折扣与保护规则。
- 三个构建单元都有单元测试；最近一次记录为 core 108、GUI 24、etw-capture 7 通过，`fmt` 通过。
- CI 覆盖 fmt / test / clippy，但 GUI release 构建未进入 CI，采集端 release 构建只在 etw-capture 目录执行。
- 当前工作树有 15 个已修改文件和 2 个未跟踪文件（`gui/src/capture_host.rs`、`gui/src/tray.rs`），HEAD 仍是 `9f23c4c`；部署改造尚未形成可回滚的提交点。

## 2. 七维结论

| 维度 | 结论 |
|---|---|
| 1 文档一致性 | **发现问题**：AGENTS 仍描述旧计划任务、4 个解释器钩子已安装、capture 已 install；README 测试计数仍是 130；DESIGN 仍写“采集端不做过滤”“每 5 秒轮询”。 |
| 2 文档缺漏 | **发现问题**：缺少性能基准方法、日志噪声治理边界、采集端写放大与 ETW 读取内存上限的说明；缺少根目录旧审计报告与 `doc/` 历史报告的关系说明。 |
| 3 架构优化点 | **发现问题**：`collect_all()` 串行；`collect_pip()` 串行拉 6 个 Python；ETW 读取整文件后解析；GUI `main.rs` 过大。 |
| 4 代码写法 | **发现问题**：每条 ETW 事件 `OpenOptions` 打开/关闭一次；JSON 用 `Value` 中转；时间戳解析失败回退 `Utc::now()`；`--manager` 只在结果层过滤。 |
| 5 测试覆盖率 | **发现问题**：无 `read_etw_log_since` 流式/坏时间戳测试；无采集端噪声过滤测试；无采集器并行/选择的回归测试；GUI 状态机以人工实测为主。 |
| 6 测试严谨性 | **发现问题**：性能只有人工秒表，无固定基准脚本；采集端生命周期（stop-file / parent-pid / 单实例）仍主要靠截图与手工验证；测试通过数在文档中已漂移。 |
| 7 工程规范 | **发现问题**：改动未提交；GUI release 构建未纳入 CI；历史审计报告堆积在根目录与 `doc/` 两处，无索引。 |

## 3. 问题清单

> 严重程度按“是否会造成错误判定 / 明显资源浪费 / 阻碍后续维护”判定。影响范围写明具体后果。

| ID | 位置 | 问题描述 | 严重程度 | 影响范围 |
|---|---|---|---|---|
| A1 | `crates/core/src/etw.rs:65-70` | ETW 行缺少 `ts` 或时间戳不可解析时，用 `Utc::now()` 填补。损坏/半截日志行会被当成“刚刚执行”，可能把长期未用包误判为近期使用。 | 高 | 判定准确性；ETW 日志损坏、版本迁移、崩溃残留行时触发。 |
| A2 | `crates/core/src/etw.rs:86-108`；`etw-capture/src/main.rs:606-615` | 每条进程事件都 `OpenOptions::open` + `writeln` + 关闭，且用 `serde_json::json!` 构造 `Value`。采集回调高频路径上产生大量系统调用与临时分配。 | 高 | 采集端 CPU / 磁盘写放大；高进程创建率机器上延迟与功耗。 |
| A3 | `crates/core/src/inventory.rs:529-537` | `collect_pip()` 对 6 个解释器串行各起一个 Python 子进程；实测 4.376 s，占全部采集器 5.625 s 的 77.8%。 | 高 | 全量审计延迟；GUI 刷新等待。 |
| A4 | `crates/core/src/etw.rs:47-80` | `read_etw_log_since()` 先 `read_to_string` 整个日志，再逐行 `serde_json::Value` 解析，最后才按 `since` 过滤。日志上限 64 MB 时峰值内存和解析时间随文件线性增长。 | 中 | 审计峰值内存、长日志读取时间；当前 2.6 MB 日志已可感知。 |
| A5 | `crates/core/src/inventory.rs:1035-1052`；`crates/core/src/lib.rs:74` | `--manager` 只传给判定层，采集层 `collect_all()` 总是跑六个采集器。单管理器基准看似 10–15 s，实际仍支付全部采集成本。 | 中 | CLI 单管理器场景性能；基准数据失真。 |
| A6 | `etw-capture/src/main.rs:559-615`；`DESIGN.md:60` | 采集端“忠实记录不过滤”，把输入法（`QQPYTask` 2,035）、`conhost` 1,701、自身 4688 轮询产生的 `wevtutil` 514 等系统噪声全部写盘，占日志约 60% 以上。 | 中 | 磁盘占用、日志有效覆盖时长、审计解析量；这些噪声不参与判定。 |
| A7 | `etw-capture/src/main.rs:48`、`910-968` | 4688 轮询固定 5 秒一次，每次拉起 `wevtutil`（并伴生 `conhost`）；查询窗口 120 秒，5 秒频率明显高于必要精度。 | 中 | 采集端 CPU / 进程创建噪声；日志自污染。 |
| A8 | `AGENTS.md:33-39`、`98-99`；`README.md:207`；`etw-capture/DESIGN.md:60`、`101` | 文档与当前部署/测试状态不一致：AGENTS 仍说计划任务已部署、钩子已装 4 解释器、capture 已 install；README 写 130 测试；DESIGN 写“不做过滤”“每 5 秒”。 | 中 | 新人/后续 Agent 按旧文档操作会重复注册任务、误判钩子状态、按错误测试基线验收。 |
| A9 | `gui/src/main.rs`（3,340 行） | 设置、单实例、视图状态、消息循环、窗口生命周期混在一个文件；`capture_host.rs` 与 `tray.rs` 已拆出，但主文件仍是 god object。 | 低 | 可维护性；后续改托盘/设置/视图时回归面大。 |
| A10 | `gui/Cargo.toml`；`target/release/orphan-audit-gui.exe` | GUI 43,683,062 B，内嵌采集端 5,768,627 B；release 未启用 `strip` / LTO，磁盘占用偏高。 | 低 | 分发体积、安装/更新带宽；不直接影响运行内存。 |
| A11 | 全仓测试 | 缺少 A1–A7 对应回归测试；无固定性能基准脚本；GUI 状态机与采集端生命周期仍靠人工截图验收。 | 中 | 后续优化容易复发；无法在 CI 防止性能/准确性回退。 |
| A12 | git 工作树 | 15 个修改文件 + 2 个未跟踪文件未提交，HEAD 仍为 `9f23c4c`；部署改造与优化改动混在同一工作树。 | 中 | 回滚困难；误操作会丢失上一轮部署改造。 |

## 4. 改进建议

### S1（对应 A1/A4）ETW 读取改为流式 + 严格时间戳

- 具体做法：新增私有反序列化结构（borrowed `&str` 字段），用 `BufReader::lines()` 逐行读取；`ts` 缺失或解析失败时 **跳过该行并计数**，不再回退 `Utc::now()`；只有 `ts >= since` 才构造 `UsageEvent`。保留 `read_etw_log_since()` 兼容签名，另加带统计的读取结果供 `lib.rs` 发出“跳过 N 条损坏行”警告。
- 修改文件：`crates/core/src/etw.rs`、`crates/core/src/lib.rs`
- 验证方式：单测覆盖“窗口外行不解析成事件”“坏 ts 被跳过且计数”“合法行保留 parent/cmd”；用 64 MB 合成日志测峰值内存不随文件整段翻倍；审计 JSON 结果与改前逐包 diff，除新增警告外无判定变化。
- `affected_files`: `crates/core/src/etw.rs`、`crates/core/src/lib.rs`

### S2（对应 A2）采集端批量写入

- 具体做法：在 core 增加 `EtwAppender`（持有 `BufWriter<File>`，一次打开，批量写 JSONL）；采集回调用共享 `Mutex<EtwAppender>`，每 N 条或每 1 秒 flush；4688 轮询每批结束 flush；停机前 flush。保留 `append_etw_event_at()` 作为单条兼容 API。
- 修改文件：`crates/core/src/etw.rs`、`etw-capture/src/main.rs`、`etw-capture/src/main.rs` 测试模块
- 验证方式：单测验证批量写入行数/JSON 可解析/flush 后可见；实测采集端 5 秒 CPU 增量与日志字节增长率下降；崩溃后最多丢 1 秒缓冲，明确写入 `DESIGN.md`。
- `affected_files`: `crates/core/src/etw.rs`、`etw-capture/src/main.rs`、`etw-capture/DESIGN.md`

### S3（对应 A3/A5）采集器并行 + 真正的前置管理器选择

- 具体做法：`collect_all()` 用 `std::thread::scope` 并行跑 cargo/npm/pip/uv/pipx/winget，按固定顺序 join 保证警告与包顺序稳定；`collect_pip()` 内部按解释器并行，结果按解释器顺序合并；新增 `collect_selected(&[Manager])`，`audit_with_paths()` 按 `config.managers` 只跑需要的采集器。采集器 panic 降级为警告，不拖垮整次审计。
- 修改文件：`crates/core/src/inventory.rs`、`crates/core/src/lib.rs`
- 验证方式：`cargo test -p orphan-audit-core` 全绿；同机同 DB 连跑 3 次取中位数，全量审计耗时应低于改前中位数；`--manager pip` 耗时显著低于全量且结果只含 pip；包顺序与警告顺序逐字对比无变化。
- `affected_files`: `crates/core/src/inventory.rs`、`crates/core/src/lib.rs`

### S4（对应 A6/A7）采集端噪声过滤 + 4688 降频

- 具体做法：新增纯函数 `should_log_binary(name)`，默认跳过明确的系统/输入法宿主（`conhost`、`wevtutil`、`QQPYTask`、`QQPYUserCenter` 等）；父名缓存仍在过滤前更新，保证被跳过进程的父名仍可用于归因。把 `POLL_4688_SECS` 从 5 提到 15（查询窗口 120 秒，精度足够）；`DESIGN.md` 同步写明“只过滤确定的系统噪声，不是按包名过滤”。
- 修改文件：`etw-capture/src/main.rs`、`etw-capture/DESIGN.md`
- 验证方式：单测覆盖噪声名单大小写、普通包名不被过滤；实测 60 秒日志字节增量与事件数下降；执行 `cargo-binstall --help` 后审计仍能判 indirect；`python`/`node` 4688 事件仍落盘。
- `affected_files`: `etw-capture/src/main.rs`、`etw-capture/DESIGN.md`

### S5（对应 A8/A10）文档与构建收口

- 具体做法：更新 AGENTS 顶部“当前状态”段，明确无计划任务、hooks 当前 0/6、GUI 单文件托盘、测试计数以实际运行为准；README 更新测试计数与性能基准方法；GUI `Cargo.toml` 增加 `[profile.release] strip = "symbols"`（LTO 先做实验再决定，避免构建时间换体积）；CHANGELOG 增加本轮条目。
- 修改文件：`AGENTS.md`、`README.md`、`CHANGELOG.md`、`gui/Cargo.toml`
- 验证方式：`cargo build --release` 后记录 GUI exe 体积；`cargo fmt --check`；README 命令逐条可执行；AGENTS 状态与 `hooks status` / `etw-capture status` 实际输出一致。
- `affected_files`: `AGENTS.md`、`README.md`、`CHANGELOG.md`、`gui/Cargo.toml`

### S6（对应 A9/A11/A12）可维护性与验收

- 具体做法：为 A1–A7 补回归测试；增加 `scripts/bench-audit.ps1`（固定 DB、预热 1 次、连跑 3 次、输出中位数/峰值/日志字节）；GUI `main.rs` 后续按“设置 / 单实例 / 窗口生命周期 / 视图状态”拆分（本轮不强制）；把上一轮部署改造先提交为独立 commit，再做优化 commit。
- 修改文件：`crates/core/src/etw.rs`、`crates/core/src/inventory.rs`、`etw-capture/src/main.rs`、`scripts/bench-audit.ps1`、`gui/src/main.rs`（拆分项）
- 验证方式：CI 三套 fmt/test/clippy 通过；基准脚本连续两次中位数差异小于 15%；提交历史能单独回滚部署改造与优化改动。
- `affected_files`: `crates/core/src/etw.rs`、`crates/core/src/inventory.rs`、`etw-capture/src/main.rs`、`scripts/bench-audit.ps1`、`gui/src/main.rs`

## 5. 优先级与并行性

| 优先级 | 建议 | 依赖 | 并行标注 |
|---|---|---|---|
| P0 | S1 ETW 读取严格时间戳 + 流式 | 无 | 串行；与 S3 共享 `lib.rs`，不可并行 |
| P0 | S2 采集端批量写入 | 无 | 串行；与 S4 共享 `etw-capture/src/main.rs`，不可并行 |
| P0 | S3 采集器并行 + 管理器前置选择 | 无 | 串行；与 S1 共享 `lib.rs`，不可并行 |
| P1 | S4 噪声过滤 + 4688 降频 | 无 | 可与 S3 并行（文件无重叠） |
| P1 | S5 文档与 GUI 体积 | S1–S4 完成后写结果 | 串行 |
| P2 | S6 测试/基准/提交拆分 | S1–S4 | 串行（跨文件汇总） |

**并行组（仅一组）**：`S3`（`inventory.rs`、`lib.rs`）与 `S4`（`etw-capture/src/main.rs`、`DESIGN.md`）无文件交集，可并行；其余因共享 `etw.rs`、`lib.rs` 或依赖结果，需串行。

## 6. 验收口径

- 准确性：改前/改后同一 DB、同一窗口、同一 ETW 日志快照的逐包 verdict 与证据链 diff；除新增“损坏行跳过”警告外，不应出现包档位变化。若出现变化，必须逐条解释。
- 性能：固定 DB + 预热 1 次 + 连跑 3 次，记录中位数；同时记录峰值 Working Set 与 ETW 日志读取字节。
- 占用：采集端 60 秒日志字节增量、5 秒 CPU 增量、GUI/采集端 WS 与 Private；噪声过滤后事件数应明显下降，且 `python`/`node` 关键事件不丢。
- 回滚：优化改动单独 commit；部署改造已有工作树改动先提交，避免两类改动混在一起。
