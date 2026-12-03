// Release 构建为 GUI 子系统：计划任务/登录拉起不再弹控制台窗口（debug 保持
// 控制台子系统，cargo run 的开发体验不变）。交互输出的衔接见 attach_console_if_available。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! orphan-audit ETW 采集端（S17）：订阅 Microsoft-Windows-Kernel-Process 的进程创建事件，
//! 追加到 `core::etw::default_log_path()` 指向的 events.jsonl（与消费端共用单一契约）。
//! 设计说明见同目录 DESIGN.md。
//!
//! 运行形态：
//! - `etw-capture.exe`            前台采集（Ctrl+C 停止）
//! - `etw-capture.exe install`    部署到数据目录并注册登录自启计划任务（需管理员）；同时启用 4688 命令行审计
//!   （Process Creation + ProcessCreationIncludeCmdLine_Enabled），常驻轮询 Security 日志把 node/python 进程的**命令行**并入日志
//! - `etw-capture.exe uninstall`  删除计划任务并停掉采集会话（需管理员）
//! - `etw-capture.exe status`     查看任务/进程/日志状态
//! - `etw-capture.exe deep`       深度模式（opt-in spike）：Kernel-File 订阅 site-packages / node_modules 下的文件打开事件，写入 import 事件日志（import 使用证据，噪音大）

use anyhow::{anyhow, bail, Context, Result};
use ferrisetw::parser::Parser;
use ferrisetw::provider::{kernel_providers, Provider};
use ferrisetw::schema_locator::SchemaLocator;
use ferrisetw::trace::{stop_trace_by_name, KernelTrace, TraceTrait, UserTrace};
use ferrisetw::EventRecord;
use orphan_audit_core::etw;
use orphan_audit_core::inventory::strip_exe;
use orphan_audit_core::model::basename;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// ETW 会话名固定；异常退出残留的会话由下次启动先停后建（幂等）。
const TRACE_NAME: &str = "orphan-audit-etw";
/// deep 模式独立的内核会话名（与常驻采集互不影响）。
const DEEP_TRACE_NAME: &str = "orphan-audit-deep";
/// 登录自启计划任务名（install/uninstall/status 共用）。
const TASK_NAME: &str = "orphan-audit-etw-capture";
/// legacy Process provider 用 opcode 区分事件：1=start、2=stop、3=DCStart(rundown)、11=？
/// （Win11 26H2 实测：会话建立时 621 条 opcode 3、20 条 opcode 1、17 条 opcode 2/11；
/// event id 恒为 0，判断进程创建必须看 opcode）。
const EVENT_PROCESS_START_OPCODE: u8 = 1;
/// Microsoft-Windows-Kernel-Process（`logman query providers` 实测 GUID）。
const KERNEL_PROCESS_GUID: &str = "22fb2cd6-0e7b-422b-a0c7-2fad1fd0e716";
/// 启用关键词：进程事件(0x10) + rundown(0x8000)——后者让会话建立时内核先下发
/// 现存进程快照，父名缓存立即预热（用户早已开着的 shell 也能归因）。
const KEYWORD_PROCESS_OR_RUNDOWN: u64 = 0x8010;
/// 4688 轮询间隔（Security 日志查询；wevtutil 每次拉增量，EventRecordID 断点续传）。
/// 查询窗口 120 秒，15 秒轮询仍留有 8 倍重叠余量；5 秒会让采集端自己高频拉起
/// wevtutil/conhost，既增加 CPU，也把自身轮询事件写进 ETW 日志（自污染）。
const POLL_4688_SECS: u64 = 15;
/// 视为「解释器」的进程镜像名——4688 只对这类进程写事件：它们的 binary 名
/// 对包归因无意义（node/python 不对应任何包），必须靠命令行路径归因；其余 exe
/// 的镜像名本身就是命令（Kernel-Process 已覆盖），写两遍只会双计。
const INTERPRETER_IMAGES: &[&str] = &["node.exe", "python.exe", "pythonw.exe"];
/// 采集端明确跳过的系统/输入法宿主：它们不是全局 CLI 包，写进日志只会稀释
/// 有效事件、缩短 64MB 轮转覆盖时长。过滤发生在**落盘前**，父名缓存仍先更新，
/// 因此这些进程作为父进程时，子进程的 parent 归因不受影响。
const NOISE_BINARIES: &[&str] = &["conhost", "wevtutil", "qqpytask", "qqpyusercenter"];

fn should_log_binary(binary: &str) -> bool {
    let lower = binary.trim().to_ascii_lowercase();
    let lower = lower.strip_suffix(".exe").unwrap_or(&lower);
    !NOISE_BINARIES.contains(&lower)
}

/// 内核给的镜像路径可能带 `\??\`、`\SystemRoot\` 或 `\Device\HarddiskVolumeN\`
/// 前缀。前两个可以无依赖地归一化；`\Device\...` 需要 QueryDosDevice 映射，
/// 这里先剥离 `\??\` 保留原样，避免为了一个显示字段引入符号链接查询。
fn normalize_image_path(raw: &str) -> String {
    let s = raw.trim().trim_matches('"');
    let s = s.strip_prefix(r"\??\").unwrap_or(s);
    if let Some(rest) = s.strip_prefix(r"\SystemRoot\") {
        if let Ok(root) = std::env::var("SystemRoot") {
            return format!(r"{}\{}", root.trim_end_matches('\\'), rest);
        }
    }
    s.to_string()
}

/// 从进程令牌读用户 SID。legacy Process 事件只给 SessionId、不给 UserSID
/// （本机 Win11 26H2 实测），所以在事件回调里按 PID 查一次令牌。
/// 权限不足（系统/其他用户进程）返回 None，不编造 SID。
#[cfg(windows)]
fn process_user_sid(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut token = std::ptr::null_mut();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        CloseHandle(process);
        if opened == 0 {
            return None;
        }
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let got = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if got == 0 {
            return None;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut raw: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut raw) == 0 || raw.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *raw.add(len) != 0 {
            len += 1;
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(raw, len));
        LocalFree(raw.cast());
        Some(sid)
    }
}

#[cfg(not(windows))]
fn process_user_sid(_pid: u32) -> Option<String> {
    None
}

/// 进程所属 Windows 会话 ID。4688 事件本身不带 SessionId；事件到达时进程可能
/// 已经退出，查不到就留空，不从父进程或当前会话猜。
#[cfg(windows)]
fn process_session_id(pid: u32) -> Option<u32> {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut session = 0u32;
    let ok = unsafe { ProcessIdToSessionId(pid, &mut session) };
    (ok != 0).then_some(session)
}

#[cfg(not(windows))]
fn process_session_id(_pid: u32) -> Option<u32> {
    None
}

/// 采集回调计数：守护形态没有控制台，`capture.log` 里只有「会话启动」时，
/// 无法区分「内核没给事件」与「给了但每条都被过滤/落盘失败」。这几个计数器
/// 由心跳定期落盘，是这条链路唯一的可观测窗口。
#[derive(Default)]
struct CallbackStats {
    /// 回调总次数（会话给到的每条记录）
    events: AtomicU64,
    /// TDH schema 解析失败（拿不到字段定义，事件内容不可读）
    schema_err: AtomicU64,
    /// schema 可读但不是进程创建事件（退出/rundown 等，只用于维护父名缓存）
    not_start: AtomicU64,
    /// 进程创建事件但没有 ImageName（如 System Idle）
    no_image: AtomicU64,
    /// 命中噪声名单、未落盘的进程事件（conhost/wevtutil/输入法等）
    filtered: AtomicU64,
    /// 成功追加到 events.jsonl
    written: AtomicU64,
}

/// 前台采集参数。GUI 拉起时通过 `--parent-pid` 绑定生命周期：GUI 退出/崩溃后
/// 采集器在 2 秒内自行退出，不留后台孤儿进程。`--stop-file` 供无管理员权限的
/// GUI 优雅停机（GUI 不需要终止高完整性进程）。
#[derive(Debug, Default)]
struct CaptureOptions {
    parent_pid: Option<u32>,
    stop_file: Option<PathBuf>,
    enable_atime: bool,
}

