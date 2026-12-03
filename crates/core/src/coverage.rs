//! 观测覆盖账本：回答“采集器到底看了多久”，把“没看见”和“没用”分开。
//!
//! 现有信号层只记录事件，不记录观测者是否存在。ETW 采集端停了一周，
//! 事件流里当然什么都没有——但 `unused` 会把这种沉默当成弃用证据。
//! 本模块只做三件事：
//! 1. 把 `capture.log` 的会话启停 / heartbeat 解析成覆盖区间；
//! 2. 把 import 钩子的安装时间、日志存在性换算成覆盖状态；
//! 3. 给判定层一个 `sufficient(channel)` 判断，覆盖不足时禁止输出可删候选。
//!
//! 语义边界：history / atime 永远不能证明“缺席”——它们只能证明“发生过”。
//! 因此这两个通道的状态只用于展示，不参与 `sufficient` 的缺席判断。

use crate::model::{SignalSource, UsageEvent};
use chrono::{DateTime, Utc};
use std::path::Path;

/// 判定“覆盖足够”所需的最低时间占比（80%）。
pub const MIN_COVERED_RATIO: f64 = 0.80;
/// 允许的最大连续空洞（3 天）。超过即视为中间有一段没看。
pub const MAX_GAP_DAYS: i64 = 3;

/// 观测通道。与 `SignalSource` 的区别：这里是“观测者”，不是“证据来源”。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// ETW 进程创建：能证明可执行文件被启动过。
    Process,
    /// import 钩子：能证明模块被加载过。
    Import,
    /// shell 历史：只能证明用户敲过，不能证明服务/agent 没跑。
    History,
    /// atime / 文件访问：只能证明文件被碰过，扫描器也会碰。
    FileTouch,
}

impl Channel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Channel::Process => "process",
            Channel::Import => "import",
            Channel::History => "history",
            Channel::FileTouch => "file-touch",
        }
    }
}

/// 一段连续观测区间（闭区间语义，仅用于时长计算）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageSpan {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl CoverageSpan {
    pub fn new(start: DateTime<Utc>, end: DateTime<Utc>) -> Self {
        Self { start, end }
    }

    pub fn duration_days(&self) -> f64 {
        (self.end - self.start).num_milliseconds().max(0) as f64 / 86_400_000.0
    }
}

/// 单个通道的覆盖状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageStatus {
    /// 覆盖达到阈值，可以用于“缺席即没用”的判断。
    Sufficient,
    /// 有观测，但不够完整（时长不足 / 空洞过大 / 只能证明发生过）。
    Partial,
    /// 完全没有观测者。
    Unobserved,
    /// 该平台没有这个通道（如非 Windows 的 ETW）。
    NotApplicable,
}

impl CoverageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sufficient => "sufficient",
            Self::Partial => "partial",
            Self::Unobserved => "unobserved",
            Self::NotApplicable => "not-applicable",
        }
    }
}

/// 一个通道的覆盖账本。
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelCoverage {
    pub channel: Channel,
    pub spans: Vec<CoverageSpan>,
    pub status: CoverageStatus,
    /// 面向用户的原因（中文，GUI/CLI 直接展示）。
    pub note: String,
}

impl ChannelCoverage {
    fn new(channel: Channel, status: CoverageStatus, note: impl Into<String>) -> Self {
        Self {
            channel,
            spans: Vec::new(),
            status,
            note: note.into(),
        }
    }

    /// 窗口内被覆盖的时长占比（0..=1）。
    pub fn covered_ratio(&self, window_start: DateTime<Utc>, window_end: DateTime<Utc>) -> f64 {
        let total = (window_end - window_start).num_milliseconds().max(0) as f64;
        if total <= 0.0 {
            return 0.0;
        }
        let covered: i64 = self
            .spans
            .iter()
            .map(|s| {
                let start = s.start.max(window_start);
                let end = s.end.min(window_end);
                (end - start).num_milliseconds().max(0)
            })
            .sum();
        (covered as f64 / total).clamp(0.0, 1.0)
    }

