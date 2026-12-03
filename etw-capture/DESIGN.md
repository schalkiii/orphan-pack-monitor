# etw-capture 设计短文（S17）

> 目标：闭环路线 B 的核心差异化——执行归因。此前仓库只有 `events.jsonl` 的**消费端**，
> 本组件补上**采集端**：管理员权限下订阅内核 Process provider，把进程创建事件落盘。

## 为什么是 ETW + Microsoft-Windows-Kernel-Process

- atime 只能证明「跑过」；shell 历史会被脚本/CI/agent 绕过。
- 内核 Process provider 在进程创建时给出 **ImageFileName / ParentId / CommandLine / 时间戳**
  ——归因的核心字段。
- 内核级、不漏报、无需 hook 进程。

## 采集通道修正（2026-11-23）

早期实现用 `Microsoft-Windows-Kernel-Process`（GUID `22FB2CD6-…`）的 manifest provider +
**普通 UserTrace** 会话。Win11 26H2 build 26300 实测证明这条通道**收不到事件**：

- `EnableTraceEx2` 返回成功，`logman query -ets` 能看到会话与 provider（Level 5、
  KeywordsAny 0x8010），“缓冲区已写入”持续增长；
- 但进程内 `ferrisetw::UserTrace::process_from_handle` 的 `events_handled` 恒为 0
  （`etw-capture.exe probe` 实测），没有回调、没有 schema 错误——事件从未投递给用户会话。

修正为 **legacy 内核 Process provider + 系统日志器**（`KernelTrace` +
`kernel_providers::PROCESS_PROVIDER`，provider GUID `3D6FA8D0-…`）。同一台机器、同一权限下
`probe` 8 秒收到 682 条事件（663 条回调），进程创建事件为 **opcode 1**（event id 恒 0）。
`probe` 子命令保留为 10 秒连通性自检：先测 manifest 通道（预期 0 条，作为对照），再测
系统日志器通道并打印 provider/opcode 分布与 ImageFileName 样本。

代价：系统日志器全机唯一，WPR 等同时在跑会冲突；`KernelTrace::start` 失败会明确报错，
不会静默降级。README 的“ETW 与降级”一节同步说明了三件套的部署关系（采集端无需与 GUI 同目录）。

## 技术选型

- **ferrisetw 1.2**（KrabsETW 的 Rust 移植）：封装 StartTrace/EnableTraceEx2/ProcessTrace 与
  TDH schema 解析，属性按名取值。比裸 `windows` crate 少约一个数量级的样板代码。
- 采集用 `KernelTrace`（系统日志器）+ legacy kernel provider：`Provider::kernel(&kernel_providers::PROCESS_PROVIDER)`；
  管理员权限必需。
- legacy Process 事件的关键词/rundown 由 kernel provider 预设（DCStart opcode 3 提供现存进程快照），
  父名缓存立即预热。

## 架构

```
etw-capture/            独立 workspace（同 gui/ 模式：重型 windows 依赖不拖累 CLI 构建）
  src/main.rs           单二进制：子命令分派 install(退役)/uninstall/status/probe/deep；
                        默认前台采集，也接受 GUI 的 --parent-pid/--stop-file/--enable-atime
  DESIGN.md             本文
```

- **契约复用**：直接调用 `orphan_audit_core::etw::EtwAppender` / `append_etw_event_at` 写
  `%APPDATA%\orphan-audit\etw\events.jsonl`（`dirs::data_dir()`，与消费端 `read_etw_log`
  单一来源；字段 `binary/ts/parent/cmd`）。ETW 回调的 ts 为落盘时间（与内核事件时间差
  毫秒级，日粒度判定无影响）；4688 用事件自带 SystemTime，避免轮询延迟推后事件时间。
- **事件映射**：legacy Process 的进程创建事件（**opcode=1**；event id 恒 0）→
  `binary = basename(ImageFileName) 去 .exe`。
  legacy 事件带 **CommandLine**（Win11 26H2 实测可直接解析，如 conhost/file_utils_host 的完整命令行），
  落盘到 `cmd`；解释器（node/python）的命令行另有 4688 通道兜底。
  `parent`：事件只带 `ParentId`（数字），用会话内维护的 **PID→ImageFileName 缓存**
  （opcode 1/2/3 共同刷新）解析成父进程名（如 `pwsh.exe`，供消费端
  `is_interactive_shell` 归因）；缓存未命中（父进程早于采集启动且无 rundown）则留空。
