//! orphan-audit-core —— 孤儿包检测引擎。
//!
//! 分层：
//!   inventory  采集全局包清单与包->二进制映射
//!   signals    shell 历史 / shell 配置 / atime / ETW 归一化
//!   verdict    五档判定引擎（核心知识产权）
//!   store      SQLite 持久化与历史快照
//!   actions    卸载脚本与报告生成
//!   etw        Windows 进程执行追踪（核心差异化）
//!   hooks      import 钩子管理（仅 Windows；CLI 与 GUI 共用）
//!
//! 设计约束：core 不依赖任何 GUI 框架，可独立作为 CLI / 库使用。

pub mod actions;
pub mod coverage;
pub mod etw;
#[cfg(windows)]
pub mod hooks;
pub mod imports;
pub mod inventory;
pub mod model;
pub mod role;
pub mod signals;
pub mod store;
pub mod verdict;

use anyhow::Result;
use chrono::Utc;
use model::{AuditConfig, UsageEvent, VerdictResult};
use std::path::{Path, PathBuf};

/// 一次完整审计的编排结果与诊断信息。
#[derive(Debug, Clone)]
pub struct AuditReport {
    pub results: Vec<VerdictResult>,
    pub config: AuditConfig,
    /// 采集/解析过程的非致命警告（如某管理器不可用）。
    pub warnings: Vec<String>,
    /// 实际使用的历史数据源。
    pub history_sources: Vec<String>,
    /// 历史命令总数（自适应阈值依据）。
    pub history_total: u32,
    /// ETW 追踪器状态。
    pub tracker: etw::TrackerStatus,
    /// 是否已降级（无 ETW，仅用弱信号）。
    pub degraded: bool,
    /// 检测到的运行环境（多 node prefix / 多 python 环境）。
    /// 文本报告用 `DetectedEnv::label()`（形如 "npm prefix: C:\...\npm"）。
    pub detected_envs: Vec<model::DetectedEnv>,
    /// npm 卸载残骸（孤儿启动器）：不属于任何包、不进五档判定，
    /// 只进警告与 clean 脚本的残骸清理段（检测语义见 inventory::npm_orphan_shims）。
    pub orphan_shims: Vec<model::OrphanShim>,
    /// 观测覆盖账本：每个通道看了多久、哪里有洞。覆盖不足时
    /// `VerdictResult::usage_unverifiable` 会被置位，包不得进入清理候选。
    pub coverage: coverage::CoverageLedger,
}

impl AuditReport {
    /// JSON schema v2 的单包“可删资格”：必须是 unused、证据可观测、且 core 能给出
    /// 卸载命令；active/indirect/unverifiable/依赖/纯库一律 false。
    fn json_removal_candidate(r: &model::VerdictResult) -> bool {
        r.verdict == model::Verdict::Unused
            && !r.usage_unverifiable
            && crate::actions::uninstall_command(r).is_some()
    }

    /// JSON schema v2：把「使用结论 / 覆盖 / 清理资格」拆成三个顶层块。
    /// 旧 `--json` 仍是 results 数组（兼容一个版本）；新消费者用 `--json-v2`。
    /// `removal` 只陈述资格，不生成命令（命令仍在 clean/actions 层）。
    pub fn to_json_v2(&self) -> serde_json::Value {
        let channel = |c: &coverage::ChannelCoverage| {
            serde_json::json!({
                "status": c.status.as_str(),
                "note": c.note,
                "covered_days": c.covered_days(self.coverage.window_start, self.coverage.window_end),
                "spans": c.spans.iter().map(|s| serde_json::json!({
                    "start": s.start.to_rfc3339(),
                    "end": s.end.to_rfc3339(),
                })).collect::<Vec<_>>(),
            })
        };
        let removal: Vec<serde_json::Value> = self
            .results
            .iter()
            .map(|r| {
                serde_json::json!({
                    "name": r.package.name,
                    "manager": r.package.manager,
                    "verdict": r.verdict,
                    "candidate": Self::json_removal_candidate(r),
                    "reason": if r.usage_unverifiable {
                        "usage unverifiable: observation coverage is insufficient"
                    } else if r.package.is_dependency {
                        "dependency: required by another installed package"
                    } else if r.package.binaries.is_empty() {
                        "library: no command-line entry"
                    } else if r.verdict != model::Verdict::Unused {
                        "not unused in this window"
                    } else {
                        "unused and removable"
                    },
                })
            })
            .collect();
        serde_json::json!({
            "schema": 2,
            "results": self.results,
            "coverage": {
                "window_start": self.coverage.window_start.to_rfc3339(),
                "window_end": self.coverage.window_end.to_rfc3339(),
                "process": channel(&self.coverage.process),
                "import": channel(&self.coverage.import),
                "history": channel(&self.coverage.history),
                "file_touch": channel(&self.coverage.file_touch),
            },
            "removal": removal,
            "warnings": self.warnings,
        })
    }
}

/// 执行一次完整审计（默认数据目录）。
pub fn audit(config: &AuditConfig) -> Result<AuditReport> {
    audit_with_paths(config, &default_db_path())
}

/// 默认数据库路径（CLI 与 GUI 共用）：数据目录下 orphan-audit/orphan-audit.db。
/// data_dir 不可得（极少见）时回退当前目录——隐患是 DB 落在任意工作目录，
/// CLI 的 --db 可显式指定受控路径。
pub fn default_db_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("orphan-audit")
        .join("orphan-audit.db")
}

