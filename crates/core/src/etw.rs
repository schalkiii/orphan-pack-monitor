//! 后台执行追踪：Windows 用 ETW（Event Tracing for Windows）精确捕获进程启动。
//!
//! 这是本项目相较竞品的核心信号优势：
//! - atime 只能证明「跑过」，无法归因谁运行、运行几次
//! - shell 历史会被脚本 / CI / coding agent 绕过
//! - ETW 直接监听内核进程创建事件，含父进程、时间戳、精确计数
//!   （命令行字段在较新 Windows 构建已从该事件移除，见 etw-capture/DESIGN.md）
//!
//! 权限：Microsoft-Windows-Kernel-Process provider 通常需要管理员权限。
//! 无权限时追踪器返回不可用状态，上层自动降级到 atime + 历史并在报告中明示。
//!
//! 实现现状：本模块是事件日志的**消费端**（读取外部采集器写入的 JSONL），
//! 不自带 ETW session / 守护进程；采集器见仓库根 `etw-capture/`（S17 已交付）。

use crate::model::{SignalSource, UsageEvent};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// 追踪器状态，供 UI 展示（是否降级及原因）。采集到的量级等数据
/// 不在此维护（曾有 events_captured/uptime_secs 字段，全程无消费方且
/// 迫使 probe_status 全量解析日志，已删）。
#[derive(Debug, Clone, PartialEq)]
pub struct TrackerStatus {
    pub available: bool,
    pub reason: Option<String>,
}

impl Default for TrackerStatus {
    fn default() -> Self {
        Self {
            available: false,
            reason: Some("not started".into()),
        }
    }
}

/// 一次 ETW 日志读取的统计（供审计层显式报告损坏行，不静默吞数据）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EtwReadStats {
    /// 非空行总数。
    pub lines: usize,
    /// JSON 无法解析的行数（崩溃半截行 / schema 漂移）。
    pub malformed: usize,
    /// `ts` 缺失或无法按 RFC3339 解析的行数。
    pub invalid_timestamp: usize,
    /// 合法但早于 `since`、按窗口剔除的行数。
    pub outside_window: usize,
}

/// 带统计的 ETW 日志读取结果。
#[derive(Debug, Clone, PartialEq)]
pub struct EtwRead {
    pub events: Vec<UsageEvent>,
    pub stats: EtwReadStats,
}

/// 一行 ETW JSONL 的强类型视图。字段用 `String` 而不是 `&str`：命令行里
/// 含大量转义（`\n`、`\"`、Windows 路径），serde_json 无法把带转义的 JSON
/// 字符串借用成 `&str`；强类型仍比 `serde_json::Value` 的整棵对象树轻。
#[derive(Debug, Deserialize)]
struct EtwRecord {
    binary: String,
    /// 缺失时按空串处理，由调用方计为 invalid_timestamp，绝不用当前时间伪造。
    #[serde(default)]
    ts: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    cmd: Option<String>,
    /// v2 字段；旧日志缺失按 None。
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    ppid: Option<u32>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    parent_image: Option<String>,
    #[serde(default)]
    session_id: Option<u32>,
    #[serde(default)]
    user_sid: Option<String>,
}

/// 从落盘的文件读取 ETW 采集到的 UsageEvent（不过滤时间）。
/// 守护进程把每条进程创建写成一行 JSONL，避免跨进程共享内存复杂度。
/// 格式：{"binary":"rg","ts":"2026-11-18T00:00:00Z","parent":"pwsh.exe","cmd":"rg foo"}
pub fn read_etw_log(path: &Path) -> anyhow::Result<Vec<UsageEvent>> {
    read_etw_log_since(path, None)
}

/// 带窗口过滤的日志读取：只保留 `ts >= since` 的事件（None = 不过滤）。
/// 常驻采集（etw-capture install）后日志无限增长，而窗口外 ETW 事件对判定
/// 无用（indirect 要求窗口内执行），审计只需取 since 窗口内事件。
///
/// 实现边界：逐行流式读取，不把整份日志读成 String；`ts` 缺失/损坏的行
/// 直接跳过并计数，**不用 Utc::now() 兜底**——否则半截日志行会被误当成
/// “刚刚执行”，把长期未用包救成 indirect。窗口外行在构造 UsageEvent 前
/// 就剔除，避免为无用行分配 parent/cmd。
pub fn read_etw_log_since_report(
    path: &Path,
    since: Option<DateTime<Utc>>,
) -> anyhow::Result<EtwRead> {
    if !path.exists() {
        return Ok(EtwRead {
            events: Vec::new(),
            stats: EtwReadStats::default(),
        });
    }
    let file = std::fs::File::open(path)?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    let mut stats = EtwReadStats::default();
    for line in reader.lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        stats.lines += 1;
        let record = match serde_json::from_str::<EtwRecord>(line) {
            Ok(record) => record,
            Err(_) => {
                stats.malformed += 1;
                continue;
            }
        };
        if record.binary.is_empty() {
            stats.malformed += 1;
            continue;
        }
        let ts = match DateTime::parse_from_rfc3339(&record.ts) {
            Ok(ts) => ts.with_timezone(&Utc),
            Err(_) => {
                stats.invalid_timestamp += 1;
                continue;
            }
        };
        if since.is_some_and(|s| ts < s) {
            stats.outside_window += 1;
            continue;
        }
        let mut ev = UsageEvent::new(record.binary, ts, SignalSource::Etw);
        ev.parent = record.parent;
        ev.parent_image = record.parent_image;
        ev.pid = record.pid;
        ev.ppid = record.ppid;
        ev.image_path = record.image;
        ev.session_id = record.session_id;
        ev.user_sid = record.user_sid;
        ev.command_line = record.cmd;
        events.push(ev);
    }
    Ok(EtwRead { events, stats })
}