    /// 窗口内最大连续空洞（天），含窗口头尾。
    pub fn max_gap_days(&self, window_start: DateTime<Utc>, window_end: DateTime<Utc>) -> f64 {
        let mut spans: Vec<CoverageSpan> = self
            .spans
            .iter()
            .filter_map(|s| {
                let start = s.start.max(window_start);
                let end = s.end.min(window_end);
                (end > start).then_some(CoverageSpan::new(start, end))
            })
            .collect();
        spans.sort_by_key(|s| s.start);
        let mut max_gap_ms: i64 = 0;
        let mut cursor = window_start;
        for s in spans {
            if s.start > cursor {
                max_gap_ms = max_gap_ms.max((s.start - cursor).num_milliseconds());
            }
            if s.end > cursor {
                cursor = s.end;
            }
        }
        if window_end > cursor {
            max_gap_ms = max_gap_ms.max((window_end - cursor).num_milliseconds());
        }
        max_gap_ms.max(0) as f64 / 86_400_000.0
    }

    /// 覆盖时长的人类可读文案（保留两位小数）。
    pub fn covered_days(&self, window_start: DateTime<Utc>, window_end: DateTime<Utc>) -> f64 {
        self.covered_ratio(window_start, window_end)
            * ((window_end - window_start).num_milliseconds().max(0) as f64 / 86_400_000.0)
    }
}

/// 一次审计的覆盖账本。
#[derive(Debug, Clone, PartialEq)]
pub struct CoverageLedger {
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    pub process: ChannelCoverage,
    pub import: ChannelCoverage,
    pub history: ChannelCoverage,
    pub file_touch: ChannelCoverage,
}

impl CoverageLedger {
    /// 构建覆盖账本。
    ///
    /// - `capture_log`：ETW 采集端的 `capture.log`（会话启停 + heartbeat）
    /// - `import_log`：import 钩子事件日志
    /// - `hooks_installed`：钩子标记文件是否存在
    /// - `events`：本次审计已读到的事件（只用于 history/atime 的时间范围展示）
    pub fn build(
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        capture_log: Option<&Path>,
        import_log: Option<&Path>,
        hooks_installed: bool,
        events: &[UsageEvent],
    ) -> Self {
        let process = process_coverage(window_start, window_end, capture_log);
        let import = import_coverage(window_start, import_log, hooks_installed);
        let history = event_range_coverage(
            Channel::History,
            SignalSource::History,
            events,
            "历史只能证明你敲过，不能证明服务/agent 没跑",
        );
        let file_touch = event_range_coverage(
            Channel::FileTouch,
            SignalSource::Atime,
            events,
            "访问时间只能证明文件被碰过，扫描器也会碰",
        );
        Self {
            window_start,
            window_end,
            process,
            import,
            history,
            file_touch,
        }
    }

    /// 离线模式：只从库里的历史事件推断，不假装有实时观测。
    pub fn offline(
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        events: &[UsageEvent],
    ) -> Self {
        let mut process = ChannelCoverage::new(
            Channel::Process,
            CoverageStatus::Unobserved,
            "离线模式没有实时执行观测，库里的旧事件不能证明现在没跑",
        );
        process.spans = event_range_spans(events, SignalSource::Etw);
        let mut import = ChannelCoverage::new(
            Channel::Import,
            CoverageStatus::Unobserved,
            "离线模式没有 import 观测",
        );
        import.spans = event_range_spans(events, SignalSource::Import);
        Self {
            window_start,
            window_end,
            process,
            import,
            history: event_range_coverage(
                Channel::History,
                SignalSource::History,
                events,
                "历史只能证明你敲过，不能证明服务/agent 没跑",
            ),
            file_touch: event_range_coverage(
                Channel::FileTouch,
                SignalSource::Atime,
                events,
                "访问时间只能证明文件被碰过，扫描器也会碰",
            ),
        }
    }

    pub fn channel(&self, channel: Channel) -> &ChannelCoverage {
        match channel {
            Channel::Process => &self.process,
            Channel::Import => &self.import,
            Channel::History => &self.history,
            Channel::FileTouch => &self.file_touch,
        }
    }

    /// 该通道是否足以支撑“窗口内没发生”的判断。
    pub fn sufficient(&self, channel: Channel) -> bool {
        matches!(
            self.channel(channel).status,
            CoverageStatus::Sufficient | CoverageStatus::NotApplicable
        )
    }