/// 可指定数据库路径的审计入口（便于测试与 GUI 复用）。
pub fn audit_with_paths(config: &AuditConfig, db_path: &Path) -> Result<AuditReport> {
    let mut warnings = Vec::new();
    let timing_on = std::env::var_os("ORPHAN_AUDIT_TIMING").is_some();
    let audit_start = std::time::Instant::now();
    let mut last_mark = audit_start;
    let mut mark = |name: &str| {
        if timing_on {
            let now = std::time::Instant::now();
            eprintln!(
                "[timing] audit {name}: stage={:?} total={:?}",
                now.duration_since(last_mark),
                now.duration_since(audit_start)
            );
            last_mark = now;
        }
    };

    // 1. 采集包清单 + 兜底填充安装时间（采集器拿不到 installed_at 的管理器，
    //    用二进制文件创建时间近似；新装观察期依赖该字段）
    let (mut packages, collect_warnings) = if config.managers.is_empty() {
        inventory::collect_all()
    } else {
        inventory::collect_selected(&config.managers)
    };
    warnings.extend(collect_warnings);
    fill_installed_at(&mut packages);
    mark("inventory");

    // 2. 采集信号
    let mut history = signals::collect_history();
    let shell_config_index = signals::collect_shell_config();

    // 2a. npm 卸载残骸：独立于判定——残骸不是包，不进五档，只进警告与清理建议
    //     （纯 fs 扫描 prefix 根，与包清单同一数据源，开销可忽略）
    let orphan_shims = inventory::npm_orphan_shims();
    if !orphan_shims.is_empty() {
        warnings.push(format!(
            "[npm] {} orphan shim set(s) — launchers whose package is gone (see clean script)",
            orphan_shims.len()
        ));
    }
    mark("history+shims");

    // 2b. ETW 事件（消费端视角）：先读日志——窗口内读到事件（如常驻采集在写、
    // 当前终端未提权）即视为可用；读不到才回退环境探测（未提权/非 Windows）
    // 事件所有权移入 all_events，避免整表克隆；history.total_entries 仍可用于阈值。
    let mut all_events: Vec<UsageEvent> = std::mem::take(&mut history.events);
    let mut etw_events = 0usize;
    let mut etw_newest: Option<chrono::DateTime<Utc>> = None;
    let audit_now = Utc::now();
    let since = audit_now - chrono::Duration::days(config.since_days as i64 + 1);
    let window_start = audit_now - chrono::Duration::days(config.since_days as i64);
    if let Some(log) = etw::default_log_path() {
        // 只取 since 窗口内事件（放宽 1 天容差）：常驻采集后日志无限增长，
        // 窗口外 ETW 事件不影响判定，全量读入只会拖慢审计并撑大 usage_events 表
        match etw::read_etw_log_since_report(&log, Some(since)) {
            Ok(read) => {
                etw_events = read.events.len();
                etw_newest = read.events.iter().map(|e| e.timestamp).max();
                all_events.extend(read.events);
                if read.stats.malformed > 0 || read.stats.invalid_timestamp > 0 {
                    warnings.push(format!(
                        "[etw] skipped {} malformed line(s) and {} line(s) with invalid timestamps \
                         (no current-time fallback)",
                        read.stats.malformed, read.stats.invalid_timestamp
                    ));
                }
            }
            Err(e) => warnings.push(format!("[etw] log read failed: {e:#}")),
        }
    }
    let tracker = tracker_from_log_events(etw_events);
    // 采集新鲜度：capture 中途挂掉后窗口内仍有旧事件，「ETW 开启」会掩盖
    // 最近几天的静默盲区——最新事件过旧时显式警告
    if let Some(w) = stale_etw_warning(etw_newest, Utc::now(), config.since_days) {
        warnings.push(w);
    }
    let degraded = !tracker.available;
    mark("etw-read");

    // 2b'. import 钩子事件 + 命令行归因：先把「模块 / 文件路径 → 发行包」
    // 的身份索引建好（RECORD 精确路径优先，top_level 只做旧日志兜底），
    // 再让原始 import 事件过索引——旧实现只对带命令行的 ETW 做映射，
    // 29 万条 import 从未过表，这是最大的归因漏洞。
    let module_index = imports::ModuleIndex::build(&packages);
    mark("module-index");
    if let Some(ilog) = imports::default_import_log_path() {
        // 日志缺失 + 钩子在装 = import 证据静默死亡（实机：安全代理整文件隔离，
        // 见 imports::import_log_warning 注释）——降级必须显式
        if let Some(w) = imports::import_log_warning(&ilog, imports::hooks_installed()) {
            warnings.push(w);
        }
        match imports::read_import_events_since_indexed(&ilog, Some(since), &module_index) {
            Ok(evs) => all_events.extend(evs),
            Err(e) => warnings.push(format!("[imports] log read failed: {e:#}")),
        }
        // import 日志由各业务进程并发追加（无 etw 侧的 64MB 轮转：多进程 append
        // 场景下 rename 有竞态，不做自动轮转），超限只提示手动清理
        if let Ok(md) = std::fs::metadata(&ilog) {
            const IMPORT_LOG_WARN_BYTES: u64 = 16 * 1024 * 1024;
            if md.len() > IMPORT_LOG_WARN_BYTES {
                warnings.push(format!(
                    "[imports] log is {} MiB ({}); consider trimming old lines",
                    md.len() / 1024 / 1024,
                    ilog.display()
                ));
            }
        }
    }
    let module_map = module_index.module_map();
    all_events.extend(imports::attribute_cmdline(
        &all_events,
        &packages,
        &module_map,
    ));
    mark("cmdline-attribution");
    // 2b''. 自噪声：审计工具自己跑的采集子进程（uv/pip list、node、python 探测）
    // 会被 ETW 记成包的使用证据。实测 uv 被自测进程刷出 102 次「执行」，
    // 让一个一周前才装的包直接 active——这不是用户使用，必须在判定前剔掉。
    let self_noise = all_events.iter().filter(|e| is_self_tool_event(e)).count();
    if self_noise > 0 {
        all_events.retain(|e| !is_self_tool_event(e));
        warnings.push(format!(
            "[etw] {self_noise} self-tool executions ignored (audit's own inventory probes)"
        ));
    }

    // 2c. atime 探测（弱信号）—— 按管理器推断 bin 路径，逐 bin 取最新访问时间。
    // 已有 ETW/import 执行证据的包不再探 atime：atime 更弱且更容易被扫盘污染，
    // 对已有强证据的包重复探测只会增加文件元数据访问（实测多环境 369 包时
    // atime 阶段从 0.25s 涨到 12.8s，主要浪费在这里）。
    if let Some(atime_on) = signals::atime_enabled() {
        if atime_on {
            let strong: std::collections::HashSet<String> = all_events
                .iter()
                .filter(|e| {
                    matches!(
                        e.source,
                        model::SignalSource::Etw | model::SignalSource::Import
                    )
                })
                .map(|e| e.binary.to_ascii_lowercase())
                .collect();
            for p in &packages {
                if p.binaries
                    .iter()
                    .any(|b| strong.contains(&b.to_ascii_lowercase()))
                {
                    continue;
                }
                for b in &p.binaries {
                    let candidates = atime_candidate_paths(p, b);
                    if let Some(ev) = signals::probe_atime(&candidates, b) {
                        all_events.push(ev);
                    }
                }
                // npm：IDE/agent 常以 node 直接运行包内 bin 脚本（不经 shim），
                // 包级枚举兜底；atime 证据按包去重（atime_hit 布尔），不会重复计入
                if p.manager == model::Manager::Npm {
                    if let (Some(root), Some(name)) = (&p.install_path, p.binaries.first()) {
                        if let Some(ev) = signals::probe_atime(&npm_bin_scripts(root), name) {
                            all_events.push(ev);
                        }
                    }
                }
            }
        } else {
            warnings
                .push("[atime] NTFS last-access updates are disabled; atime signal skipped".into());
        }
    } else {
        warnings.push("[atime] could not determine last-access state; atime signal skipped".into());
    }
    mark("atime");
    // 2c'. 覆盖账本：先回答“采集器看了多久”，再让判定层决定能不能说 unused。
    // 这一步不改变任何事件，只把“观测者是否存在”显式化。
    let coverage = coverage::CoverageLedger::build(
        window_start,
        audit_now,
        etw::default_capture_log_path().as_deref(),
        imports::default_import_log_path().as_deref(),
        imports::hooks_installed(),
        &all_events,
    );
    if coverage.process.status != coverage::CoverageStatus::Sufficient {
        warnings.push(format!(
            "[coverage] {} — 覆盖不足的 unused 会标成“无法判断”，不进入清理候选",
            coverage.summary()
        ));
    }
    // 2d. 探测爆发折扣（先于扫盘折扣：atime 折扣的保护规则只认存活的 ETW
    // 事件，探测爆发必须先剔）：agent/安全工具批量冒烟 CLI 会把一串 1× 执行
    // 记成使用证据（实机取证见 signals::discount_probe_bursts 注释）
    let probed = signals::discount_probe_bursts(&mut all_events);
    if probed > 0 {
        warnings.push(format!(
            "[etw] {probed} one-shot executions look like an automated probe burst; discounted"
        ));
    }

    // 2e. atime 扫盘折扣：安全软件扫盘会把一批包的 atime 聚在同一日/同一分钟，
    // 必须在判定前剔除，否则真 unused 包被误判 indirect（实机取证见
    // signals::discount_swept_atimes 注释）
    let swept = signals::discount_swept_atimes(&mut all_events);
    if swept > 0 {
        warnings.push(format!(
            "[atime] {swept} access-time hits look like scanner sweeps; discounted"
        ));
    }
    mark("discounts");

    // 3. 判定
    let mut results = verdict::evaluate_all(
        &packages,
        &all_events,
        &shell_config_index,
        config,
        history.total_entries,
        Utc::now(),
    );

    // 3a. 覆盖账本落到每个结论：没有执行观测时，“窗口内无记录”只是没看见。
    // 这是阶段 0 的核心——不再让 5.2% 覆盖下的 unused 进入清理候选。
    mark_unverifiable(&mut results, &coverage);
    mark("verdict");
    if results.iter().any(|r| r.usage_unverifiable) {
        warnings.push(
            "[coverage] some unused packages are marked “无法判断” because the audit window \
             was not fully observed — they are excluded from removal candidates"
                .into(),
        );
    }

    // 4. 持久化（失败不致命，仅警告）。漂移富化在 save_snapshot 之前：
    // 快照里也要带上漂移证据，且查询只看更早的快照（当前快照被排除）
    match store::Store::open(db_path) {
        Ok(st) => {
            // 落盘前按「命令 + 来源 + 父进程 + 日期」压成计数行：30 万条原始
            // 事件每次审计全量重写会让库涨到 100MB+、store 阶段 30 秒。
            // 判定只需要次数/日期/父进程，离线回放同样够用。
            let stored = compact_events(&all_events);
            let rows: Vec<store::UsageEventRow> =
                stored.iter().map(store::UsageEventRow::from).collect();
            if let Err(e) = st.replace_inventory(&packages, &rows) {
                warnings.push(format!("[store] inventory save failed: {e:#}"));
            } else if let Err(e) = st.vacuum_if_bloated() {
                warnings.push(format!("[store] vacuum failed: {e:#}"));
            }
            let snapshot = Utc::now().format("%Y-%m").to_string();
            enrich_with_drift(&mut results, &st, &snapshot);
            if let Err(e) = st.save_snapshot(&snapshot, &results) {
                warnings.push(format!("[store] snapshot save failed: {e:#}"));
            }
        }
        Err(e) => warnings.push(format!("[store] open failed: {e:#}")),
    }
    mark("store");

    // 零事件即提示（不看 degraded）：提权环境下 tracker 也会报 available
    // （probe_status 只查提权不查采集），若按 degraded 判断，提权 + 采集端
    // 未装的用户会拿到「ETW: available」+ 0 事件 + 零警告——证据源静默缺失
    if etw_events == 0 {
        warnings.push(
            "[signal] no ETW events in the audit window — verdicts rely on shell history + \
             atime only (run the bundled etw-capture as administrator, or `etw-capture \
             install` for resident capture; see README)"
                .into(),
        );
    }

    // 多环境检测的可观测面：重查一遍 prefix/解释器（纯 fs 读 + 一次 py -0p，
    // 开销可忽略），让 GUI/CLI 能展示「检测到了几处 node / python」
    let detected_envs: Vec<model::DetectedEnv> = inventory::npm_global_prefixes()
        .into_iter()
        .map(|path| model::DetectedEnv {
            kind: model::EnvKind::NpmPrefix,
            path,
        })
        .chain(
            inventory::python_interpreters()
                .into_iter()
                .map(|path| model::DetectedEnv {
                    kind: model::EnvKind::Python,
                    path,
                }),
        )
        .collect();
    mark("detected-envs");

    Ok(AuditReport {
        results,
        config: config.clone(),
        detected_envs,
        warnings,
        history_sources: history.sources_used,
        history_total: history.total_entries,
        tracker,
        degraded,
        orphan_shims,
        coverage,
    })
}