/// 兼容入口：只要事件，不暴露读取统计（测试与旧调用方使用）。
pub fn read_etw_log_since(
    path: &Path,
    since: Option<DateTime<Utc>>,
) -> anyhow::Result<Vec<UsageEvent>> {
    Ok(read_etw_log_since_report(path, since)?.events)
}

/// 把一条进程事件以指定时间戳追加为 JSONL（守护进程侧使用）。
/// 4688 轮询路径必须传事件自带的 SystemTime：轮询周期 + 重叠窗 + 停机续传
/// 的延迟不该推后事件时间——ts 直接参与判定窗口过滤与 last_seen 展示。
pub fn append_etw_event_at(
    path: &Path,
    binary: &str,
    parent: Option<&str>,
    cmd: Option<&str>,
    ts: DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut appender = EtwAppender::open(path)?;
    appender.append_at(binary, parent, cmd, ts)?;
    appender.flush()
}

/// 把一条进程事件以当前时间追加（实时事件：Kernel-Process 回调）。
pub fn append_etw_event(
    path: &Path,
    binary: &str,
    parent: Option<&str>,
    cmd: Option<&str>,
) -> anyhow::Result<()> {
    append_etw_event_at(path, binary, parent, cmd, Utc::now())
}

/// 采集端使用的批量 JSONL 写入器：一次打开，`BufWriter` 缓冲，显式 flush。
/// 逐事件 `OpenOptions` 在高频进程创建路径上会产生大量 open/write/close 系统调用；
///
/// 语义边界：`flush()` 之前的事件可能还在用户态缓冲区，崩溃最多丢最后一批；
/// 采集端主循环每秒 flush 一次，审计侧最多延迟约 1 秒看到新事件。
#[derive(Debug)]
pub struct EtwAppender {
    path: PathBuf,
    writer: std::io::BufWriter<std::fs::File>,
    pending: usize,
}

impl EtwAppender {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent_dir) = path.parent() {
            std::fs::create_dir_all(parent_dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            writer: std::io::BufWriter::with_capacity(64 * 1024, file),
            pending: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn pending(&self) -> usize {
        self.pending
    }

    pub fn append_at(
        &mut self,
        binary: &str,
        parent: Option<&str>,
        cmd: Option<&str>,
        ts: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        use std::io::Write;
        let record = EtwWriteRecord {
            binary,
            ts,
            parent,
            cmd,
            pid: None,
            ppid: None,
            image: None,
            parent_image: None,
            session_id: None,
            user_sid: None,
        };
        serde_json::to_writer(&mut self.writer, &record)?;
        self.writer.write_all(b"\n")?;
        self.pending += 1;
        Ok(())
    }

    pub fn append_now(
        &mut self,
        binary: &str,
        parent: Option<&str>,
        cmd: Option<&str>,
    ) -> anyhow::Result<()> {
        self.append_at(binary, parent, cmd, Utc::now())
    }

    /// v2：额外写 pid/ppid/完整镜像路径/父进程完整路径/会话/用户 SID。旧字段保持原样，
    /// 旧消费方仍能读；新消费方用这些字段做进程身份和父进程路径归因。
    #[allow(clippy::too_many_arguments)]
    pub fn append_at_v2(
        &mut self,
        binary: &str,
        parent: Option<&str>,
        cmd: Option<&str>,
        ts: DateTime<Utc>,
        pid: Option<u32>,
        ppid: Option<u32>,
        image: Option<&str>,
        parent_image: Option<&str>,
        session_id: Option<u32>,
        user_sid: Option<&str>,
    ) -> anyhow::Result<()> {
        use std::io::Write;
        let record = EtwWriteRecord {
            binary,
            ts,
            parent,
            cmd,
            pid,
            ppid,
            image,
            parent_image,
            session_id,
            user_sid,
        };
        serde_json::to_writer(&mut self.writer, &record)?;
        self.writer.write_all(b"\n")?;
        self.pending += 1;
        Ok(())
    }

    /// v2 + 当前时间：内核回调直接用这个，省掉调用方自己取时间。
    #[allow(clippy::too_many_arguments)]
    pub fn append_now_v2(
        &mut self,
        binary: &str,
        parent: Option<&str>,
        cmd: Option<&str>,
        pid: Option<u32>,
        ppid: Option<u32>,
        image: Option<&str>,
        parent_image: Option<&str>,
        session_id: Option<u32>,
        user_sid: Option<&str>,
    ) -> anyhow::Result<()> {
        self.append_at_v2(
            binary,
            parent,
            cmd,
            Utc::now(),
            pid,
            ppid,
            image,
            parent_image,
            session_id,
            user_sid,
        )
    }

    pub fn flush(&mut self) -> anyhow::Result<()> {
        use std::io::Write;
        self.writer.flush()?;
        self.pending = 0;
        Ok(())
    }
}

/// 写入侧的强类型记录：避免 `serde_json::json!` 为每条事件构造 `Value` 树。
#[derive(Debug, serde::Serialize)]
struct EtwWriteRecord<'a> {
    binary: &'a str,
    ts: DateTime<Utc>,
    parent: Option<&'a str>,
    cmd: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ppid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_image: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_sid: Option<&'a str>,
}