    /// 面向用户的一句话覆盖摘要（GUI 顶部条 / CLI 警告共用）。
    pub fn summary(&self) -> String {
        let total_days = (self.window_end - self.window_start)
            .num_milliseconds()
            .max(0) as f64
            / 86_400_000.0;
        let process_days = self
            .process
            .covered_days(self.window_start, self.window_end);
        let ratio = self
            .process
            .covered_ratio(self.window_start, self.window_end)
            * 100.0;
        format!(
            "执行观测覆盖 {process_days:.2}/{total_days:.2} 天（{ratio:.0}%）；{}",
            self.process.note
        )
    }
}

/// 解析 `capture.log` 的会话启停与 heartbeat。
///
/// 只认采集端自己写的行：
/// - `[...] capture session started (pid N)`
/// - `[...] capture session stopped`
/// - `[...] heartbeat: ...`
///
/// 没有 stop 的最后一段以最后一个 heartbeat 为终点；heartbeat 也没有时
/// 以 start 为终点（零长度，避免把“刚启动就崩”算成覆盖）。
pub fn parse_capture_log(raw: &str) -> Vec<CoverageSpan> {
    let mut spans = Vec::new();
    let mut open: Option<DateTime<Utc>> = None;
    let mut last_heartbeat: Option<DateTime<Utc>> = None;

    for line in raw.lines() {
        let Some((ts, rest)) = split_timestamped_line(line) else {
            continue;
        };
        if rest.starts_with("capture session started") {
            // 上一段没有 stop（采集端崩溃）：以最后一个 heartbeat 收尾，
            // 没有 heartbeat 就以 start 收尾，绝不把崩溃后的空档算成覆盖。
            if let Some(start) = open.take() {
                let end = last_heartbeat.filter(|h| *h >= start).unwrap_or(start);
                spans.push(CoverageSpan::new(start, end));
            }
            open = Some(ts);
            last_heartbeat = None;
        } else if rest.starts_with("capture session stopped") {
            if let Some(start) = open.take() {
                spans.push(CoverageSpan::new(start, ts.max(start)));
            }
            last_heartbeat = None;
        } else if rest.starts_with("heartbeat:") {
            last_heartbeat = Some(last_heartbeat.map_or(ts, |h| h.max(ts)));
        }
    }
    if let Some(start) = open {
        let end = last_heartbeat.filter(|h| *h >= start).unwrap_or(start);
        spans.push(CoverageSpan::new(start, end));
    }
    merge_spans(spans)
}

/// 拆出 `[RFC3339] 正文` 的时间与正文；格式不符返回 None。
fn split_timestamped_line(line: &str) -> Option<(DateTime<Utc>, &str)> {
    let line = line.trim_start();
    let rest = line.strip_prefix('[')?;
    let (ts, rest) = rest.split_once(']')?;
    let ts = DateTime::parse_from_rfc3339(ts.trim())
        .ok()?
        .with_timezone(&Utc);
    Some((ts, rest.trim_start()))
}

/// 合并重叠/相邻区间（按开始时间排序）。
fn merge_spans(mut spans: Vec<CoverageSpan>) -> Vec<CoverageSpan> {
    spans.retain(|s| s.end > s.start);
    spans.sort_by_key(|s| s.start);
    let mut out: Vec<CoverageSpan> = Vec::new();
    for s in spans {
        match out.last_mut() {
            Some(last) if s.start <= last.end => {
                if s.end > last.end {
                    last.end = s.end;
                }
            }
            _ => out.push(s),
        }
    }
    out
}

/// 进程通道：Windows 用 capture.log；非 Windows 直接 NotApplicable。
fn process_coverage(
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    capture_log: Option<&Path>,
) -> ChannelCoverage {
    if !cfg!(windows) {
        return ChannelCoverage::new(
            Channel::Process,
            CoverageStatus::NotApplicable,
            "ETW 只在 Windows 可用，当前平台没有执行观测",
        );
    }
    let Some(path) = capture_log else {
        return ChannelCoverage::new(
            Channel::Process,
            CoverageStatus::Unobserved,
            "找不到 ETW 采集日志，执行观测从未开始",
        );
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return ChannelCoverage::new(
            Channel::Process,
            CoverageStatus::Unobserved,
            "ETW 采集日志读不到，执行观测从未开始",
        );
    };
    let mut cov = ChannelCoverage::new(Channel::Process, CoverageStatus::Unobserved, "");
    cov.spans = parse_capture_log(&raw)
        .into_iter()
        .filter_map(|s| {
            let start = s.start.max(window_start);
            let end = s.end.min(window_end);
            (end > start).then_some(CoverageSpan::new(start, end))
        })
        .collect();
    if cov.spans.is_empty() {
        cov.note = "窗口内没有 ETW 采集会话，执行观测为空".into();
        return cov;
    }
    let ratio = cov.covered_ratio(window_start, window_end);
    let gap = cov.max_gap_days(window_start, window_end);
    if ratio >= MIN_COVERED_RATIO && gap <= MAX_GAP_DAYS as f64 {
        cov.status = CoverageStatus::Sufficient;
        cov.note = format!("执行观测覆盖 {:.0}%，最大空洞 {:.1} 天", ratio * 100.0, gap);
    } else {
        cov.status = CoverageStatus::Partial;
        cov.note = format!(
            "执行观测只覆盖 {:.0}%，最大空洞 {:.1} 天（需要 ≥{:.0}% 且 ≤{} 天）",
            ratio * 100.0,
            gap,
            MIN_COVERED_RATIO * 100.0,
            MAX_GAP_DAYS
        );
    }
    cov
}