/// 落盘压缩：同一命令、来源、父进程、同一天的事件合并成一行计数。
/// 这不会改变本次审计的任何判定（本次仍用原始事件），只影响离线回放库；
/// 30 万条 import/ETW 事件实测压到万级，库从 100MB+ 降到几十 MB。
fn compact_events(events: &[model::UsageEvent]) -> Vec<model::UsageEvent> {
    use std::collections::HashMap;
    // 会话和用户也进 key：同一二进制同一天被两个用户/会话跑过，不能合并成
    // 一行只留第一个 SID——那会把“谁在用”直接抹掉。多出的行数很小（本机
    // session 只有 0/1，SID 个位数），换回身份可核对。
    type Key = (
        String,
        model::SignalSource,
        Option<String>,
        String,
        Option<u32>,
        Option<String>,
    );
    let mut map: HashMap<Key, model::UsageEvent> = HashMap::new();
    for e in events {
        let key = (
            e.binary.to_ascii_lowercase(),
            e.source,
            e.parent.clone(),
            e.timestamp.format("%Y-%m-%d").to_string(),
            e.session_id,
            e.user_sid.clone(),
        );
        match map.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let row = o.get_mut();
                row.count = row.count.saturating_add(e.count.max(1));
                if e.timestamp > row.timestamp {
                    row.timestamp = e.timestamp;
                }
                if row.command_line.is_none() {
                    row.command_line = e.command_line.clone();
                }
                if row.parent_image.is_none() {
                    row.parent_image = e.parent_image.clone();
                }
                if row.image_path.is_none() {
                    row.image_path = e.image_path.clone();
                }
                row.pid = row.pid.or(e.pid);
                row.ppid = row.ppid.or(e.ppid);
                row.session_id = row.session_id.or(e.session_id);
                if row.user_sid.is_none() {
                    row.user_sid = e.user_sid.clone();
                }
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                let mut row = e.clone();
                row.count = e.count.max(1);
                v.insert(row);
            }
        }
    }
    map.into_values().collect()
}