- **有限过滤 + 批量写**（2026-11-24）：消费端仍按 bin 匹配，采集端只剔除确定
  的系统噪声 `conhost / wevtutil / qqpyusercenter / qqpytask`（大小写不敏感、剥
  `.exe`）；父名缓存**先更新再过滤**，被过滤进程作为父进程时子进程 parent 仍可
  归因。事件经共享 `EtwAppender`（一次打开 64KB `BufWriter`）写入，主循环每秒
  flush，4688 批次结束 flush；审计侧最多延迟约 1 秒看到新事件。
  心跳新增 `filtered` 计数，用于区分「噪声被过滤」与「采集没收到」。

## v2 身份字段（2026-12-03）

legacy Process 创建事件（opcode 1）落盘字段：

| 字段 | 来源 | 说明 |
|---|---|---|
| `pid` | `ProcessId` | 新进程 PID |
| `ppid` | `ParentId` | 父进程 PID |
| `image` | `ImageFileName` | 完整路径；只有短名时保留短名 |
| `parent_image` | 父 PID 缓存 | 完整路径；缓存未命中留空 |
| `session_id` | `SessionId` / `SessionID` | Windows 会话号 |
| `user_sid` | `UserSID` / `UserSid` | 事件不带时按 PID 读令牌；权限不足留空 |

`parent` 仍从 `parent_image` 取 basename，保持消费端按父进程名归因的语义。
旧 v1 日志缺字段按 `None` 兼容，读取端不因缺列失败。

4688 路径（只写解释器事件）补齐同样字段，但有两条边界：

- `NewProcessId` / 创建者 `ProcessId` 是十六进制文本，按 16 进制解析；
- `user_sid` 优先用 `SubjectUserSid`（发起创建的用户），缺失时才按 PID 读令牌；
  `session_id` 用 `ProcessIdToSessionId` 按 PID 查，事件到达时进程可能已退出，
  此时留空；`parent_image` 留空（4688 不提供父镜像完整路径），`image` 用
  `NewProcessName` 完整路径。

这两条边界都是「拿不到就留空」，不编造身份，也不阻塞判定；消费端按用户/会话
归属时要把空值当成未知，而不是归到当前用户。

## 运行形态

- **GUI 托盘（当前推荐形态）**：GUI exe 内嵌采集端，启动时以 `runas` 释放到
  `%APPDATA%\orphan-audit\etw\etw-capture.exe` 并拉起，参数：
  `--parent-pid <GUI pid> --stop-file <capture.stop> [--enable-atime]`。
  采集端每 2 秒检查父进程存活、每 200ms 检查 stop 文件；GUI 隐藏到托盘时继续采集，
  GUI 退出/崩溃后 2 秒内自行退出。GUI 不结束高完整性进程，只用 stop 文件优雅停机。
  不再注册登录计划任务；旧任务用 `uninstall` 清理。
- **前台手动**（无参数）：跑着就记录，Ctrl+C 停止（ferrisetw 的 stop 机制清理会话）。
  交互输出经 `attach_console_if_available` 衔接；**GUI 拉起（带 --parent-pid/--stop-file）
  时不 AttachConsole**，避免把采集日志刷进启动 GUI 的终端。
- **旧常驻形态（已退役，2026-11-23）**：`install` 曾复制自身到数据目录并注册计划任务
  `orphan-audit-etw-capture`（ONLOGON/HIGHEST），并处理电池模式/72h 时限。现在 `install`
  只打印迁移提示；旧机器可 `uninstall` 停会话并删任务。`status` 仍可查看遗留任务/进程/
  日志。release 为 GUI 子系统；守护诊断（会话启停、轮转、4688 标志自愈、追加失败）
  落 `<数据目录>/etw/capture.log`（每行时间戳）。

- **日志治理**：常驻采集下日志无限增长，两端配合治理——采集端启动时超过 64MB 轮转为
  `events.jsonl.1`（覆盖旧轮转档）；消费端 `core::etw::read_etw_log_since` 只读
  `--since` 窗口内事件（审计主流程传 since-1 天），窗口外事件不进判定。
  真正的环形缓冲/老化不在本期。

## 权限与降级

- 非管理员启动：立即报错退出（明确提示），不静默。
- 会话名固定 `orphan-audit-etw`；异常退出后残留会话由下次启动时先停后建（幂等）。
- deep 模式用独立会话名 `orphan-audit-deep`（与常驻采集互不影响）；强杀进程会遗留
  该会话，下次 `deep` 启动时先停后建（幂等）。

## 4688 命令行并入（2026-11-19）

Kernel-Process 只给进程名，命令行是归因的关键（`pip uninstall numpy` 与
`python -m numpy` 的区分全靠它）。常驻采集另起一线程轮询 Security 日志：

- **启用链**（每次采集启动幂等执行，失败仅落 capture.log）：`auditpol /set` 用子类别 **GUID**
  `{0CCE922B-69AE-11D9-BED3-505054503030}` 引用「进程创建」——中文系统不认英文名
  "Process Creation"（实测）；`reg add` 置 `ProcessCreationIncludeCmdLine_Enabled=1`。
  该注册表值在本机实测会被环境（安全软件/域策略）数分钟内回写删除，事件命令行变空
  时先查它。