/// import 通道：钩子在窗口前安装 + 日志存在，才算覆盖。
fn import_coverage(
    window_start: DateTime<Utc>,
    import_log: Option<&Path>,
    hooks_installed: bool,
) -> ChannelCoverage {
    if !hooks_installed {
        return ChannelCoverage::new(
            Channel::Import,
            CoverageStatus::Unobserved,
            "没有安装 import 钩子，库的加载记录为空",
        );
    }
    let Some(log) = import_log else {
        return ChannelCoverage::new(
            Channel::Import,
            CoverageStatus::Unobserved,
            "找不到 import 日志路径",
        );
    };
    if !log.exists() {
        return ChannelCoverage::new(
            Channel::Import,
            CoverageStatus::Unobserved,
            "import 日志不存在（可能尚未产生事件，或被安全软件隔离）",
        );
    }
    if let Some(dir) = crate::imports::default_hook_dir() {
        let hook = dir.join("oa_node_hook.cjs");
        if let Ok(md) = std::fs::metadata(&hook) {
            if let Ok(created) = md.created() {
                let created: DateTime<Utc> = created.into();
                if created > window_start {
                    let mut cov = ChannelCoverage::new(
                        Channel::Import,
                        CoverageStatus::Partial,
                        format!(
                            "钩子安装于 {}，窗口前段没有观测",
                            created.format("%Y-%m-%d %H:%M")
                        ),
                    );
                    cov.spans.push(CoverageSpan::new(created, Utc::now()));
                    return cov;
                }
            }
        }
    }
    let mut cov = ChannelCoverage::new(
        Channel::Import,
        CoverageStatus::Sufficient,
        "import 钩子在窗口开始前已安装，日志存在",
    );
    cov.spans.push(CoverageSpan::new(window_start, Utc::now()));
    cov
}

/// 从事件时间范围构造“只能证明发生过”的通道。
fn event_range_coverage(
    channel: Channel,
    source: SignalSource,
    events: &[UsageEvent],
    note: &str,
) -> ChannelCoverage {
    let spans = event_range_spans(events, source);
    let mut cov = ChannelCoverage::new(channel, CoverageStatus::Partial, note);
    cov.spans = spans;
    cov
}