/// 默认 ETW 事件日志路径：数据目录下 etw/events.jsonl。
pub fn default_log_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("orphan-audit").join("etw").join("events.jsonl"))
}

/// 默认采集端守护日志：数据目录下 etw/capture.log。
/// 覆盖账本从这里读会话启停与 heartbeat（不是事件流）。
pub fn default_capture_log_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("orphan-audit").join("etw").join("capture.log"))
}

/// 检查当前进程是否具备管理员权限（ETW 内核 provider 的前提）。
#[cfg(windows)]
pub fn is_elevated() -> bool {
    // net session 需要管理员权限，用一个只读系统命令间接探测提权，避免引入 windows-sys 复杂 FFI
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    let mut c = Command::new("net");
    c.args(["session"]);
    c.creation_flags(crate::inventory::CREATE_NO_WINDOW);
    c.output().map(|o| o.status.success()).unwrap_or(false)
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

/// 根据环境推断追踪器可用性（不实际启动守护，也不读事件日志——
/// 事件由 audit 主流程按 since 窗口读取，这里只回答「能不能用」）。
pub fn probe_status() -> TrackerStatus {
    if !cfg!(windows) {
        return TrackerStatus {
            available: false,
            reason: Some("ETW requires Windows; running on non-Windows host".into()),
        };
    }
    if !is_elevated() {
        return TrackerStatus {
            available: false,
            reason: Some("administrator privileges required for Kernel-Process provider".into()),
        };
    }
    TrackerStatus {
        available: true,
        reason: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etw_v2_fields_roundtrip() {
        let dir = std::env::temp_dir().join(format!("oa_etw_v2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("events.jsonl");
        let mut app = EtwAppender::open(&p).unwrap();
        app.append_now_v2(
            "uv",
            Some("pwsh.exe"),
            Some("uv sync"),
            Some(4242),
            Some(100),
            Some(r"C:\Tools\uv.exe"),
            Some(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            Some(1),
            Some("S-1-5-21-1"),
        )
        .unwrap();
        app.flush().unwrap();
        let events = read_etw_log(&p).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].pid, Some(4242));
        assert_eq!(events[0].ppid, Some(100));
        assert_eq!(events[0].image_path.as_deref(), Some(r"C:\Tools\uv.exe"));
        assert_eq!(
            events[0].parent_image.as_deref(),
            Some(r"C:\Program Files\PowerShell\7\pwsh.exe")
        );
        assert_eq!(events[0].session_id, Some(1));
        assert_eq!(events[0].user_sid.as_deref(), Some("S-1-5-21-1"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn etw_jsonl_roundtrip() {
        let dir = std::env::temp_dir().join(format!("oa_etw_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("events.jsonl");
        append_etw_event(&p, "rg", Some("pwsh.exe"), Some("rg fix")).unwrap();
        append_etw_event(&p, "make", Some("pwsh.exe"), Some("make build")).unwrap();
        let events = read_etw_log(&p).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].binary, "rg");
        assert_eq!(events[0].source, SignalSource::Etw);
        assert_eq!(events[0].parent.as_deref(), Some("pwsh.exe"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn append_etw_event_at_preserves_explicit_timestamp() {
        let dir = std::env::temp_dir().join(format!("oa_etw_at_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("events.jsonl");
        let fixed: DateTime<Utc> = "2026-01-02T03:04:05.1234567+00:00".parse().unwrap();
        append_etw_event_at(&p, "node", Some("pwsh.exe"), None, fixed).unwrap();
        let evs = read_etw_log(&p).unwrap();
        assert_eq!(evs.len(), 1);
        // 落盘回读的时间戳与传入值一致（4688 事件时间不失真）
        assert_eq!(evs[0].timestamp, fixed);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_log_is_empty_not_error() {
        let p = std::env::temp_dir().join(format!("oa_missing_{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert!(read_etw_log(&p).unwrap().is_empty());
    }

    #[test]
    fn appender_buffers_until_flush_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("oa_etw_app_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("events.jsonl");
        let mut appender = EtwAppender::open(&p).unwrap();
        let fixed: DateTime<Utc> = "2026-01-02T03:04:05.1234567+00:00".parse().unwrap();
        appender
            .append_at("node", Some("pwsh.exe"), Some("node x.js"), fixed)
            .unwrap();
        // 小批量仍在用户态缓冲区：未 flush 前不可见
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
        appender.flush().unwrap();
        assert!(std::fs::metadata(&p).unwrap().len() > 0);
        let evs = read_etw_log(&p).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].binary, "node");
        assert_eq!(evs[0].timestamp, fixed);
        assert_eq!(evs[0].parent.as_deref(), Some("pwsh.exe"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn escaped_multiline_command_line_is_parsed() {
        let dir = std::env::temp_dir().join(format!("oa_etw_esc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("events.jsonl");
        // 真实 pip 探测命令行含 \n / \" 转义；borrowed &str 反序列化会拒绝这类字符串。
        std::fs::write(
            &p,
            "{\"binary\":\"python\",\"ts\":\"2026-01-02T03:04:05+00:00\",\"parent\":null,\
             \"cmd\":\"python -c \\\"line1\\nline2\\\"\"}\n",
        )
        .unwrap();
        let evs = read_etw_log(&p).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].binary, "python");
        assert!(evs[0]
            .command_line
            .as_deref()
            .unwrap()
            .contains("line1\nline2"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_etw_log_since_reports_bad_lines_without_now_fallback() {
        let dir = std::env::temp_dir().join(format!("oa_etw_bad_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("events.jsonl");
        let old_ts = "2020-01-01T00:00:00+00:00";
        let new_ts = Utc::now().to_rfc3339();
        std::fs::write(
            &p,
            format!(
                "{{\"binary\":\"old\",\"ts\":\"{old_ts}\",\"parent\":null,\"cmd\":null}}\n\
                 {{\"binary\":\"new\",\"ts\":\"{new_ts}\",\"parent\":\"pwsh.exe\",\"cmd\":null}}\n\
                 {{\"binary\":\"missing-ts\",\"parent\":null,\"cmd\":null}}\n\
                 {{\"binary\":\"bad-ts\",\"ts\":\"not-a-time\",\"parent\":null,\"cmd\":null}}\n\
                 not-json\n"
            ),
        )
        .unwrap();
        let since = Utc::now() - chrono::Duration::days(30);
        let read = read_etw_log_since_report(&p, Some(since)).unwrap();
        // 坏行绝不回退为“现在”：只有窗口内的合法事件进入结果。
        assert_eq!(read.events.len(), 1);
        assert_eq!(read.events[0].binary, "new");
        assert_eq!(read.stats.invalid_timestamp, 2);
        assert_eq!(read.stats.malformed, 1);
        assert_eq!(read.stats.outside_window, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_etw_log_since_drops_events_before_window() {
        let dir = std::env::temp_dir().join(format!("oa_etw_win_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("events.jsonl");
        let old_ts = "2020-01-01T00:00:00+00:00";
        let new_ts = Utc::now().to_rfc3339();
        std::fs::write(
            &p,
            format!(
                "{{\"binary\":\"old\",\"ts\":\"{old_ts}\",\"parent\":null,\"cmd\":null}}\n\
                 {{\"binary\":\"new\",\"ts\":\"{new_ts}\",\"parent\":\"pwsh.exe\",\"cmd\":null}}\n"
            ),
        )
        .unwrap();
        // 30 天窗口：old 被剔除，new 保留（含 parent 归因字段）
        let since = Utc::now() - chrono::Duration::days(30);
        let evs = read_etw_log_since(&p, Some(since)).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].binary, "new");
        assert_eq!(evs[0].parent.as_deref(), Some("pwsh.exe"));
        // None = 不过滤（兼容旧行为）
        assert_eq!(read_etw_log_since(&p, None).unwrap().len(), 2);
        // 窗口早于两事件：全部保留
        let earlier = Utc::now() - chrono::Duration::days(4000);
        assert_eq!(read_etw_log_since(&p, Some(earlier)).unwrap().len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