- **采集**：每 15 秒 `wevtutil qe Security`（120 秒重叠窗口 + EventRecordID 断点续传，
  状态存 `events.jsonl.4688.state`，单轮上限 `/c:2000`）。15s 轮询是 2026-11-24 从
  5s 放宽的：查询窗仍是 8 倍重叠，但 wevtutil/conhost 的周期拉起与自污染减少约 2/3。
  直启 wevtutil 不经 cmd /c 包装——Rust 参数拼接的 `\"` 转义 cmd 不认，会把含空格的
  XPath 拆参（实测 rc=87）；`/uni:true` 强制 UTF-16LE 输出，绕开重定向下控制台代码页
  （中文系统 GBK）的乱码。
  落盘时间戳用**事件自带 SystemTime**（2026-11-20 起；现在经 `append_at_v2` 写入
  完整身份字段），不是轮询时刻——轮询延迟不得推后事件时间（消费端按 ts 过滤判定窗口）。
- **只写解释器**（node.exe / python.exe / pythonw.exe）：其余进程由内核 Process 事件
  覆盖，避免双计；命令行进 `cmd` 字段，归因由消费端完成。
- **采集自检（2026-11-23 新增，11-24 加 filtered）**：`capture.log` 记首条事件、schema 失败与每 60s 心跳
  （`trace_events_handled` / `callback_events` / `written` / `filtered` / `schema_err` / `not_start` / `no_image`）。
  “会话在跑、日志不增长”时可直接分辨：内核没给事件（handled=0）／给了但 GUID 不匹配
  （handled>0、callback=0）／回调到了但落盘失败（written 不增、append failed）／
  噪声被过滤（filtered 增长而 written 不增）。

## deep 深度模式（opt-in spike，2026-11-19）

`etw-capture.exe deep` 前台运行：订阅 FILE_IO_INIT（Create/Cleanup/Close 带路径），
把 site-packages / node_modules 下的文件打开归因为包使用，写入 import 事件日志。
实测要点（Win11 26100 / ferrisetw 1.2）：

- 路径属性在 Create（opcode 64）事件里叫 **OpenPath** 而非 FileName；Cleanup/Close/
  QueryInfo 的属性表没有路径——只处理 Create，其余丢弃。
- 内核文件事件是洪流：一次 import 触发同包上百次打开（实测 11 秒 6500 行）。每包
  每进程只记一次 + 过滤非包段（`.dist-info` / `.egg-info` / `__pycache__` / `.pth` /
  `.IPGSD` TSD 隔离副本）后压到 24 行/11 秒。
- `.dist-info` 必须过滤：pip 装卸与元数据扫描也会打开它们，不能算使用。
- CPU 代价可感知（每文件打开都进用户态回调），只作前台手动短时验证，不进常驻。

## 验证（对应审计 S17 完成判据，2026-11-18 实测通过）

1. 提权终端启动 `etw-capture`，另一终端跑 `cargo-binstall --help`（一个此前判 unused 的全局工具）。
2. 确认 `events.jsonl` 出现 `binary=cargo-binstall` 行 —— ✅ `{"binary":"cargo-binstall","parent":"bash.exe",...}`
   （父进程名经 PID 缓存正确归因；rundown 预热生效）。
3. 停止采集，跑 `orphan-audit audit`，确认 cargo-binstall 判为 `indirect` —— ✅
   evidence `{source: etw, detail: executed 1x}`，unused 计数 27→26。

## 常驻化验证（2026-11-18，旧形态历史记录）

1. 管理员终端 `etw-capture.exe install` —— ✅ 计划任务注册成功，exe 部署到
   `%APPDATA%\orphan-audit\etw-capture.exe`，任务立即启动。
2. `etw-capture.exe status` —— ✅ `Scheduled task: installed`、
   `Capture process: running`、日志持续增长。
3. 采集期间执行 `cargo-binstall --help` —— ✅ `events.jsonl` 出现对应事件行
   （5 秒窗口 383→388 行）。
4. 运行中重新 `install`（升级路径）—— ✅ 自动停止旧进程 → 拷贝新版 → 重建任务 →
   重启，采集恢复且日志继续增长。
5. 任务设置加固验证 —— ✅ `Get-ScheduledTask ... Settings` 确认
   `DisallowStartIfOnBatteries=False`、`StopIfGoingOnBatteries=False`、
   `ExecutionTimeLimit=PT0S`（无时限）。
6. 首次部署的意外停止复盘（2026-11-18 07:50）：任务默认设置「电池模式停止 + 72h 时限」
   所致（笔记本本机），加固后不再复现。