fn event_range_spans(events: &[UsageEvent], source: SignalSource) -> Vec<CoverageSpan> {
    let mut times: Vec<DateTime<Utc>> = events
        .iter()
        .filter(|e| e.source == source)
        .map(|e| e.timestamp)
        .collect();
    if times.is_empty() {
        return Vec::new();
    }
    times.sort();
    vec![CoverageSpan::new(
        *times.first().unwrap(),
        *times.last().unwrap(),
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 3, 0, 0, 0).unwrap()
    }

    #[test]
    fn parse_capture_log_pairs_start_stop() {
        let raw = "\
[2026-11-23T14:46:47.713973100+00:00] capture session started (pid 7584)
[2026-11-23T14:57:19.503545200+00:00] capture session stopped
[2026-11-23T15:01:53.036197400+00:00] capture session started (pid 15924)
[2026-11-23T15:05:00.000000000+00:00] heartbeat: trace_events_handled=1
[2026-11-23T15:06:00.000000000+00:00] heartbeat: trace_events_handled=2
";
        let spans = parse_capture_log(raw);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].start, ts("2026-11-23T14:46:47.713973100+00:00"));
        assert_eq!(spans[0].end, ts("2026-11-23T14:57:19.503545200+00:00"));
        // 未 stop 的最后一段以最后一个 heartbeat 收尾
        assert_eq!(spans[1].end, ts("2026-11-23T15:06:00.000000000+00:00"));
    }

    #[test]
    fn parse_capture_log_does_not_merge_across_stop() {
        let raw = "\
[2026-11-23T14:46:47+00:00] capture session started
[2026-11-23T14:57:19+00:00] capture session stopped
[2026-11-23T15:01:53+00:00] capture session started
[2026-11-23T15:06:00+00:00] capture session stopped
";
        let spans = parse_capture_log(raw);
        assert_eq!(spans.len(), 2);
        assert!(spans[1].start > spans[0].end);
    }

    #[test]
    fn parse_capture_log_crashed_session_ends_at_last_heartbeat() {
        let raw = "\
[2026-11-23T14:46:47+00:00] capture session started
[2026-11-23T14:47:47+00:00] heartbeat: trace_events_handled=1
[2026-11-23T14:48:47+00:00] heartbeat: trace_events_handled=2
[2026-11-23T14:49:00+00:00] capture session started
[2026-11-23T14:50:00+00:00] capture session stopped
";
        let spans = parse_capture_log(raw);
        assert_eq!(spans.len(), 2);
        // 第一段没有 stop：以最后 heartbeat 收尾，不吞掉崩溃后的空档
        assert_eq!(spans[0].end, ts("2026-11-23T14:48:47+00:00"));
    }

    #[test]
    fn thirty_day_window_with_short_capture_is_not_sufficient() {
        let start = now() - chrono::Duration::days(30);
        let dir = std::env::temp_dir().join(format!("oa_cov_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("capture.log");
        // 1.55 天覆盖（11-23 14:46 → 11-25 04:00），其余为空
        std::fs::write(
            &log,
            "[2026-11-23T14:46:47+00:00] capture session started\n\
             [2026-11-25T04:00:00+00:00] capture session stopped\n",
        )
        .unwrap();
        let cov = CoverageLedger::build(start, now(), Some(&log), None, false, &[]);
        assert_eq!(cov.process.status, CoverageStatus::Partial);
        assert!(!cov.sufficient(Channel::Process));
        assert!(cov.process.note.contains("执行观测只覆盖"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn continuous_short_window_is_sufficient() {
        let start = now() - chrono::Duration::days(1);
        let dir = std::env::temp_dir().join(format!("oa_cov_ok_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("capture.log");
        std::fs::write(
            &log,
            "[2026-12-02T00:00:00+00:00] capture session started\n\
             [2026-12-03T00:00:00+00:00] capture session stopped\n",
        )
        .unwrap();
        let cov = CoverageLedger::build(start, now(), Some(&log), None, false, &[]);
        assert_eq!(cov.process.status, CoverageStatus::Sufficient);
        assert!(cov.sufficient(Channel::Process));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_without_hooks_is_unobserved() {
        let cov = CoverageLedger::build(
            now() - chrono::Duration::days(30),
            now(),
            None,
            None,
            false,
            &[],
        );
        assert_eq!(cov.import.status, CoverageStatus::Unobserved);
        assert!(!cov.sufficient(Channel::Import));
    }

    #[test]
    fn history_is_never_sufficient_for_absence() {
        let ev = UsageEvent::new(
            "git",
            now() - chrono::Duration::days(2),
            SignalSource::History,
        );
        let cov = CoverageLedger::build(
            now() - chrono::Duration::days(30),
            now(),
            None,
            None,
            false,
            &[ev],
        );
        assert_eq!(cov.history.status, CoverageStatus::Partial);
        assert!(!cov.sufficient(Channel::History));
    }

    #[test]
    fn max_gap_counts_head_and_tail() {
        let start = ts("2026-12-01T00:00:00+00:00");
        let end = ts("2026-12-05T00:00:00+00:00");
        let mut cov = ChannelCoverage::new(Channel::Process, CoverageStatus::Partial, "");
        cov.spans = vec![CoverageSpan::new(
            ts("2026-12-02T00:00:00+00:00"),
            ts("2026-12-03T00:00:00+00:00"),
        )];
        // 头 1 天 + 尾 2 天 → 最大空洞 2 天
        assert!((cov.max_gap_days(start, end) - 2.0).abs() < 1e-9);
    }
}
