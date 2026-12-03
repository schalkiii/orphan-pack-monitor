# orphan-pack-monitor 优化记录（2026-11-24）

## 范围

用户要求“持续优化准确性和性能、占用”。审计基线见
[`AUDIT-REPORT-2026-11-24.md`](AUDIT-REPORT-2026-11-24.md)；本文件记录审计之后的
实现、验证与部署结果。审计报告保持审计时点的事实，不混入执行记录。

## 结论

- **准确性**：ETW 坏时间戳不再回退 `Utc::now()`；ETW 读取改为流式并输出坏行统计；
  共享 site-packages 的 `module_to_package_map` 从“首包通吃”改为按 dist-info 归属；
  采集端增加系统噪声过滤；4688 轮询从 5s 放宽到 15s（查询窗口仍 120s，保留 8 倍重叠）。
- **性能**：清单采集器并行、pip 解释器并行、`--manager` 前置到采集层、命令行归因热
  循环预计算；同一日志的旧/新 CLI 交错 3 轮中位数为 **7.25s → 5.55s（-23%）**，
  静默单轮为 **6.14s → 3.56s（-42%）**；单管理器收益更大（见下表）。
- **占用**：三个 release 二进制均 strip；GUI **43.68MB → 31.80MB（-27%）**，
  CLI **5.99MB → 4.36MB（-27%）**，采集端 **5.77MB → 4.15MB（-28%）**。
  采集端私有内存约 **5.8MB → 3.8–5.1MB**；CLI 峰值工作集基本持平（事件向量仍是大头），
  GUI WS 随启动/审计在 33–102MB 波动、私有内存约 104MB，均无实质下降。
- **验证**：core 112 + CLI 3 + GUI 24 + etw-capture 8 = **147 个测试全过**；
  三个 workspace 的 `fmt --check` 与 clippy（含 etw release）清零。
  同一份 ETW 日志上旧/新 CLI 均为 **33 个包、0 个 verdict 差异**。
- **部署**：新 GUI 已替换 `single-gui`，GUI pid 54676 / 采集端 pid 77692；
  采集端心跳出现 `filtered=139 written=152`（首批 291 个具名进程事件中过滤 48%）。

## 已落地的改动

### 1. ETW 消费端（`crates/core/src/etw.rs`、`lib.rs`）

- 新增 `EtwReadStats { lines, malformed, invalid_timestamp, outside_window }`、
  `EtwRead { events, stats }`、`read_etw_log_since_report()`。
- `BufReader::lines()` 流式读取；窗口外行在构造 `UsageEvent` 前剔除。
- `ts` 缺失/非法：**跳过并计数，不再用当前时间兜底**。旧行为会把损坏行伪装成
  “刚刚执行”，是准确性最危险的方向。
- 新增 `EtwRecord` 强类型；字段最终用 `String` 而非 `&str`：真实日志里 pip 命令含
  `\n`、`\"` 转义，serde_json 无法把带转义字符串借成 `&str`，曾产生 12,769 条
  malformed；回归测试 `escaped_multiline_command_line_is_parsed` 固化。
- 新增 `EtwAppender`：一次打开 `BufWriter<File>`（64KB），
  `append_at` / `append_now` / `flush`；`append_etw_event_at` 保留兼容入口。
  采集端共享 `Arc<Mutex<EtwAppender>>`，主循环每秒 flush，停机前 final flush。

### 2. 采集端（`etw-capture/src/main.rs`、`etw-capture/DESIGN.md`）

- `POLL_4688_SECS` 5 → 15；查询窗口仍 120s（8 倍重叠），减少 wevtutil/conhost
  周期拉起与自污染。
- `NOISE_BINARIES = ["conhost", "wevtutil", "qqpytask", "qqpyusercenter"]` +
  `should_log_binary()`：大小写不敏感、剥 `.exe`，落盘前过滤。
- **父名缓存先更新、再过滤**：被过滤进程作为父进程时，子进程的 parent 归因不丢。
- 4688 线程与内核回调共用同一个 sink；4688 批次结束 flush，主循环每秒 flush。
- 心跳新增 `filtered` 计数。
- 回归测试 `noise_filter_is_case_insensitive_and_keeps_package_binaries`；
  采集端测试 7 → 8。

### 3. 清单采集（`crates/core/src/inventory.rs`、`lib.rs`）

- `collect_all()` 用 `std::thread::scope` 并行跑 cargo/npm/pip/uv/pipx/winget，
  按固定顺序 join；单个采集器 panic 降级为警告，包序与警告顺序稳定。