fn parse_capture_options(args: &[String]) -> Result<CaptureOptions> {
    let mut opts = CaptureOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--parent-pid" => {
                let v = args.get(i + 1).context("--parent-pid requires a value")?;
                opts.parent_pid = Some(v.parse().context("--parent-pid must be a number")?);
                i += 2;
            }
            "--stop-file" => {
                let v = args.get(i + 1).context("--stop-file requires a path")?;
                opts.stop_file = Some(PathBuf::from(v));
                i += 2;
            }
            "--enable-atime" => {
                opts.enable_atime = true;
                i += 1;
            }
            other => bail!("unknown argument: {other}"),
        }
    }
    Ok(opts)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // GUI 拉起的采集端由父进程看门狗管理，不要挂到启动它的终端上刷日志。
    let managed = args
        .iter()
        .any(|a| a == "--parent-pid" || a == "--stop-file");
    if !managed {
        attach_console_if_available();
    }
    match args.first().map(String::as_str) {
        Some("install") => return install(),
        Some("uninstall") => return uninstall(),
        Some("status") => return status(),
        Some("deep") => return run_deep(),
        Some("probe") => return probe(),
        Some(other) if other.starts_with('-') => {}
        Some(other) => {
            bail!("unknown subcommand: {other}\nusage: etw-capture.exe [install|uninstall|status|deep|probe] [--parent-pid N] [--stop-file PATH] [--enable-atime]")
        }
        None => {}
    }
    let opts = parse_capture_options(&args)?;
    run_capture(opts)
}

/// GUI 子系统（release）下衔接交互输出：AttachConsole 挂到父进程的控制台，
/// **只补空缺的 std 句柄**。各场景归宿——
/// - 终端直接运行子命令（内核不给 GUI 进程配 std 句柄）→ 挂接后补上 CONOUT$，println 可见；
/// - std 句柄已被父进程布置（管道 / 重定向文件：cargo test、bash 捕获、`> out.txt`）
///   → 句柄有效不抢，输出照原路流向管道/文件（无条件重定向会把输出吞进隐藏控制台，
///   本机 git-bash「隐藏控制台 + 管道」场景实测吞掉过 install 的全部输出）；
/// - 无控制台无管道（计划任务拉起守护）→ 挂接失败，诊断走 capture.log
///   （Rust std 对空句柄的写入是静默丢弃，不会 panic）。
#[cfg(all(windows, not(debug_assertions)))]
fn attach_console_if_available() {
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        STD_OUTPUT_HANDLE,
    };
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return; // 无父控制台（管道/守护场景），或本就有控制台（debug 构建）
        }
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let conout = CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_WRITE,
            std::ptr::null::<SECURITY_ATTRIBUTES>(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if conout == INVALID_HANDLE_VALUE {
            return;
        }
        for (slot, current) in [
            (STD_OUTPUT_HANDLE, GetStdHandle(STD_OUTPUT_HANDLE)),
            (STD_ERROR_HANDLE, GetStdHandle(STD_ERROR_HANDLE)),
        ] {
            if current.is_null() || current == INVALID_HANDLE_VALUE {
                SetStdHandle(slot, conout);
            }
        }
    }
}

/// debug 构建是控制台子系统，输出天然可用。
#[cfg(any(not(windows), debug_assertions))]
fn attach_console_if_available() {}

/// 采集进程（部署名 etw-capture.exe）是否在跑。status 展示复用。
fn capture_running() -> bool {
    run_hidden("tasklist", &["/FI", "IMAGENAME eq etw-capture.exe", "/NH"])
        .map(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .to_ascii_lowercase()
                    .contains("etw-capture.exe")
        })
        .unwrap_or(false)
}

/// 独立安装入口已退役：采集端现在由 GUI 持有生命周期（托盘常驻，GUI 退出即停），
/// 不再注册登录计划任务。保留 `install` 子命令只为打印迁移提示，避免旧脚本
/// 静默地把登录自启重新装回来。
fn install() -> Result<()> {
    bail!(
        "standalone install was retired: launch orphan-audit-gui.exe instead; \
         ETW starts with the GUI and runs in the tray (no logon task)"
    )
}

/// 删除计划任务并停掉采集会话；运行中的采集进程会随会话停止自行退出。
fn uninstall() -> Result<()> {
    if !etw::is_elevated() {
        bail!("uninstall requires administrator privileges; run from an elevated terminal");
    }
    // 先停会话：采集端的事件线程返回时会置停机标志，进程随之退出
    let _ = stop_trace_by_name(TRACE_NAME);
    let out = run_hidden("schtasks", &["/Delete", "/F", "/TN", TASK_NAME])
        .context("running schtasks /Delete")?;
    if out.status.success() {
        println!("Scheduled task '{TASK_NAME}' removed.");
    } else {
        println!("Scheduled task '{TASK_NAME}' not found (nothing to remove).");
    }
    if let Some(log) = etw::default_log_path() {
        println!("Log kept at {}", log.display());
    }
    Ok(())
}

/// 查看常驻化状态：计划任务 / 采集进程 / 事件日志。
fn status() -> Result<()> {
    let installed = run_hidden("schtasks", &["/Query", "/TN", TASK_NAME])
        .map(|o| o.status.success())
        .unwrap_or(false);
    println!(
        "Scheduled task : {}",
        if installed {
            "installed (logon autostart)"
        } else {
            "not installed"
        }
    );
    let running = capture_running();
    println!(
        "Capture process: {}",
        if running { "running" } else { "not running" }
    );
    match etw::default_log_path() {
        Some(log) => match std::fs::metadata(&log) {
            Ok(md) => {
                let modified = md
                    .modified()
                    .map(|t| format!("{t:?}"))
                    .unwrap_or_else(|_| "unknown".into());
                println!(
                    "Event log      : {} ({} bytes, modified {modified})",
                    log.display(),
                    md.len()
                );
            }
            Err(_) => println!("Event log      : {} (not created yet)", log.display()),
        },
        None => println!("Event log      : cannot determine path"),
    }
    Ok(())
}

/// 无窗口运行系统命令并收集输出（CREATE_NO_WINDOW；被 GUI/计划任务拉起时不弹窗）。
fn run_hidden(program: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .creation_flags(orphan_audit_core::inventory::CREATE_NO_WINDOW);
    cmd.output()
}

/// 守护侧诊断：GUI 子系统 + 计划任务拉起时无控制台，这是诊断的唯一去处。
/// 一行一条时间戳记录，写 `<数据目录>/etw/capture.log`（与 events.jsonl 同目录）。
/// 交互运行时诊断同时上 stderr（终端立即可见）。
fn log_diag(msg: &str) {
    use std::io::Write;
    let Some(p) = diag_log_path() else {
        return;
    };
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
    {
        let _ = writeln!(f, "[{}] {msg}", chrono::Utc::now().to_rfc3339());
    }
}

/// 诊断日志路径：默认 `<数据目录>/etw/capture.log`（与 events.jsonl 同目录）；
/// `OA_CAPTURE_LOG` 可重定向（单测隔离生产日志用，先例：import 日志的 OA_IMPORT_LOG）。
fn diag_log_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("OA_CAPTURE_LOG") {
        return Some(PathBuf::from(p));
    }
    etw::default_log_path().map(|mut p| {
        p.set_file_name("capture.log");
        p
    })
}

/// 守护侧诊断的标准出口：stderr（有控制台时可见）+ capture.log（永远落盘）。
fn diag(msg: &str) {
    eprintln!("[etw-capture] {msg}");
    log_diag(msg);
}

/// 单文件日志上限：超过则在启动时轮转。64MB 足够覆盖审计窗口回看
/// （消费端 core::etw::read_etw_log_since 只取 since 窗口内事件）。
const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;