/// 审计工具自己拉起的进程（采集子进程、自测二进制）算“使用”吗？不算。
/// ETW 的 parent 字段能识别：父进程名带 `orphan-audit`。也覆盖 binary 本身
/// 就是审计工具的情况（自测产物）。
fn is_self_tool_event(e: &model::UsageEvent) -> bool {
    let parent = e.parent.as_deref().unwrap_or("").to_ascii_lowercase();
    let parent_image = e.parent_image.as_deref().unwrap_or("").to_ascii_lowercase();
    let binary = e.binary.to_ascii_lowercase();
    let image = e.image_path.as_deref().unwrap_or("").to_ascii_lowercase();
    parent.contains("orphan-audit")
        || parent.contains("orphan_audit")
        || parent.contains("collect_timing")
        || parent_image.contains("orphan-audit")
        || parent_image.contains("orphan_audit")
        || parent_image.contains("collect_timing")
        || binary.contains("orphan-audit")
        || binary.contains("orphan_audit")
        || image.contains("orphan-audit")
        || image.contains("orphan_audit")
        || image.contains("collect_timing")
}

/// ETW 事件新鲜度警告：最新事件距 now 超过窗口的 1/4 且至少 2 天时，
/// 提示采集可能中断（窗口内仍有旧事件会让「ETW 开启」掩盖近几天的盲区）。
/// None（无事件）不在此处理——由零事件警告路径负责（etw_events == 0）。
fn stale_etw_warning(
    newest: Option<chrono::DateTime<Utc>>,
    now: chrono::DateTime<Utc>,
    since_days: u32,
) -> Option<String> {
    let newest = newest?;
    let age = now.signed_duration_since(newest).num_days().max(0);
    if age >= 2 && age * 4 > since_days as i64 {
        Some(format!(
            "[etw] newest event is {age}d old — capture may be down, recent usage could be missing"
        ))
    } else {
        None
    }
}

/// 消费端视角的 ETW 可用性：窗口内读到事件即视为可用——常驻采集写入日志后，
/// **未提权**的审计也能消费事件（旧逻辑只看 probe 的提权检查，会在这种情况下
/// 误报「no ETW events available」）。读不到事件才回退环境探测（提权/平台检查）。
fn tracker_from_log_events(etw_events: usize) -> etw::TrackerStatus {
    if etw_events > 0 {
        etw::TrackerStatus {
            available: true,
            reason: None,
        }
    } else {
        etw::probe_status()
    }
}

/// 仅从已持久化的库生成报告（离线模式，GUI 可用）。
/// 用库中真实事件重建判定——若用空事件集，所有包必然判 Unused（误导清理决策）。
pub fn report_from_store(db_path: &Path, config: &AuditConfig) -> Result<AuditReport> {
    let st = store::Store::open(db_path)?;
    let packages = st.packages()?;
    let events = st.events()?;
    // shell 配置索引不做持久化（其价值在实时采集），离线重估只依赖事件信号
    let empty_index = std::collections::HashMap::new();
    // history_total 未单独持久化，用库中历史事件数近似（只影响自适应 active 阈值）
    let history_total: u32 = events
        .iter()
        .filter(|e| e.source == model::SignalSource::History)
        .map(|e| e.count)
        .sum();
    let mut events = events;
    // 离线重估同样应用扫盘折扣：库里的 atime 事件带着同样的扫盘形态
    // 离线重估同样先应用探测爆发折扣再应用扫盘折扣（顺序语义见 audit_with_paths 2d/2e）
    let probed = signals::discount_probe_bursts(&mut events);
    let mut warnings = vec!["[offline] loaded from store; re-run audit to refresh signals".into()];
    if probed > 0 {
        warnings.push(format!(
            "[etw] {probed} one-shot executions look like an automated probe burst; discounted"
        ));
    }
    let swept = signals::discount_swept_atimes(&mut events);
    if swept > 0 {
        warnings.push(format!(
            "[atime] {swept} access-time hits look like scanner sweeps; discounted"
        ));
    }
    let mut results = verdict::evaluate_all(
        &packages,
        &events,
        &empty_index,
        config,
        history_total,
        Utc::now(),
    );
    let audit_now = Utc::now();
    let window_start = audit_now - chrono::Duration::days(config.since_days as i64);
    let coverage = coverage::CoverageLedger::offline(window_start, audit_now, &events);
    mark_unverifiable(&mut results, &coverage);
    if results.iter().any(|r| r.usage_unverifiable) {
        warnings.push(
            "[coverage] offline mode has no live observer — unused packages are marked \
             “无法判断”, not removal candidates"
                .into(),
        );
    }
    // 离线重估同样扫残骸：残骸是文件系统事实，不依赖事件信号
    let orphan_shims = inventory::npm_orphan_shims();
    if !orphan_shims.is_empty() {
        warnings.push(format!(
            "[npm] {} orphan shim set(s) — launchers whose package is gone (see clean script)",
            orphan_shims.len()
        ));
    }
    Ok(AuditReport {
        results,
        config: config.clone(),
        warnings,
        history_sources: vec![],
        history_total,
        tracker: etw::probe_status(),
        degraded: true,
        // 离线模式不做环境探测（无采集发生，展示上次审计的包集即可）
        detected_envs: Vec::new(),
        orphan_shims,
        coverage,
    })
}