- 新增 `collector_table()`、`collect_selected(&[Manager])`；
  `audit_with_paths()` 在 `config.managers` 非空时调用 `collect_selected`，
  `--manager` 真正前置到采集层（空切片 = 全部；无采集器的 go/brew/scoop 输出显式警告）。
- `collect_pip()` 内部按解释器并行，结果按枚举顺序合并，避免顺序漂移。
- `ORPHAN_AUDIT_TIMING=1` 诊断：每个采集器、每个 pip 解释器、各审计阶段耗时。

### 4. import 映射（`crates/core/src/imports.rs`）

- 旧 `module_to_package_map()` 两个问题：每个 pip 包重扫整棵共享 site-packages；
  `or_insert` 让第一个包“通吃”根下所有模块。
- 新实现：按 `install_path` 去重根，每个根只扫一次；对每个 `*.dist-info`/`*.egg-info`
  读 `METADATA`/`PKG-INFO` 的 `Name:`，只把该 dist-info 自己的 `top_level.txt`
  模块映射到对应 owner 包；缺失元数据时从目录名剥版本段。
- 回归测试 `module_map_shared_root_maps_each_dist_info_to_its_owner`。

### 5. 命令行归因热循环（`crates/core/src/imports.rs`）

- 原实现每个事件 × 每个包都重新小写 `install_path`；每个 cargo 包又重新分词整条
  命令行。实测这一阶段从 2.249s 降到 **61ms**。
- 现在包级路径小写只算一次；命令行分词每事件一次；cargo 匹配接收预分词结果。
- 保持原 packages 顺序输出，归因结果顺序不变。

### 6. 体积

- 根 `Cargo.toml`、`gui/Cargo.toml`、`etw-capture/Cargo.toml` 增加
  `[profile.release] strip = "symbols"`。
- LTO 未启用（构建时间与收益待评估）。

### 7. GUI 黑色 console 修复（同日追加）

- **现象**：运行 GUI 一直附带一个黑色 console 窗口，关闭 GUI 才消失。
- **根因**：`gui/src/main.rs` 从未声明 `windows_subsystem = "windows"`，release
  构建默认是 **Console (3)**；`etw-capture` 早已声明为 GUI (2)，所以黑色窗口不是
  采集端，而是 GUI 自己。用 PE 头 `Subsystem` 字段实测：旧 GUI = 3、采集端 = 2。
- **修复**：GUI 增加
  `#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]`；
  同时把 `tray.rs` / `main.rs` 的 release `eprintln!` 改为 debug-only 的
  `tray_note` / `gui_note`——GUI 子系统没有稳定 stderr，双击启动时直接写 stderr
  可能 panic。
- **验证**：新构建 PE `Subsystem=2`；启动后 GUI 有主窗口、采集端有子进程，
  `conhost.exe` 子进程数为 **0**。24 个 GUI 测试与 clippy 仍全过。

## 性能数据

### 交错 A/B（同一日志、同一台机器，3 轮）

| 轮次 | 旧 CLI | 新 CLI | 峰值 WS（旧/新） |
|---|---|---|---|
| 1 | 7.25s | 3.36s | 37.3 / 37.6MB |
| 2 | 6.89s | 14.34s | 37.5 / 38.2MB |
| 3 | 24.06s | 5.55s | 37.6 / 38.4MB |
| 中位数 | **7.25s** | **5.55s** | 基本持平 |

> 第 2/3 轮有明显机器负载离群值（GUI 审计/安全软件扫描）。因此对外采用
> “中位数 -23%”这一保守口径；静默单轮 6.137s → 3.563s 的 -42% 只作为参考。
> 两个口径下 JSON 均为 21,828B、33 个包、0 verdict 差异。

### 单管理器（新 CLI 的 `--manager` 前置 vs 旧 CLI 仍跑全部采集器）

| 管理器 | 旧 | 新 | 说明 |
|---|---|---|---|
| pip | 6.014s | 4.154s | 22 包 |
| cargo | 6.058s | 1.167s | 4 包 |
| npm | 7.577s | 1.460s | 5 包 |

### 阶段拆分（新 CLI，`ORPHAN_AUDIT_TIMING=1`，单轮）

