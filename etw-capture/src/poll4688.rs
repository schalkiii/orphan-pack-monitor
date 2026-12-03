//! 4688 命令行审计：启用策略、轮询 Security 日志、解析并写入解释器事件。

use anyhow::{anyhow, bail, Result};
use orphan_audit_core::etw;
use orphan_audit_core::inventory::strip_exe;
use orphan_audit_core::model::basename;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::diagnostics::{diag, log_diag, run_hidden};
use super::{process_session_id, process_user_sid};

/// 4688 轮询间隔（Security 日志查询；wevtutil 每次拉增量，EventRecordID 断点续传）。
/// 查询窗口 120 秒，15 秒轮询仍留有 8 倍重叠余量；5 秒会让采集端自己高频拉起
/// wevtutil/conhost，既增加 CPU，也把自身轮询事件写进 ETW 日志（自污染）。
const POLL_4688_SECS: u64 = 15;
/// 视为「解释器」的进程镜像名——4688 只对这类进程写事件：它们的 binary 名
/// 对包归因无意义（node/python 不对应任何包），必须靠命令行路径归因；其余 exe
/// 的镜像名本身就是命令（Kernel-Process 已覆盖），写两遍只会双计。
const INTERPRETER_IMAGES: &[&str] = &["node.exe", "python.exe", "pythonw.exe"];

/// 启用 4688 命令行审计（幂等，需管理员）：
/// 1. auditpol 打开「进程创建」成功审计——**必须用子类 GUID**（
///    {0CCE922B-69AE-11D9-BED3-505054503030}），本地化名字（英/中）随系统语言
///    变化，zh-CN 实测英文名不被解析（2026-11-19）；
/// 2. 注册表 ProcessCreationIncludeCmdLine_Enabled=1——实测本机审计开着但
///    此开关没开，CommandLine 全为空串。
///
/// 失败只警告不中断：策略可能被组策略接管，install 的主流程（ETW 采集）不依赖它。
pub(super) fn enable_4688_cmdline() {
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
pub(super) struct Sec4688 {
    pub(super) record_id: u64,
    pub(super) ts: String,
    pub(super) exe: String,
    pub(super) parent: Option<String>,
    pub(super) cmd: Option<String>,
    /// 新进程 PID（十六进制文本 `0x…`）；用于与内核通道去重。
    pub(super) pid: Option<u32>,
    /// 创建者 PID（4688 的 `ProcessId`）；补 `ppid`。
    pub(super) ppid: Option<u32>,
    /// 发起创建的用户 SID（4688 的 `SubjectUserSid`）。
    pub(super) user_sid: Option<String>,
}

/// 事件 SystemTime（rfc3339，含 7 位小数秒）→ Utc；解析失败回退当前时间
/// （宁可时间略晚也不丢事件）。4688 落盘必须用事件时间而非采集时间：
/// 轮询延迟推后的 ts 会直接影响消费端的判定窗口过滤与 last_seen 展示。
pub(super) fn parse_4688_ts(ts: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| d.with_timezone(&chrono::Utc))
        .unwrap_or_else(|_| chrono::Utc::now())
}

/// 同一 PID 已由内核通道落盘、且两通道时间相差 ≤120s：4688 视为重复。
/// 4688 的 SystemTime 是事件时间，内核通道用落盘时间，两者通常差 <1s。
pub(super) fn etw_logged_same_process(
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
pub(super) fn poll_4688_loop(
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
pub(super) fn decode_utf16_bom(bytes: &[u8]) -> String {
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
pub(super) fn parse_4688_xml(xml: &str) -> Vec<Sec4688> {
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
pub(super) fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// 镜像名是否为解释器（不区分大小写；4688 只写这类进程）。
pub(super) fn is_interpreter_image(exe: &str) -> bool {
    let name = basename(exe).to_ascii_lowercase();
    INTERPRETER_IMAGES.contains(&name.as_str())
}