/// 组装某包某 bin 的 atime 探测候选路径。
/// 各管理器 install_path 语义不同（cargo 即 bin 目录、npm 是 node_modules/<pkg>、
/// pip 是 site-packages、uv/pipx 是 venv 根），bin 目录须按管理器推断；
/// 不存在的路径由 probe_atime 静默跳过。
fn atime_candidate_paths(p: &model::Package, bin: &str) -> Vec<PathBuf> {
    let Some(root) = p.install_path.as_ref() else {
        return Vec::new();
    };
    let dirs: Vec<PathBuf> = match p.manager {
        // cargo: install_path 即 ~/.cargo/bin
        model::Manager::Cargo => vec![root.clone()],
        // npm: install_path 是 <prefix>/node_modules/<pkg>；shim 在 prefix 根（Windows）或 <prefix>/bin（Unix）
        model::Manager::Npm => root
            .parent()
            .and_then(Path::parent)
            .map(|prefix| vec![prefix.to_path_buf(), prefix.join("bin")])
            .unwrap_or_default(),
        // pip: install_path 是 site-packages 目录，入口位置随布局而异——
        // venv/系统布局 <root>\Lib\site-packages → 入口在两层父目录 <root>\Scripts
        // （Unix 为 <venv>/lib/pythonX.Y/site-packages → <venv>/bin）；
        // 用户级布局 %APPDATA%\Python\Python313\site-packages → 入口在**一层**
        // 父目录 Python313\Scripts（2026-11-19 实测，无伴随解释器）。两种候选
        // 都拼上，不存在的路径由 probe_atime 静默跳过
        model::Manager::Pip => {
            let mut dirs = Vec::new();
            if let Some(env_root) = root.parent().and_then(Path::parent) {
                dirs.push(env_root.join("Scripts"));
                dirs.push(env_root.join("bin"));
            }
            if let Some(user_root) = root.parent() {
                dirs.push(user_root.join("Scripts"));
            }
            dirs
        }
        // uv/pipx: install_path 即 venv 根（uv 来自 `uv tool list` 的 (path) 段，
        // pipx 按 <PIPX_HOME>/venvs/<name> 推断）；入口同样在 Scripts/ 与 bin/
        model::Manager::Uv | model::Manager::Pipx => {
            vec![root.join("Scripts"), root.join("bin")]
        }
        // winget 便携包：install_path 即包目录，二进制直接在其中（无 Scripts/bin 层级）
        model::Manager::Winget => vec![root.clone()],
        // 其余管理器（go/brew/scoop）采集层未记录 install_path 或无固定布局，跳过
        _ => Vec::new(),
    };
    dirs.into_iter()
        .flat_map(|d| {
            [
                d.join(format!("{bin}.exe")),
                d.join(format!("{bin}.cmd")),
                d.join(format!("{bin}.ps1")),
                d.join(bin),
            ]
        })
        .collect()
}

/// 枚举 npm 包 `bin/` 目录下的入口脚本路径（.js/.mjs/.cjs，跳过 .d.ts）。
/// IDE/agent 常以 `node <pkg>/bin/xxx.js` 直接调起工具（如 Trae CN 调
/// tokentracker，prefix 下的 .cmd/.ps1 shim 完全不被触碰），且 bin 映射里
/// 命令名可与脚本名不同（`{"foo-cli": "bin/foo.js"}`）——逐 bin 拼路径
/// 覆盖不到，只能按包整体枚举。目录缺失返回空（探测静默跳过）。
fn npm_bin_scripts(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root.join("bin")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            if name.ends_with(".d.ts") {
                return false; // 类型声明不是入口
            }
            matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("js" | "mjs" | "cjs")
            )
        })
        .collect()
}

/// 兜底填充安装时间：采集器未提供 installed_at 的包，用其任一二进制文件的
/// 最早创建时间近似（安装即写文件）。只填空缺，不覆盖采集器的精确值；
/// 拿不到创建时间的包保持 None（不视为新装）。
fn fill_installed_at(packages: &mut [model::Package]) {
    for p in packages.iter_mut() {
        if p.installed_at.is_some() {
            continue;
        }
        let earliest = p
            .binaries
            .iter()
            .flat_map(|b| atime_candidate_paths(p, b))
            .filter_map(|path| std::fs::metadata(&path).ok()?.created().ok())
            .min();
        if let Some(c) = earliest {
            p.installed_at = Some(c.into());
        }
    }
}

/// 给 unused 打「证据不可观测」标记：
/// - 有命令入口的包（可执行文件）：需要 ETW 进程通道覆盖整个窗口；
/// - 纯库（没有命令入口）：需要 import 钩子覆盖整个窗口。
///
/// 覆盖不足时，`usage_unverifiable` 为真，actions/GUI 都不会把它当可删候选。
fn mark_unverifiable(results: &mut [VerdictResult], coverage: &coverage::CoverageLedger) {
    let process_ok = coverage.sufficient(coverage::Channel::Process);
    let import_ok = coverage.sufficient(coverage::Channel::Import);
    for r in results {
        if r.verdict != model::Verdict::Unused {
            continue;
        }
        let needs_import = r.package.binaries.is_empty();
        if (needs_import && !import_ok) || (!needs_import && !process_ok) {
            r.usage_unverifiable = true;
        }
    }
}