| 阶段 | 耗时 |
|---|---|
| inventory | 1.601s |
| history+shims | 0.390s |
| etw-read | 0.194s |
| module-map | 0.243s |
| cmdline-attribution | **0.061s** |
| atime | 0.121s |
| discounts | 0.007s |
| verdict | 0.113s |
| store | 0.136s |
| detected-envs | 0.503s |
| 合计（阶段） | 3.370s |
| 墙钟 | 3.563s |

pip 采集器总计 1.54–1.65s（Python313 71 包 1.19s；5 个 uv/sandbox 解释器各
0.71–0.82s、均 0 包），改前顺序 pip 为 4.376s。

## 占用数据

| 产物 | 旧 | 新 | 变化 |
|---|---|---|---|
| `orphan-audit.exe` | 5,993,448B | 4,382,208B | -26.9% |
| `orphan-audit-etw-capture.exe` | 5,768,627B | 4,148,736B | -28.1% |
| `orphan-audit-gui.exe` | 43,683,062B | 31,800,832B | -27.2% |

- 采集端运行态：WS 18.4–19.5MB / Private 3.8–5.1MB（旧 WS 18.3MB / Private 5.8MB）；
  33 分钟 CPU 2.44s（约 0.12%），旧采集端 5 秒采样约 0.9%。
- GUI 运行期 WS 随启动/审计波动（本轮实测 32.7–101.9MB，当前 51.9MB），Private 约
  104MB；**GUI 内存没有实质下降**，strip 只减体积，不改变 GPUI 运行期分配。
- 新采集端首批 60s：`written=152 filtered=139`（291 个具名进程事件过滤 139 个，48%）。
- ETW 日志当前 8.07MB；旧噪声行仍在（过滤只对启动后的新事件生效）。
- 审计库 `orphan-audit.db` 9.9MB；交错 A/B 的临时库各约 11MB（事件量随日志增长）。

## 验证

- `cargo fmt --all --check`（root / gui / etw-capture）通过。
- `cargo clippy --workspace --all-targets -- -D warnings`（root / gui / etw；
  etw 另跑 release）通过。GUI 的 `manual_ok_err` 旧写法已改 `opts.open(&path).ok()`。
- 测试 147 全过（core 112 / cli 3 / gui 24 / etw-capture 8）。
- 旧/新 CLI 同一日志：33/33 包，verdict diff = 0。
- ETW 日志中 pip 多行/转义命令不再被误判 malformed；损坏时间戳测试覆盖。
- 真实采集：GUI pid 54676、capture pid 77692；`capture.log` 心跳出现
  `filtered=139`，4688 轮询 15s 生效（启动日志“4688 audit: Process Creation enabled”）。

## 部署与清理现场

- `D:\workspace\orphan-audit-deploy\single-gui\orphan-audit-gui.exe` 已替换为
  31,800,832B 新构建；旧 GUI 备份在
  `D:\workspace\orphan-audit-deploy\0.3.0\orphan-audit-gui-old-2026-11-23.exe`。
- 旧 GUI/capture 进程已停止，新 GUI 已启动；新采集端从
  `%APPDATA%\orphan-audit\etw\etw-capture.exe` 运行。
- 未删除任何文件。清理候选（待用户确认）：
  - `%APPDATA%\orphan-audit\etw-capture.exe`（5.77MB，旧形态遗留）；
  - `D:\workspace\orphan-audit-deploy` 下本轮 `bench-*.db/json/err` 与 `ab-*.db/json/err`
    （75 个文件、约 182.6MB，均为可重跑的基准产物）；
  - `0.3.0\orphan-audit-gui.exe` 与 `orphan-audit-gui-old-2026-11-23.exe` 两份 43.68MB
    旧 GUI 副本（保留一份回滚即可）。
- 当前 ETW 日志中的旧噪声（QQPYTask/conhost/wevtutil 等）不会被新过滤器追溯删除；
  如需回收这 8MB，可另行确认后轮转或重建日志。

## 残留与下一步

- `detected-envs` 仍重复扫描 npm prefix 与 Python 解释器（timed4 中 0.503s）；
  可复用采集阶段结果，预期再省约 0.5s。
- 5 个 0 包 pip 解释器各耗 0.71–0.82s；可做解释器来源过滤/空环境缓存，但会影响
  新环境首次发现，需拍板。
- GUI 内存与 LTO 未继续优化；GUI `main.rs` 仍偏大。
- `--manager go/brew/scoop` 的“无采集器”警告目前只有手工验证，未加自动化测试。
- 旧 ETW 日志、旧采集端副本、基准库均未删；neat-freak 清场需用户看完汇报后确认。