/// 日志超过 max 时轮转：`<log>` 改名为 `<log>.1`（旧 .1 覆盖），随后正常新建追加。
/// 轮转失败（如句柄被占）只警告不中断——继续追加原文件。
fn rotate_log_if_huge(log: &std::path::Path, max: u64) {
    let Ok(md) = std::fs::metadata(log) else {
        return;
    };
    if md.len() < max {
        return;
    }
    let rotated = log.with_extension("jsonl.1");
    let _ = std::fs::remove_file(&rotated);
    match std::fs::rename(log, &rotated) {
        Ok(()) => {
            println!(
                "Log rotated: {} -> {} ({} bytes)",
                log.display(),
                rotated.display(),
                md.len()
            );
            log_diag(&format!(
                "log rotated to {} ({} bytes)",
                rotated.display(),
                md.len()
            ));
        }
        Err(e) => diag(&format!("log rotation failed: {e}")),
    }
}

/// 10 秒连通性探针：回答「这台机器上 ETW 到底给不给事件」。
/// 不看 events.jsonl 猜，直接打印 ferrisetw 收到的事件数、回调命中数与
/// provider/event id 分布——会话里事件在流、回调却为零，就是 provider GUID
/// 不匹配（ferrisetw 按 GUID 严格相等分发回调）。
fn probe() -> Result<()> {
    if !etw::is_elevated() {
        bail!("probe requires administrator privileges; run from an elevated terminal");
    }
    const PROBE_TRACE: &str = "orphan-audit-probe";
    /// 内核 provider 事件在用户会话中改由 SystemTraceProvider 投递时的 GUID。
    const SYSTEM_TRACE_PROVIDER_GUID: &str = "9e814aad-3204-11d2-9a82-006008a86939";
    const PROBE_SECS: u64 = 10;

    let _ = stop_trace_by_name(PROBE_TRACE);
    let stats: Arc<CallbackStats> = Arc::new(CallbackStats::default());
    let dist: Arc<Mutex<HashMap<String, u64>>> = Arc::new(Mutex::new(HashMap::new()));
    let samples: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let on_event = {
        let stats = Arc::clone(&stats);
        let dist = Arc::clone(&dist);
        let samples = Arc::clone(&samples);
        Arc::new(move |record: &EventRecord, locator: &SchemaLocator| {
            stats.events.fetch_add(1, Ordering::Relaxed);
            let key = format!(
                "{:?}/event {}/opcode {}",
                record.provider_id(),
                record.event_id(),
                record.opcode()
            );
            if let Ok(mut d) = dist.lock() {
                *d.entry(key).or_insert(0) += 1;
            }
            match locator.event_schema(record) {
                Ok(schema) => {
                    let parser = Parser::create(record, &schema);
                    for field in ["ImageName", "ImageFileName"] {
                        if let Ok(v) = parser.try_parse::<String>(field) {
                            if let Ok(mut s) = samples.lock() {
                                if s.len() < 12 {
                                    s.push(format!("opcode {} {field}={v}", record.opcode()));
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    stats.schema_err.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
    };
    let cb1 = {
        let f = Arc::clone(&on_event);
        move |r: &EventRecord, l: &SchemaLocator| f(r, l)
    };
    let cb2 = {
        let f = Arc::clone(&on_event);
        move |r: &EventRecord, l: &SchemaLocator| f(r, l)
    };

    let manifest_provider = Provider::by_guid(KERNEL_PROCESS_GUID)
        .any(KEYWORD_PROCESS_OR_RUNDOWN)
        .add_callback(cb1)
        .build();
    let system_provider = Provider::by_guid(SYSTEM_TRACE_PROVIDER_GUID)
        .any(0x10) // EVENT_TRACE_FLAG_PROCESS
        .add_callback(cb2)
        .build();

    let (trace, handle) = UserTrace::new()
        .named(PROBE_TRACE.to_string())
        .enable(manifest_provider)
        .enable(system_provider)
        .start()
        .map_err(|e| anyhow!("failed to start probe session: {e:?}"))?;
    std::thread::spawn(move || {
        let _ = UserTrace::process_from_handle(handle);
    });

    // release 是 GUI 子系统：没有可继承的控制台时 println 静默丢弃，
    // 所以探针结论同时写 capture.log（diag 的唯一落盘出口）。
    let emit = |msg: String| {
        println!("{msg}");
        log_diag(&msg);
    };
    emit(format!(
        "Probe running for {PROBE_SECS}s — start some programs now..."
    ));
    std::thread::sleep(Duration::from_secs(PROBE_SECS));

    let handled = trace.events_handled();
    emit(format!("trace events handled : {handled}"));
    emit(format!(
        "callback invocations : {}",
        stats.events.load(Ordering::Relaxed)
    ));
    emit(format!(
        "schema errors        : {}",
        stats.schema_err.load(Ordering::Relaxed)
    ));
    if let Ok(d) = dist.lock() {
        emit("provider/event distribution:".to_string());
        let mut rows: Vec<_> = d.iter().collect();
        rows.sort_by_key(|(_, v)| std::cmp::Reverse(**v));
        for (k, v) in rows {
            emit(format!("  {k} => {v}"));
        }
    }
    if let Ok(s) = samples.lock() {
        if !s.is_empty() {
            emit("sample image fields:".to_string());
            for line in s.iter() {
                emit(format!("  {line}"));
            }
        }
    }
    let _ = trace.stop();

    // 第二阶段：系统日志器（KernelTrace + legacy kernel provider）。
    // 上面 manifest provider 在用户会话里 0 事件时，内核 provider 仍可经
    // legacy 通道投递（字段名 ImageFileName，provider 为 PROCESS_GUID）。
    let kernel_events_before = stats.events.load(Ordering::Relaxed);
    let kernel_cb = {
        let f = Arc::clone(&on_event);
        move |r: &EventRecord, l: &SchemaLocator| f(r, l)
    };
    let kernel_provider = Provider::kernel(&kernel_providers::PROCESS_PROVIDER)
        .add_callback(kernel_cb)
        .build();
    match KernelTrace::new()
        .named("orphan-audit-probe-k".to_string())
        .enable(kernel_provider)
        .start()
    {
        Ok((ktrace, khandle)) => {
            std::thread::spawn(move || {
                let _ = KernelTrace::process_from_handle(khandle);
            });
            emit("kernel trace started — sampling 8s...".to_string());
            std::thread::sleep(Duration::from_secs(8));
            let after = stats.events.load(Ordering::Relaxed);
            emit(format!(
                "kernel trace events handled: {}",
                ktrace.events_handled()
            ));
            emit(format!(
                "kernel callback invocations: {}",
                after - kernel_events_before
            ));
            if let Ok(d) = dist.lock() {
                let mut rows: Vec<_> = d.iter().collect();
                rows.sort_by_key(|(_, v)| std::cmp::Reverse(**v));
                for (k, v) in rows {
                    emit(format!("  (kernel) {k} => {v}"));
                }
            }
            if let Ok(s) = samples.lock() {
                for line in s.iter() {
                    emit(format!("  (kernel sample) {line}"));
                }
            }
            let _ = ktrace.stop();
        }
        Err(e) => emit(format!("kernel trace failed: {e:?}")),
    }
    Ok(())
}

/// 前台采集（默认形态；GUI 托盘/计划任务启动的也是这个形态）。
fn run_capture(opts: CaptureOptions) -> Result<()> {
    if !etw::is_elevated() {
        bail!("orphan-audit-etw-capture requires administrator privileges; run from an elevated terminal");
    }
    if opts.enable_atime {
        enable_atime();
    }
    // 4688 命令行审计是 node/python 归因的依赖：幂等启用，失败只落诊断日志。
    enable_4688_cmdline();
    let Some(log) = etw::default_log_path() else {
        bail!("cannot determine data directory for events.jsonl");
    };
    rotate_log_if_huge(&log, MAX_LOG_BYTES);
    // 一次打开、批量写入：回调高频路径不再逐事件 open/write/close。
    // 主循环每秒 flush，审计侧最多延迟约 1 秒看到新事件。
    let sink = Arc::new(Mutex::new(etw::EtwAppender::open(&log)?));
    // 停机标志可能来自上一次 GUI 会话；本次启动先清掉，否则采集器会立刻退出。
    if let Some(stop) = opts.stop_file.as_ref() {
        let _ = std::fs::remove_file(stop);
    }
    if let Some(pid_file) = pid_file_path() {
        if let Some(parent) = pid_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&pid_file, std::process::id().to_string());
    }
    // 停掉上次异常退出可能残留的会话（失败说明本来就没有，忽略）
    let _ = stop_trace_by_name(TRACE_NAME);

    println!("Capturing process starts (kernel Process provider)");
    println!("Log: {}", log.display());
    println!("Press Ctrl+C to stop.");
    // 守护形态（计划任务拉起）没有控制台，上面三行没人看见——启动事实落诊断日志
    log_diag(&format!(
        "capture session started (pid {})",
        std::process::id()
    ));

    // PID -> image 缓存：legacy Process 事件只带 ParentId（数字），父名从同一会话
    // 见到的进程解析（opcode 3 的 rundown 让缓存覆盖采集前已启动的进程）。
    let parent_names: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
    // 内核通道写过的 PID（时间戳）：4688 只补解释器命令行，但同一进程两条通道都会看到，
    // 按 PID+时间窗去重，避免 executed 计数翻倍。
    let etw_pids: Arc<Mutex<HashMap<u32, chrono::DateTime<chrono::Utc>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let log: Arc<PathBuf> = Arc::new(log);

    let cb_sink = Arc::clone(&sink);
    let cb_parents = Arc::clone(&parent_names);
    let cb_pids = Arc::clone(&etw_pids);
    let stats: Arc<CallbackStats> = Arc::new(CallbackStats::default());
    let cb_stats = Arc::clone(&stats);
    let callback = move |record: &EventRecord, locator: &SchemaLocator| {
        // 第一条记录单独记一行：能区分「内核从未回调」与「回调了但都失败」
        if cb_stats.events.fetch_add(1, Ordering::Relaxed) == 0 {
            diag(&format!(
                "first event received (provider {:?}, event id {}, opcode {})",
                record.provider_id(),
                record.event_id(),
                record.opcode()
            ));
        }
        let Ok(schema) = locator.event_schema(record) else {
            if cb_stats.schema_err.fetch_add(1, Ordering::Relaxed) == 0 {
                diag(&format!(
                    "event_schema lookup failed (event id {}, provider {:?}) — TDH cannot resolve fields",
                    record.event_id(),
                    record.provider_id()
                ));
            }
            return;
        };
        let parser = Parser::create(record, &schema);
        // legacy Process 事件字段：ProcessId / ParentId / ImageFileName
        let pid = parser
            .try_parse::<u32>("ProcessId")
            .unwrap_or_else(|_| record.process_id());
        // 任意带镜像名的事件都维护缓存；opcode 3 的 rundown 让缓存覆盖采集前已启动的进程。
        // 缓存完整路径（v2 的 parent_image），父进程名字仍从 basename 取。
        if let Ok(image) = parser.try_parse::<String>("ImageFileName") {
            let image = normalize_image_path(&image);
            if let Ok(mut cache) = cb_parents.lock() {
                cache.insert(pid, image);
            }
        }
        // 注意：legacy 通道 event id 恒为 0，进程创建只能看 opcode（1=start）
        if record.opcode() != EVENT_PROCESS_START_OPCODE {
            cb_stats.not_start.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Ok(image_name) = parser.try_parse::<String>("ImageFileName") else {
            cb_stats.no_image.fetch_add(1, Ordering::Relaxed);
            return; // 无镜像名的创建事件（如 System Idle Process）跳过
        };
        let image_name = normalize_image_path(&image_name);
        // legacy Process 事件没有 CommandLine；解释器（node/python）的命令行由 4688 轮询补齐
        let command_line = parser.try_parse::<String>("CommandLine").ok();
        // 字段名在 legacy 内核事件里是 SessionId / UserSID；同时试大小写变体，
        // 避免不同 Windows 版本的 schema 拼写差异导致整列静默为空。
        let session_id = parser
            .try_parse::<u32>("SessionId")
            .or_else(|_| parser.try_parse::<u32>("SessionID"))
            .ok();
        let user_sid_field = parser
            .try_parse::<String>("UserSID")
            .or_else(|_| parser.try_parse::<String>("UserSid"))
            .ok();
        let parent_pid = parser.try_parse::<u32>("ParentId").ok();
        let parent_image = parent_pid.and_then(|ppid| {
            let cache = cb_parents.lock().ok()?;
            cache.get(&ppid).cloned()
        });
        let parent = parent_image.as_deref().map(|img| basename(img).to_string());
        let binary = strip_exe(&image_name).to_string();
        if !should_log_binary(&binary) {
            cb_stats.filtered.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // 事件 schema 没有 UserSID 时，按 PID 查令牌补齐；只对将落盘的构建做，
        // 避免为系统噪声进程反复 OpenProcess。
        let user_sid = user_sid_field.or_else(|| process_user_sid(pid));
        let append_result = cb_sink
            .lock()
            .map_err(|_| anyhow!("event writer lock poisoned"))
            .and_then(|mut sink| {
                sink.append_now_v2(
                    &binary,
                    parent.as_deref(),
                    command_line.as_deref(),
                    Some(pid),
                    parent_pid,
                    Some(&image_name),
                    parent_image.as_deref(),
                    session_id,
                    user_sid.as_deref(),
                )
            });
        match append_result {
            Ok(()) => {
                cb_stats.written.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut pids) = cb_pids.lock() {
                    pids.insert(pid, chrono::Utc::now());
                }
            }
            Err(e) => diag(&format!("append failed: {e:#}")),
        }
    };

    // 采集通道：legacy 内核 Process provider（系统日志器 / KernelTrace）。
    // 为什么不再用 manifest provider（Microsoft-Windows-Kernel-Process + UserTrace）：
    // Win11 26H2 build 26300 实测 EnableTraceEx2 成功、logman 显示会话与 provider 都在、
    // “缓冲区已写入”持续增长，但进程内 process_from_handle 一个事件都收不到
    // （probe 实测 trace_events_handled=0）；同一台机器换系统日志器后 8 秒收到 682 条。
    // 代价：系统日志器全机唯一，WPR 之类同时在跑会冲突；start 失败时状态会明确报错。
    let provider = Provider::kernel(&kernel_providers::PROCESS_PROVIDER)
        .add_callback(callback)
        .build();
    let (trace, handle) = KernelTrace::new()
        .named(TRACE_NAME.to_string())
        .enable(provider)
        .start()
        .map_err(|e| {
            anyhow!("failed to start ETW kernel session (another system logger active?): {e:?}")
        })?;

    // 事件消费是阻塞调用，放后台线程。Ctrl+C 和事件线程本身都能触发停机：
    // 会话被外部停止（如 uninstall 先停会话）时 process_from_handle 返回，
    // 主循环也必须结束，不能只在 Err 分支处理
    let running = Arc::new(AtomicBool::new(true));
    let done = Arc::clone(&running);
    std::thread::spawn(move || {
        if let Err(e) = KernelTrace::process_from_handle(handle) {
            diag(&format!("event processing ended: {e:?}"));
        }
        done.store(false, Ordering::Release);
    });

    let flag = Arc::clone(&running);
    ctrlc::set_handler(move || flag.store(false, Ordering::Release))
        .context("installing Ctrl+C handler")?;

    // 4688 轮询线程：Security 日志的进程创建事件（含命令行）并入同一份日志。
    // 只写解释器类进程（node/python）——它们的镜像名归因不了包，命令行才能；
    // 其余 exe 由 Kernel-Process 事件按镜像名归因，重复写会双计。
    let poll_log = Arc::clone(&log);
    let poll_sink = Arc::clone(&sink);
    let poll_running = Arc::clone(&running);
    let poll_pids = Arc::clone(&etw_pids);
    std::thread::spawn(move || poll_4688_loop(&poll_log, &poll_sink, &poll_running, &poll_pids));

    // 心跳：守护形态下「会话在跑但日志不增长」是最难查的故障。心跳同时记录
    // ferrisetw 自己的 events_handled 与我们的回调计数——前者涨而后者不动，
    // 就是「事件到了但 provider GUID 不匹配」（回调按 GUID 严格相等分发）。
    // 有变化时每 60s 一行，完全静止时每 5 分钟一行，避免空转刷满诊断日志。
    let mut last_handled = trace.events_handled();
    let mut last_events = stats.events.load(Ordering::Relaxed);
    let mut last_beat = std::time::Instant::now();
    let mut last_parent_check = std::time::Instant::now();
    let mut last_flush = std::time::Instant::now();
    let mut idle_ticks = 0u32;

    while running.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(200));
        // 批量写入的可见性边界：审计进程随时可能读日志，最多 1 秒延迟；
        // 同时把低频事件及时落盘，避免“采集在跑但审计看不到最新事件”。
        if last_flush.elapsed() >= Duration::from_secs(1) {
            last_flush = std::time::Instant::now();
            if let Ok(mut sink) = sink.lock() {
                if let Err(e) = sink.flush() {
                    diag(&format!("flush failed: {e:#}"));
                }
            }
        }
        // GUI 退出/Ctrl+C 之外的两种停机路径：无管理员权限的 GUI 写 stop 文件，
        // 或 GUI 进程已消失（parent-pid 看门狗）。检查频率 200ms/2s，退出足够快。
        if opts.stop_file.as_ref().is_some_and(|p| p.exists()) {
            diag("stop file detected — shutting down");
            running.store(false, Ordering::Release);
            break;
        }
        if last_parent_check.elapsed() >= Duration::from_secs(2) {
            last_parent_check = std::time::Instant::now();
            if let Some(ppid) = opts.parent_pid {
                if !is_pid_alive(ppid) {
                    diag(&format!("parent process {ppid} exited — shutting down"));
                    running.store(false, Ordering::Release);
                    break;
                }
            }
        }
        if last_beat.elapsed() < Duration::from_secs(60) {
            continue;
        }
        last_beat = std::time::Instant::now();
        let handled = trace.events_handled();
        let events = stats.events.load(Ordering::Relaxed);
        let changed = handled != last_handled || events != last_events;
        last_handled = handled;
        last_events = events;
        if !changed {
            idle_ticks += 1;
            if idle_ticks < 5 {
                continue;
            }
        }
        idle_ticks = 0;
        diag(&format!(
            "heartbeat: trace_events_handled={} callback_events={} written={} filtered={} schema_err={} not_start={} no_image={}",
            handled,
            events,
            stats.written.load(Ordering::Relaxed),
            stats.filtered.load(Ordering::Relaxed),
            stats.schema_err.load(Ordering::Relaxed),
            stats.not_start.load(Ordering::Relaxed),
            stats.no_image.load(Ordering::Relaxed)
        ));
        if handled > 0 && events == 0 {
            diag(
                "warning: ETW delivered events but no callback matched — provider GUID mismatch \
                 (kernel provider events are rewritten to SystemTraceProvider in user sessions)",
            );
        }
    }
    if let Err(e) = trace.stop() {
        // 会话可能已被外部停止（uninstall 路径），此时视为正常退出
        diag(&format!("session stop: {e:?} (stopped externally?)"));
    }
    // 停机前必须 flush，否则最后 ≤1 秒的事件随 BufWriter drop 丢失。
    if let Ok(mut sink) = sink.lock() {
        if let Err(e) = sink.flush() {
            diag(&format!("final flush failed: {e:#}"));
        }
    }
    println!("Session stopped. Captured events are kept in the log above.");
    log_diag("capture session stopped");
    if let Some(pid_file) = pid_file_path() {
        let _ = std::fs::remove_file(pid_file);
    }
    Ok(())
}

/// `<数据目录>/etw/capture.pid`：GUI 通过它判断采集进程是否还活着。
fn pid_file_path() -> Option<PathBuf> {
    etw::default_log_path().map(|p| p.with_file_name("capture.pid"))
}

/// 进程存在性检查（OpenProcess + STILL_ACTIVE；不依赖 tasklist 的本地化输出）。
#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code);
        let _ = CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

#[cfg(not(windows))]
fn is_pid_alive(_pid: u32) -> bool {
    false
}

/// 默认开启 atime：Windows 的 LastAccess 更新默认关闭，工具把它当作弱兜底
/// 信号；GUI 以管理员身份拉起采集端时顺手打开（值 0 = 用户托管、启用）。
fn enable_atime() {
    if !etw::is_elevated() {
        diag("atime: skipped (not elevated)");
        return;
    }
    let current = run_hidden("fsutil", &["behavior", "query", "disablelastaccess"]);
    if let Ok(out) = &current {
        let text = String::from_utf8_lossy(&out.stdout);
        if text.contains("= 0") {
            diag("atime: already enabled (DisableLastAccess=0)");
            return;
        }
    }
    match run_hidden("fsutil", &["behavior", "set", "disablelastaccess", "0"]) {
        Ok(out) if out.status.success() => {
            diag("atime: enabled (DisableLastAccess=0)");
        }
        Ok(out) => diag(&format!(
            "atime: enable failed (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => diag(&format!("atime: enable failed: {e}")),
    }
}

/// 启用 4688 命令行审计（幂等，需管理员）：
/// 1. auditpol 打开「进程创建」成功审计——**必须用子类 GUID**（
///    {0CCE922B-69AE-11D9-BED3-505054503030}），本地化名字（英/中）随系统语言
///    变化，zh-CN 实测英文名不被解析（2026-11-19）；
/// 2. 注册表 ProcessCreationIncludeCmdLine_Enabled=1——实测本机审计开着但
///    此开关没开，CommandLine 全为空串。
///
/// 失败只警告不中断：策略可能被组策略接管，install 的主流程（ETW 采集）不依赖它。
fn enable_4688_cmdline() {
    let ap = run_hidden(
        "auditpol",
        &["/set", PROCESS_CREATION_SUBCATEGORY, "/success:enable"],
    );
    let rk = write_cmdline_flags();
    match (ap, rk) {
        (Ok(_), Ok(true)) => {
            log_diag("4688 audit: Process Creation enabled with command lines");
        }
        _ => {
            log_diag(
                "4688 audit: not fully enabled (group policy may override); \
                 command-line attribution stays unavailable",
            );
        }
    }
}

/// 「进程创建」审计子类别（GUID 引用，中文系统不认英文名）。
const PROCESS_CREATION_SUBCATEGORY: &str = "/subcategory:{0CCE922B-69AE-11D9-BED3-505054503030}";
/// ProcessCreationIncludeCmdLine_Enabled 的两个候选落点：文档标准路径
/// （Policies\System\Audit）与老路径（Lsa）——各版本/组件读的位置不一，
/// 双写最稳。该值在本机实测会被环境回写删除（poll_4688_loop 周期自愈兜底）。
const CMDLINE_FLAG_KEYS: [&str; 2] = [
    r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\Audit",
    r"HKLM\SYSTEM\CurrentControlSet\Control\Lsa",
];
/// 命令行标志自愈周期（秒）。
const FLAG_REASSERT_SECS: u64 = 600; // 周期核对，见 reassert_cmdline_flags_if_missing

/// 把两个落点的 ProcessCreationIncludeCmdLine_Enabled 全部写成 1。
/// 返回是否全部成功（只用作 install 的成败汇总）。
fn write_cmdline_flags() -> Result<bool> {
    let mut all_ok = true;
    for key in CMDLINE_FLAG_KEYS {
        let out = run_hidden(
            "reg",
            &[
                "add",
                key,
                "/v",
                "ProcessCreationIncludeCmdLine_Enabled",
                "/t",
                "REG_DWORD",
                "/d",
                "1",
                "/f",
            ],
        )?;
        all_ok &= out.status.success();
    }
    Ok(all_ok)
}

/// 标志自愈：任一落点缺失/不为 1 就重写全部。环境回写删除是实测行为
/// （2026-11-19，数分钟内值消失、事件命令行随之变空）——静默失灵比
/// 启用失败更糟，轮询循环周期性兜底。
fn reassert_cmdline_flags_if_missing() {
    let flag_present = |key: &str| {
        run_hidden(
            "reg",
            &["query", key, "/v", "ProcessCreationIncludeCmdLine_Enabled"],
        )
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("0x1"))
        .unwrap_or(false)
    };
    let missing = CMDLINE_FLAG_KEYS.iter().any(|key| !flag_present(key));
    if missing {
        let _ = write_cmdline_flags();
        diag("4688 cmdline flag was missing; re-asserted");
    }
}

/// Security 日志里一条 4688 事件的最小字段集。
#[derive(Debug, Clone, PartialEq)]
struct Sec4688 {
    record_id: u64,
    ts: String,
    exe: String,
    parent: Option<String>,
    cmd: Option<String>,
    /// 新进程 PID（十六进制文本 `0x…`）；用于与内核通道去重。
    pid: Option<u32>,
    /// 创建者 PID（4688 的 `ProcessId`）；补 `ppid`。
    ppid: Option<u32>,
    /// 发起创建的用户 SID（4688 的 `SubjectUserSid`）。
    user_sid: Option<String>,
}

/// 事件 SystemTime（rfc3339，含 7 位小数秒）→ Utc；解析失败回退当前时间
/// （宁可时间略晚也不丢事件）。4688 落盘必须用事件时间而非采集时间：
/// 轮询延迟推后的 ts 会直接影响消费端的判定窗口过滤与 last_seen 展示。
fn parse_4688_ts(ts: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| d.with_timezone(&chrono::Utc))
        .unwrap_or_else(|_| chrono::Utc::now())
}

/// 同一 PID 已由内核通道落盘、且两通道时间相差 ≤120s：4688 视为重复。
/// 4688 的 SystemTime 是事件时间，内核通道用落盘时间，两者通常差 <1s。
fn etw_logged_same_process(
    pids: &Mutex<HashMap<u32, chrono::DateTime<chrono::Utc>>>,
    pid: Option<u32>,
    ts: &chrono::DateTime<chrono::Utc>,
) -> bool {
    let Some(pid) = pid else {
        return false;
    };
    let Ok(map) = pids.lock() else {
        return false;
    };
    map.get(&pid)
        .map(|seen| (*ts - *seen).num_seconds().abs() <= 120)
        .unwrap_or(false)
}

/// 4688 轮询主循环：EventRecordID 断点续传（状态存 `<log>.4688.state`），
/// 每 `POLL_4688_SECS` 秒拉一次增量，只写解释器类进程事件。查询/解析失败
/// 静默重试（下一轮）。命令行注册表标志每 FLAG_REASSERT_SECS 核对一次，
/// 被环境回写删除则重写。
fn poll_4688_loop(
    log: &Path,
    sink: &Arc<Mutex<etw::EtwAppender>>,
    running: &AtomicBool,
    etw_pids: &Mutex<HashMap<u32, chrono::DateTime<chrono::Utc>>>,
) {
    let state_path = log.with_extension("jsonl.4688.state");
    let mut last_record: u64 = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    // install 刚写过标志，首个自愈周期从 now 起算
    let mut last_flag_check = std::time::Instant::now();
    while running.load(Ordering::Acquire) {
        if last_flag_check.elapsed().as_secs() >= FLAG_REASSERT_SECS {
            last_flag_check = std::time::Instant::now();
            reassert_cmdline_flags_if_missing();
        }
        // 去重表只保留 15 分钟内的 PID：PID 会复用，旧条目会误杀后续真实事件
        if let Ok(mut pids) = etw_pids.lock() {
            pids.retain(|_, ts| (chrono::Utc::now() - *ts).num_minutes() < 15);
        }
        if let Ok(xml) = query_4688_xml() {
            let mut max_seen = last_record;
            for ev in parse_4688_xml(&xml) {
                if ev.record_id <= last_record {
                    continue;
                }
                max_seen = max_seen.max(ev.record_id);
                if is_interpreter_image(&ev.exe) {
                    let event_ts = parse_4688_ts(&ev.ts);
                    if etw_logged_same_process(etw_pids, ev.pid, &event_ts) {
                        continue; // 内核通道已记录同一进程（含命令行），不重复写
                    }
                    let binary = strip_exe(&ev.exe).to_string();
                    // 4688 自带 SubjectUserSid；会话号按 PID 查，进程已退出则留空。
                    // 事件里的 SID 优先，避免为每个解释器进程再开一次令牌。
                    let session_id = ev.pid.and_then(process_session_id);
                    let user_sid = ev
                        .user_sid
                        .clone()
                        .or_else(|| ev.pid.and_then(process_user_sid));
                    let result = sink
                        .lock()
                        .map_err(|_| anyhow!("event writer lock poisoned"))
                        .and_then(|mut sink| {
                            sink.append_at_v2(
                                &binary,
                                ev.parent.as_deref(),
                                ev.cmd.as_deref(),
                                event_ts,
                                ev.pid,
                                ev.ppid,
                                Some(&ev.exe),
                                None,
                                session_id,
                                user_sid.as_deref(),
                            )
                        });
                    if let Err(e) = result {
                        diag(&format!("4688 append failed: {e:#}"));
                    }
                }
            }
            if max_seen > last_record {
                last_record = max_seen;
                let _ = std::fs::write(&state_path, last_record.to_string());
            }
            // 轮询批次结束立刻 flush：4688 事件来自 Security 日志，频率远低于
            // 内核回调；不等主循环 1 秒冲洗，审计侧能更快看到命令行归因。
            if let Ok(mut sink) = sink.lock() {
                if let Err(e) = sink.flush() {
                    diag(&format!("4688 flush failed: {e:#}"));
                }
            }
        }
        // 可中断的 sleep：置停机标志后 ≤200ms 内退出
        for _ in 0..(POLL_4688_SECS * 5) {
            if !running.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// 查询最近 2 分钟内（重叠窗口，靠 record_id 去重）的 4688 事件 XML。
/// 直接 spawn wevtutil，不走 cmd /c 包装：Rust 参数拼接按 MSVCRT 规则把内部
/// 引号写成 `\"`，cmd 不认这个转义、把含空格的 XPath 拆成多个参数（实测
/// rc=87 "Too many arguments"）。/uni:true 强制 Unicode（UTF-16LE）输出，
/// 绕开「重定向下 wevtutil 用控制台代码页（中文系统 GBK）」的乱码问题。
fn query_4688_xml() -> Result<String> {
    use std::os::windows::process::CommandExt;
    let query = "/q:*[System[(EventID=4688) and TimeCreated[timediff(@SystemTime) <= 120000]]]";
    // /c:2000：单轮上限。突发超过上限时，旧于断点的溢出事件永久丢失
    // （/rd:true 最新优先 + record_id 断点取 max——下一轮直接跳到更新的断点）；
    // 常态负载每轮个位数，2000 已是充足余量。
    let mut cmd = std::process::Command::new("wevtutil");
    cmd.args([
        "qe",
        "Security",
        query,
        "/c:2000",
        "/rd:true",
        "/f:xml",
        "/uni:true",
    ])
    .creation_flags(orphan_audit_core::inventory::CREATE_NO_WINDOW);
    let out = cmd.output()?;
    if !out.status.success() {
        bail!(
            "wevtutil failed: {}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
    }
    Ok(decode_utf16_bom(&out.stdout))
}

/// 解码 wevtutil /uni:true 的输出：FF FE BOM 开头的 UTF-16LE；其余按 UTF-8 兜底。
fn decode_utf16_bom(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// 解析 wevtutil 输出（一串 <Event>…</Event>，纯函数便于单测）。
/// 4688 的 PID 字段是十六进制文本（可能带 `0x`），统一按 16 进制解析。
fn parse_hex_pid(s: &str) -> Option<u32> {
    u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

/// 只提取归因所需字段；缺 NewProcessName / EventRecordID 的事件跳过。
fn parse_4688_xml(xml: &str) -> Vec<Sec4688> {
    let mut out = Vec::new();
    for ev in xml.split("<Event ").skip(1) {
        let Some((_, body)) = ev.split_once('>') else {
            continue;
        };
        let Some(record_id) = xml_tag(body, "EventRecordID").and_then(|v| v.parse().ok()) else {
            continue;
        };
        let Some(exe) = xml_data(body, "NewProcessName") else {
            continue;
        };
        let ts = xml_attr(body, "TimeCreated", "SystemTime").unwrap_or_default();
        out.push(Sec4688 {
            record_id,
            ts,
            exe,
            parent: xml_data(body, "ParentProcessName"),
            cmd: xml_data(body, "CommandLine").filter(|s| !s.is_empty()),
            // 4688 真实字段名是 NewProcessId（小写 d）；旧写法兼容大小写变体
            pid: xml_data(body, "NewProcessId")
                .or_else(|| xml_data(body, "NewProcessID"))
                .and_then(|s| parse_hex_pid(&s)),
            ppid: xml_data(body, "ProcessId").and_then(|s| parse_hex_pid(&s)),
            user_sid: xml_data(body, "SubjectUserSid").filter(|s| !s.is_empty()),
        });
    }
    out
}

/// 提取 <Tag>value</Tag>（找首个出现；值内可含转义）。
fn xml_tag(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&format!("</{tag}>"))? + start;
    Some(xml_unescape(&body[start..end]))
}

/// 提取 <Data Name='Name'>value</Data>。
fn xml_data(body: &str, name: &str) -> Option<String> {
    let marker = format!("Name='{name}'>");
    let start = body.find(&marker)? + marker.len();
    let end = body[start..].find("</Data>")? + start;
    Some(xml_unescape(&body[start..end]))
}

/// 提取 <Tag Attr='value' …> 形态的属性值。
fn xml_attr(body: &str, tag: &str, attr: &str) -> Option<String> {
    let open = format!("<{tag} ");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find('>')? + start;
    let marker = format!("{attr}='");
    let at = body[start..end].find(&marker)? + start + marker.len();
    let close = body[at..].find('\'')? + at;
    Some(body[at..close].to_string())
}

/// XML 最小反转义（命令行里常见这四个实体）。
fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// 镜像名是否为解释器（不区分大小写；4688 只写这类进程）。
fn is_interpreter_image(exe: &str) -> bool {
    let name = basename(exe).to_ascii_lowercase();
    INTERPRETER_IMAGES.contains(&name.as_str())
}

/// 深度模式（opt-in spike）：Kernel-File 订阅，把 site-packages / node_modules
/// 下的文件打开事件归因成包写入 import 事件日志。内核无路径过滤，事件洪流
/// 由本进程用户态丢弃——CPU 代价可感知，只在前台手动短时运行。
fn run_deep() -> Result<()> {
    if !etw::is_elevated() {
        bail!("deep mode requires administrator privileges");
    }
    let Some(ilog) = orphan_audit_core::imports::default_import_log_path() else {
        bail!("cannot determine data directory for import events");
    };
    // 只清 deep 自己的残留会话（强杀进程会遗留）；不能动常驻采集的 TRACE_NAME
    let _ = stop_trace_by_name(DEEP_TRACE_NAME);
    println!("Deep capture: file opens under site-packages / node_modules");
    println!("Import log: {}", ilog.display());
    println!("Press Ctrl+C to stop.");

    // 实测（Win11 26100 / ferrisetw 1.2）：FILE_IO_INIT 下路径在 Create
    //（opcode 64）事件里叫 **OpenPath** 而非 FileName；Cleanup/Close/QueryInfo
    // 的属性表没有路径。只处理 Create 即可，其余事件直接丢弃。
    // 每包每进程只记一次（与 import 钩子语义一致）：一次 import 会触发同一包
    // 上百次文件打开，不去重会把日志写爆（实测 11 秒 6500 行）。
    let seen = std::sync::Mutex::new(std::collections::HashSet::new());
    let provider = Provider::kernel(&kernel_providers::FILE_INIT_IO_PROVIDER)
        .add_callback(move |record: &EventRecord, locator: &SchemaLocator| {
            if record.opcode() != 64 {
                return; // 非 Create：不带路径
            }
            let Ok(schema) = locator.event_schema(record) else {
                return;
            };
            let parser = Parser::create(record, &schema);
            let Ok(file) = parser.try_parse::<String>("OpenPath") else {
                return;
            };
            let Some(pkg) = package_from_watched_path(&file) else {
                return;
            };
            let first = seen
                .lock()
                .map(|mut s| s.insert(pkg.clone()))
                .unwrap_or(false);
            if first {
                if let Err(e) = orphan_audit_core::imports::append_import_event(&ilog, &pkg, "file")
                {
                    diag(&format!("import append failed: {e:#}"));
                }
            }
        })
        .build();
    let (trace, handle) = KernelTrace::new()
        .named(DEEP_TRACE_NAME.to_string())
        .enable(provider)
        .start()
        .map_err(|e| anyhow!("failed to start kernel trace: {e:?}"))?;

    let running = Arc::new(AtomicBool::new(true));
    let done = Arc::clone(&running);
    std::thread::spawn(move || {
        if let Err(e) = UserTrace::process_from_handle(handle) {
            diag(&format!("event processing ended: {e:?}"));
        }
        done.store(false, Ordering::Release);
    });
    let flag = Arc::clone(&running);
    ctrlc::set_handler(move || flag.store(false, Ordering::Release))
        .context("installing Ctrl+C handler")?;
    while running.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = trace.stop();
    println!("Deep capture stopped.");
    Ok(())
}

/// 从被监视路径提取包名：site-packages 的下一段（顶层包/模块）或
/// node_modules 的下一段（scoped 取两段）；再过滤掉非包段——
/// `.dist-info` / `.egg-info`（pip 装卸与元数据扫描也会打开，不能算使用）、
/// `__pycache__`、`.pth`（解释器启动即扫描）与 TSD 隔离副本（`.IPGSD` /
/// 点前缀）。不匹配返回 None。
fn package_from_watched_path(path: &str) -> Option<String> {
    let norm = path.replace('\\', "/").to_ascii_lowercase();
    for marker in ["site-packages/", "node_modules/"] {
        if let Some(pos) = norm.find(marker) {
            let rest = &path.replace('\\', "/")[pos + marker.len()..];
            let mut segs = rest.split('/');
            let first = segs.next()?;
            if is_non_package_segment(first) {
                continue;
            }
            if first.starts_with('@') {
                let second = segs.next()?;
                if is_non_package_segment(second) {
                    continue;
                }
                return Some(format!("{first}/{second}"));
            }
            return Some(first.to_string());
        }
    }
    None
}

/// 段是否为非包内容（详见 package_from_watched_path 文档）。
fn is_non_package_segment(seg: &str) -> bool {
    let s = seg.to_ascii_lowercase();
    s.is_empty()
        || s.starts_with('.')
        || s == "__pycache__"
        || s.ends_with(".dist-info")
        || s.ends_with(".egg-info")
        || s.ends_with(".pth")
        || s.ends_with(".ipgsd")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_path_normalization_strips_nt_prefixes() {
        assert_eq!(
            normalize_image_path(r"\??\C:\Tools\uv.exe"),
            r"C:\Tools\uv.exe"
        );
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        assert_eq!(
            normalize_image_path(r"\SystemRoot\System32\cmd.exe"),
            format!(r"{}\System32\cmd.exe", root.trim_end_matches('\\'))
        );
        assert_eq!(normalize_image_path(r"C:\Tools\a.exe"), r"C:\Tools\a.exe");
    }

    #[test]
    fn current_process_user_sid_is_readable() {
        let sid = process_user_sid(std::process::id()).expect("own process token must be readable");
        assert!(sid.starts_with("S-1-"), "unexpected SID: {sid}");
    }

    #[test]
    fn current_process_session_id_is_readable() {
        let session = process_session_id(std::process::id()).expect("own process session");
        assert!(session < 1000, "unexpected session: {session}");
    }

    #[test]
    fn etw_pid_dedup_only_matches_same_pid_within_window() {
        let now = chrono::Utc::now();
        let mut seen = HashMap::new();
        seen.insert(42u32, now);
        let pids = Mutex::new(seen);
        assert!(etw_logged_same_process(&pids, Some(42), &now));
        assert!(!etw_logged_same_process(&pids, Some(43), &now));
        assert!(!etw_logged_same_process(&pids, None, &now));
        // 超过 120s 时间窗：PID 复用，4688 应照常落盘
        let later = now + chrono::Duration::minutes(5);
        assert!(!etw_logged_same_process(&pids, Some(42), &later));
    }

    #[test]
    fn parse_4688_xml_extracts_fields_and_skips_empty_cmd() {
        let xml = "<Event xmlns='x'><System><EventRecordID>731443</EventRecordID>\
<TimeCreated SystemTime='2026-11-18T01:56:08.6970590Z'/></System><EventData>\
<Data Name='NewProcessName'>C:\\Program Files\\nodejs\\node.exe</Data>\
<Data Name='CommandLine'>node C:\\npm\\node_modules\\firecrawl-cli\\bin\\x.js --</Data>\
<Data Name='ParentProcessName'>C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe</Data>\
<Data Name='NewProcessId'>0x1a2b</Data>\
<Data Name='ProcessId'>0x00f0</Data>\
<Data Name='SubjectUserSid'>S-1-5-21-1</Data>\
</EventData></Event><Event xmlns='x'><System><EventRecordID>731444</EventRecordID>\
<TimeCreated SystemTime='2026-11-18T01:56:09Z'/></System><EventData>\
<Data Name='NewProcessName'>C:\\Windows\\System32\\lsass.exe</Data>\
<Data Name='CommandLine'></Data></EventData></Event>";
        let evs = parse_4688_xml(xml);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].record_id, 731443);
        assert_eq!(evs[0].exe, r"C:\Program Files\nodejs\node.exe");
        assert_eq!(evs[0].pid, Some(0x1a2b));
        assert_eq!(evs[0].ppid, Some(0x00f0));
        assert_eq!(evs[0].user_sid.as_deref(), Some("S-1-5-21-1"));
        assert_eq!(
            evs[0].cmd.as_deref(),
            Some(r"node C:\npm\node_modules\firecrawl-cli\bin\x.js --")
        );
        assert!(evs[0]
            .parent
            .as_deref()
            .is_some_and(|p| p.ends_with("powershell.exe")));
        // 空命令行归一成 None（真实机器 CommandLine 常为空串）
        assert_eq!(evs[1].cmd, None);
    }

    #[test]
    fn noise_filter_is_case_insensitive_and_keeps_package_binaries() {
        assert!(!should_log_binary("conhost"));
        assert!(!should_log_binary("CONHOST.EXE"));
        assert!(!should_log_binary("wevtutil"));
        assert!(!should_log_binary("QQPYTask"));
        // 真实全局工具/解释器不能被误滤
        assert!(should_log_binary("cargo-binstall"));
        assert!(should_log_binary("python"));
        assert!(should_log_binary("node"));
        assert!(should_log_binary("rg"));
    }

    #[test]
    fn interpreter_filter_and_unescape() {
        assert!(is_interpreter_image(r"C:\Program Files\nodejs\node.exe"));
        assert!(is_interpreter_image(r"C:\py\python.EXE"));
        assert!(!is_interpreter_image(r"C:\Windows\System32\lsass.exe"));
        assert_eq!(
            xml_unescape("a &quot;b&quot; &amp; &lt;x&gt;"),
            "a \"b\" & <x>"
        );
    }

    #[test]
    fn decode_utf16_bom_handles_unicode_and_fallback() {
        // BOM + UTF-16LE（含中文，模拟 /uni:true 输出）
        let mut b = vec![0xFF, 0xFE];
        for u in "<Event>".encode_utf16() {
            b.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_utf16_bom(&b), "<Event>");
        // 无 BOM → UTF-8 兜底
        assert_eq!(decode_utf16_bom(b"<Event>"), "<Event>");
    }

    #[test]
    fn watched_path_extracts_package_names() {
        assert_eq!(
            package_from_watched_path(r"C:\npm\node_modules\firecrawl-cli\bin\x.js"),
            Some("firecrawl-cli".into())
        );
        assert_eq!(
            package_from_watched_path(r"C:\npm\node_modules\@jackwener\opencli\dist\run.js"),
            Some("@jackwener/opencli".into())
        );
        assert_eq!(
            package_from_watched_path(r"C:\py\Lib\site-packages\pymupdf\__init__.py"),
            Some("pymupdf".into())
        );
        // 用户级 site-packages 一样命中
        assert_eq!(
            package_from_watched_path(
                r"C:\Users\u\AppData\Roaming\Python\Python313\site-packages\mcp\server.py"
            ),
            Some("mcp".into())
        );
        assert_eq!(package_from_watched_path(r"C:\Windows\notepad.exe"), None);
        // 非包段过滤：dist-info / __pycache__ / .pth / TSD 隔离副本不算使用
        assert_eq!(
            package_from_watched_path(r"C:\py\Lib\site-packages\aiohttp-3.14.1.dist-info\METADATA"),
            None
        );
        assert_eq!(
            package_from_watched_path(r"C:\py\Lib\site-packages\__pycache__\mcp.cpython-313.pyc"),
            None
        );
        assert_eq!(
            package_from_watched_path(r"C:\py\Lib\site-packages\djlint.pth"),
            None
        );
        assert_eq!(
            package_from_watched_path(r"C:\py\Lib\site-packages\_cffi_backend.pyd.IPGSD\copy.bin"),
            None
        );
    }

    #[test]
    fn sec4688_ts_parses_with_fallback() {
        // wevtutil 实测形态：7 位小数秒的 rfc3339
        let t = parse_4688_ts("2026-11-18T01:56:08.6970590Z");
        let expect = chrono::NaiveDate::from_ymd_opt(2026, 11, 18)
            .unwrap()
            .and_hms_micro_opt(1, 56, 8, 697059)
            .unwrap()
            .and_utc();
        assert_eq!(t, expect);
        // 非法串回退 now（不 panic，值落在当前时刻附近）
        let now = chrono::Utc::now();
        let fb = parse_4688_ts("not-a-time");
        assert!((fb - now).num_seconds().abs() < 60);
        // 空串（解析期无 SystemTime 属性的事件）同样安全回退
        let fb2 = parse_4688_ts("");
        assert!((fb2 - now).num_seconds().abs() < 60);
    }

    #[test]
    fn rotate_log_if_huge_rotates_only_over_limit() {
        let dir = std::env::temp_dir().join(format!("oa_rot_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 诊断落盘重定向到临时目录：单测不得污染生产 capture.log
        std::env::set_var("OA_CAPTURE_LOG", dir.join("capture.log"));
        let p = dir.join("events.jsonl");
        std::fs::write(&p, "abc").unwrap();
        // 小于阈值：不动
        rotate_log_if_huge(&p, 1024);
        assert!(p.exists());
        assert!(!dir.join("events.jsonl.1").exists());
        // 超过阈值：轮转为 .1，且旧 .1 被覆盖
        std::fs::write(dir.join("events.jsonl.1"), "stale").unwrap();
        rotate_log_if_huge(&p, 1);
        assert!(!p.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("events.jsonl.1")).unwrap(),
            "abc"
        );
        // 轮转成功的同时诊断已落盘（经 OA_CAPTURE_LOG 重定向到临时目录）
        let diag = std::fs::read_to_string(dir.join("capture.log")).unwrap();
        assert!(diag.contains("log rotated"));
        // 不存在的文件：静默返回
        rotate_log_if_huge(&dir.join("nope.jsonl"), 1);
        std::env::remove_var("OA_CAPTURE_LOG");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