/// 漂移富化：连续 `DRIFT_MIN_SNAPSHOTS` 个历史快照均判 unused 的包，
/// 在证据链追加漂移证据。判定档位不变（unused 仍是 unused），但把
/// 「本月恰好没跑」与「长期没人用」区分开——后者清理置信度显著更高。
fn enrich_with_drift(
    results: &mut [model::VerdictResult],
    st: &store::Store,
    current_snapshot: &str,
) {
    /// 触发漂移证据所需的连续 unused 快照数。
    const DRIFT_MIN_SNAPSHOTS: u32 = 3;
    for r in results.iter_mut() {
        if r.verdict != model::Verdict::Unused {
            continue;
        }
        let Ok(streak) = st.unused_streak_months(
            &r.package.name,
            r.package.manager.as_str(),
            current_snapshot,
        ) else {
            continue;
        };
        if streak >= DRIFT_MIN_SNAPSHOTS {
            r.evidence.push(model::Evidence::new(
                model::SignalSource::Drift,
                format!("unused in {streak} consecutive snapshots"),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use model::{Manager, Package, SignalSource, Verdict};

    #[test]
    fn compact_events_merges_same_day_and_keeps_max_time() {
        let day = Utc.with_ymd_and_hms(2026, 12, 1, 8, 0, 0).unwrap();
        let mut a = model::UsageEvent::new("fitz", day, SignalSource::Import);
        a.count = 2;
        let mut b = model::UsageEvent::new(
            "FITZ",
            day + chrono::Duration::hours(3),
            SignalSource::Import,
        );
        b.count = 3;
        let c = model::UsageEvent::new(
            "fitz",
            day + chrono::Duration::days(1),
            SignalSource::Import,
        );
        let expected = b.timestamp;
        let out = compact_events(&[a, b, c]);
        assert_eq!(out.len(), 2);
        let merged = out.iter().find(|e| e.timestamp == expected).unwrap();
        assert_eq!(merged.count, 5);
        assert_eq!(merged.binary.to_ascii_lowercase(), "fitz");
    }

    #[test]
    fn compact_events_keeps_distinct_sessions_and_sids() {
        let day = Utc.with_ymd_and_hms(2026, 12, 1, 8, 0, 0).unwrap();
        let mut a = model::UsageEvent::new("python", day, SignalSource::Etw);
        a.session_id = Some(1);
        a.user_sid = Some("S-1-5-21-a".into());
        let mut b = model::UsageEvent::new("python", day, SignalSource::Etw);
        b.session_id = Some(2);
        b.user_sid = Some("S-1-5-21-b".into());
        let c = model::UsageEvent::new("python", day, SignalSource::Etw);
        let out = compact_events(&[a, b, c]);
        // 三个会话/身份不能合并成一行；否则第一个 SID 会盖掉另外两个
        assert_eq!(out.len(), 3);
        assert!(out
            .iter()
            .any(|e| e.user_sid.as_deref() == Some("S-1-5-21-a")));
        assert!(out
            .iter()
            .any(|e| e.user_sid.as_deref() == Some("S-1-5-21-b")));
        assert!(out.iter().any(|e| e.user_sid.is_none()));
    }

    #[test]
    fn self_tool_events_are_recognized() {
        let mut e = model::UsageEvent::new("uv", Utc::now(), SignalSource::Etw);
        e.parent = Some("orphan-audit-fixed.exe".into());
        assert!(is_self_tool_event(&e));
        let mut user = model::UsageEvent::new("uv", Utc::now(), SignalSource::Etw);
        user.parent = Some("powershell.exe".into());
        assert!(!is_self_tool_event(&user));
        let self_bin = model::UsageEvent::new("orphan-audit", Utc::now(), SignalSource::Etw);
        assert!(is_self_tool_event(&self_bin));
    }

    #[test]
    fn atime_candidates_per_manager() {
        // cargo: install_path 即 bin 目录
        let mut cargo = Package::new("rg", Manager::Cargo);
        cargo.install_path = Some(PathBuf::from(r"C:\u\.cargo\bin"));
        assert_eq!(
            atime_candidate_paths(&cargo, "rg"),
            vec![
                PathBuf::from(r"C:\u\.cargo\bin\rg.exe"),
                PathBuf::from(r"C:\u\.cargo\bin\rg.cmd"),
                PathBuf::from(r"C:\u\.cargo\bin\rg.ps1"),
                PathBuf::from(r"C:\u\.cargo\bin\rg"),
            ]
        );

        // npm: node_modules/<pkg> -> prefix 根（Windows .cmd/.ps1 shim）与 prefix/bin（Unix）
        let mut npm = Package::new("t", Manager::Npm);
        npm.install_path = Some(PathBuf::from(r"C:\npm\node_modules\t"));
        let c = atime_candidate_paths(&npm, "t");
        assert!(c.contains(&PathBuf::from(r"C:\npm\t.cmd")));
        assert!(c.contains(&PathBuf::from(r"C:\npm\t.ps1")));
        assert!(c.contains(&PathBuf::from(r"C:\npm\bin\t.exe")));

        // pip: site-packages -> 同级 venv Scripts/
        let mut pip = Package::new("p", Manager::Pip);
        pip.install_path = Some(PathBuf::from(r"C:\py\Lib\site-packages"));
        let c = atime_candidate_paths(&pip, "p");
        assert!(c.contains(&PathBuf::from(r"C:\py\Scripts\p.exe")));

        // 用户级 site-packages：入口在一层父目录 Python313\Scripts（实测布局），
        // 而非两层父目录 Python\Scripts（回归：旧实现只拼两层，用户级包全部漏探测）
        let mut user_pip = Package::new("u", Manager::Pip);
        user_pip.install_path = Some(PathBuf::from(
            r"C:\Users\u\AppData\Roaming\Python\Python313\site-packages",
        ));
        let c = atime_candidate_paths(&user_pip, "dotenv");
        assert!(c.contains(&PathBuf::from(
            r"C:\Users\u\AppData\Roaming\Python\Python313\Scripts\dotenv.exe"
        )));

        // uv/pipx: install_path 即 venv 根 -> Scripts/ 与 bin/
        let mut uv = Package::new("u", Manager::Uv);
        uv.install_path = Some(PathBuf::from(r"C:\uv\tools\u"));
        let c = atime_candidate_paths(&uv, "u");
        assert!(c.contains(&PathBuf::from(r"C:\uv\tools\u\Scripts\u.exe")));
        assert!(c.contains(&PathBuf::from(r"C:\uv\tools\u\bin\u.exe")));
        let mut pipx = Package::new("x", Manager::Pipx);
        pipx.install_path = Some(PathBuf::from(r"C:\pipx\venvs\x"));
        assert!(atime_candidate_paths(&pipx, "x")
            .contains(&PathBuf::from(r"C:\pipx\venvs\x\Scripts\x.exe")));

        // 采集层未记录 install_path -> 无候选（而非拼出错误路径）
        let bare = Package::new("u", Manager::Uv);
        assert!(atime_candidate_paths(&bare, "u").is_empty());
    }

    #[test]
    fn npm_bin_scripts_enumerates_entry_scripts_only() {
        let dir = std::env::temp_dir().join(format!("oa_npm_scripts_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("tracker.js"), "// entry").unwrap();
        std::fs::write(bin.join("run.mjs"), "// entry").unwrap();
        std::fs::write(bin.join("x.cjs"), "// entry").unwrap();
        std::fs::write(bin.join("notes.txt"), "not a script").unwrap();
        std::fs::write(bin.join("types.d.ts"), "types").unwrap();
        std::fs::write(
            dir.join("main.js"),
            "// main 被编辑器打开不等于执行，不采包根脚本",
        )
        .unwrap();
        std::fs::create_dir_all(bin.join("nested.js")).unwrap(); // 目录即使叫 *.js 也不是脚本
        let mut scripts = npm_bin_scripts(&dir);
        scripts.sort();
        assert_eq!(
            scripts,
            vec![
                bin.join("run.mjs"),
                bin.join("tracker.js"),
                bin.join("x.cjs")
            ]
        );
        // bin/ 不存在 → 空（探测静默跳过）
        assert!(npm_bin_scripts(&dir.join("no_such_pkg")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_etw_warning_thresholds() {
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        let d = |n: i64| now - chrono::Duration::days(n);
        // 30 天窗口：8 天前（>1/4 且 >=2）→ 警告；5 天前（未超 1/4）→ 无
        assert!(stale_etw_warning(Some(d(8)), now, 30).is_some());
        assert!(stale_etw_warning(Some(d(5)), now, 30).is_none());
        // 1 天前：采集健康
        assert!(stale_etw_warning(Some(d(1)), now, 30).is_none());
        // 4 天窗口：2 天前（超 1/4 且 >=2）→ 警告
        assert!(stale_etw_warning(Some(d(2)), now, 4).is_some());
        // 无事件：交给 degraded 路径，此处不警告
        assert!(stale_etw_warning(None, now, 30).is_none());
        // 未来时间戳（时钟偏差）：age 归 0，不警告
        assert!(stale_etw_warning(Some(now + chrono::Duration::days(1)), now, 30).is_none());
    }

    #[test]
    fn tracker_from_log_events_prefers_consumed_events_over_probe() {
        // 窗口内读到事件 → 可用（常驻采集写入日志后，未提权的审计也能消费；
        // 旧逻辑只看 probe 的提权检查，会在此误报降级）
        let t = tracker_from_log_events(3);
        assert!(t.available);
        assert!(t.reason.is_none());
        // 读不到事件 → 与环境探测结果一致（提权与否因环境而异，断言等值即可）
        assert_eq!(tracker_from_log_events(0), etw::probe_status());
    }

    #[test]
    fn enrich_with_drift_appends_evidence_after_three_unused_snapshots() {
        let dir = std::env::temp_dir().join(format!("oa_drift_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = store::Store::open(&dir.join("t.db")).unwrap();
        let mk = |name: &str, v: Verdict| VerdictResult {
            package: Package::new(name, Manager::Cargo),
            verdict: v,
            interactive_hits: 0,
            last_exec_days_ago: None,
            in_shell_config: false,
            newly_installed: false,
            usage_unverifiable: false,
            identity: None,
            evidence: vec![],
        };
        // 历史：06 active，07/08 unused —— 截至 2026-09 连续 streak=2，不触发
        st.save_snapshot("2026-06", &[mk("dusty", Verdict::Active)])
            .unwrap();
        st.save_snapshot("2026-07", &[mk("dusty", Verdict::Unused)])
            .unwrap();
        st.save_snapshot("2026-08", &[mk("dusty", Verdict::Unused)])
            .unwrap();
        let mut results = vec![mk("dusty", Verdict::Unused)];
        enrich_with_drift(&mut results, &st, "2026-09");
        assert!(results[0].evidence.is_empty(), "streak=2 must not trigger");

        // 09 也 unused —— 截至 2026-10 streak=3，触发；档位不变，非 unused 不加
        st.save_snapshot("2026-09", &[mk("dusty", Verdict::Unused)])
            .unwrap();
        let mut results = vec![mk("dusty", Verdict::Unused), mk("busy", Verdict::Active)];
        enrich_with_drift(&mut results, &st, "2026-10");
        assert_eq!(results[0].verdict, Verdict::Unused); // 档位不被富化改变
        assert!(results[0]
            .evidence
            .iter()
            .any(|e| e.source == SignalSource::Drift && e.detail.contains("3 consecutive")));
        assert!(
            results[1].evidence.is_empty(),
            "non-unused gets no drift evidence"
        );
        drop(st); // 释放 SQLite 连接后才能删目录（Windows WAL 占用）
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fill_installed_at_uses_binary_creation_and_keeps_existing() {
        let dir = std::env::temp_dir().join(format!("oa_fia_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin").join("tool.exe"), "bin").unwrap();

        let mut p = Package::new("tool", Manager::Cargo);
        p.install_path = Some(dir.join("bin"));
        p.binaries = vec!["tool".into()];
        let mut pkgs = vec![p];
        fill_installed_at(&mut pkgs);
        assert!(
            pkgs[0].installed_at.is_some(),
            "creation time must be filled"
        );

        // 已有精确值不被兜底覆盖
        let preset = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
        let mut q = Package::new("keep", Manager::Cargo);
        q.install_path = Some(dir.join("bin"));
        q.binaries = vec!["tool".into()];
        q.installed_at = Some(preset);
        let mut pkgs = vec![q];
        fill_installed_at(&mut pkgs);
        assert_eq!(pkgs[0].installed_at, Some(preset));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn installed_at_survives_store_roundtrip() {
        let store = store::Store::in_memory().unwrap();
        let when = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let mut p = Package::new("dusty", Manager::Cargo);
        p.installed_at = Some(when);
        store.replace_inventory(&[p], &[]).unwrap();
        let back = store.packages().unwrap();
        assert_eq!(back[0].installed_at, Some(when));
    }

    #[test]
    fn dependency_edges_survive_store_roundtrip() {
        let store = store::Store::in_memory().unwrap();
        let mut p = Package::new("numpy", Manager::Pip);
        p.requires = vec!["python-dateutil".into()];
        p.required_by = vec!["torch".into(), "purelib".into()];
        p.is_dependency = true;
        store.replace_inventory(&[p], &[]).unwrap();
        let back = store.packages().unwrap();
        assert_eq!(back[0].requires, vec!["python-dateutil"]);
        assert_eq!(back[0].required_by, vec!["torch", "purelib"]);
        assert!(back[0].is_dependency);
    }

    #[test]
    fn usage_event_v2_fields_survive_store_roundtrip() {
        let store = store::Store::in_memory().unwrap();
        let mut ev = UsageEvent::new("uv", Utc::now(), SignalSource::Etw);
        ev.parent = Some("pwsh.exe".into());
        ev.pid = Some(4242);
        ev.ppid = Some(100);
        ev.image_path = Some(r"C:\Tools\uv.exe".into());
        ev.parent_image = Some(r"C:\Program Files\PowerShell\7\pwsh.exe".into());
        ev.session_id = Some(1);
        ev.user_sid = Some("S-1-5-21-1".into());
        store
            .replace_inventory(&[], &[store::UsageEventRow::from(&ev)])
            .unwrap();
        let back = store.events().unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].pid, Some(4242));
        assert_eq!(back[0].ppid, Some(100));
        assert_eq!(back[0].image_path, ev.image_path);
        assert_eq!(back[0].parent_image, ev.parent_image);
        assert_eq!(back[0].session_id, Some(1));
        assert_eq!(back[0].user_sid.as_deref(), Some("S-1-5-21-1"));
    }

    #[test]
    fn json_v2_candidate_requires_unused_observable_and_removable() {
        let vr = |verdict, unverifiable| {
            let mut p = Package::new("tool", Manager::Cargo);
            p.binaries = vec!["tool".into()];
            VerdictResult {
                package: p,
                verdict,
                interactive_hits: 0,
                last_exec_days_ago: None,
                in_shell_config: false,
                newly_installed: false,
                usage_unverifiable: unverifiable,
                identity: None,
                evidence: vec![],
            }
        };
        assert!(AuditReport::json_removal_candidate(&vr(
            model::Verdict::Unused,
            false
        )));
        assert!(!AuditReport::json_removal_candidate(&vr(
            model::Verdict::Active,
            false
        )));
        assert!(!AuditReport::json_removal_candidate(&vr(
            model::Verdict::Unused,
            true
        )));
    }

    #[test]
    fn report_from_store_uses_persisted_events() {
        let dir = std::env::temp_dir().join(format!("oa_store_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");

        let st = store::Store::open(&db).unwrap();
        let mut p = Package::new("dusty", Manager::Cargo);
        p.binaries = vec!["dusty".into()];
        let mut ev = UsageEvent::new("dusty", Utc::now(), SignalSource::History);
        ev.count = 5;
        st.replace_inventory(&[p], &[store::UsageEventRow::from(&ev)])
            .unwrap();

        // 5 次历史命中 >= 自适应阈值（3）-> active；若误用空事件集会判 unused
        let report = report_from_store(&db, &AuditConfig::default()).unwrap();
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].verdict, model::Verdict::Active);
        drop(st); // 先释放 SQLite 连接；WAL 文件被占用时 Windows 无法删除目录
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn json_v2_snapshot_keeps_schema_identity_and_removal_shape() {
        let start = Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let mut p = Package::new("dusty", Manager::Cargo);
        p.binaries = vec!["dusty".into()];
        let r = VerdictResult {
            package: p,
            verdict: Verdict::Unused,
            interactive_hits: 0,
            last_exec_days_ago: Some(2),
            in_shell_config: false,
            newly_installed: false,
            usage_unverifiable: false,
            identity: Some(model::UsageIdentity {
                sessions: vec![1],
                user_sids: vec!["S-1-5-21-1".into()],
            }),
            evidence: vec![model::Evidence::new(SignalSource::Etw, "executed 1x")],
        };
        let report = AuditReport {
            results: vec![r],
            config: AuditConfig::default(),
            warnings: vec![],
            history_sources: vec![],
            history_total: 1000,
            tracker: etw::TrackerStatus::default(),
            degraded: false,
            detected_envs: vec![],
            orphan_shims: vec![],
            coverage: coverage::CoverageLedger::offline(start, end, &[]),
        };

        let v = report.to_json_v2();
        assert_eq!(v["schema"], 2);
        assert_eq!(
            v["results"][0]["identity"],
            serde_json::json!({
                "sessions": [1],
                "user_sids": ["S-1-5-21-1"],
            })
        );
        assert_eq!(
            v["removal"],
            serde_json::json!([{
                "name": "dusty",
                "manager": "cargo",
                "verdict": "unused",
                "candidate": true,
                "reason": "unused and removable",
            }])
        );
        assert_eq!(v["coverage"]["process"]["status"], "unobserved");
        assert_eq!(v["coverage"]["window_start"], start.to_rfc3339());
        assert_eq!(v["coverage"]["window_end"], end.to_rfc3339());
        assert_eq!(v["warnings"], serde_json::json!([]));
    }
}
