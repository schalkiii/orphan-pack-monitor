//! 五档判定引擎：纯函数式，输入包 + 使用事件集合，输出判定与证据链。
//!
//! 核心信条（继承自 shelfware 的经验教训）：
//! 1. 规则顺序就是正确性。active -> indirect -> rare -> integration -> unused，
//!    每一条规则的存在都是为了把包从错误的 unused 中「救出来」。
//!    重排规则会立刻开始产生误报。
//! 2. 一个包只有在所有信号全部静默时才能判 unused。
//! 3. 每行判定必须携带证据，让用户可以反驳判定，而不是盲目相信。

use crate::model::{
    basename, AuditConfig, Evidence, Package, SignalSource, UsageEvent, UsageIdentity, Verdict,
    VerdictResult,
};
use crate::role::ProcessRole;
use chrono::{DateTime, Utc};
use std::collections::BTreeSet;

/// 把一条真实使用事件携带的会话/用户记进集合。缺字段就跳过，不猜。
fn remember_identity(ev: &UsageEvent, sessions: &mut BTreeSet<u32>, users: &mut BTreeSet<String>) {
    if let Some(session) = ev.session_id {
        sessions.insert(session);
    }
    if let Some(sid) = &ev.user_sid {
        if !sid.is_empty() {
            users.insert(sid.clone());
        }
    }
}

/// 自适应活动阈值：每 1000 条历史命令计 1 次，钳制到 [3, 50]。
/// 新机器历史少，不能用和多年老机器一样的门槛。
pub fn adaptive_active_hits(total_history_entries: u32) -> u32 {
    (total_history_entries / 1000).clamp(3, 50)
}

/// 判定单个包。
///
/// `events` 是与该包任一二进制关联的所有事件；调用方（verdict 层的
/// `evaluate_all`）负责先做 bin 名匹配过滤。
/// `history_total` 是全机器的历史命令总数，用于自适应阈值。
/// `now` 由调用方注入，便于测试固定时间。
pub fn evaluate(
    package: &Package,
    events: &[UsageEvent],
    shell_config_mentions: &[String],
    config: &AuditConfig,
    history_total: u32,
    now: DateTime<Utc>,
) -> VerdictResult {
    let mut evidence: Vec<Evidence> = Vec::new();

    // since 窗口判定（提前定义：事件循环里 ETW 计数就要用它过滤）
    let in_window = |t: DateTime<Utc>| {
        let age = now.signed_duration_since(t).num_days();
        age >= 0 && age <= config.since_days as i64
    };

    // 按来源归类事件，同时统计最近时间与命中数
    let mut interactive_hits: u32 = 0;
    let mut last_exec: Option<DateTime<Utc>> = None;
    let mut history_hits: u32 = 0;
    let mut etw_hits: u32 = 0;
    let mut import_hits: u32 = 0;
    let mut atime_hit = false;
    let mut indirect_parent: Option<String> = None;
    let mut identity_sessions: BTreeSet<u32> = BTreeSet::new();
    let mut identity_users: BTreeSet<String> = BTreeSet::new();

    for ev in events {
        let count = ev.count.max(1);
        match ev.source {
            SignalSource::History | SignalSource::Wrapped => {
                history_hits += count;
                interactive_hits += count;
            }
            SignalSource::Etw => {
                // 只统计窗口内事件：窗口外的旧执行不进证据链——
                // "executed 5x" 若混入半年前的旧事件会误导「近期」语义
                if !in_window(ev.timestamp) {
                    continue;
                }
                // 扫描器/安装器的访问不是「使用」：直接跳过，既不计数也不进证据
                let role = ev
                    .parent_image
                    .as_deref()
                    .or(ev.parent.as_deref())
                    .map(|p| ProcessRole::of(p, ev.command_line.as_deref()))
                    .unwrap_or(ProcessRole::Unknown);
                if role.is_noise() {
                    continue;
                }
                remember_identity(ev, &mut identity_sessions, &mut identity_users);
                etw_hits += count;
                // 执行证据取所有执行类事件的最新时间
                if last_exec.is_none_or(|t| ev.timestamp > t) {
                    last_exec = Some(ev.timestamp);
                }
                // 父进程不是交互 shell -> 间接调用线索（标明角色，便于反驳）
                if let Some(parent) = &ev.parent {
                    if role != ProcessRole::Human && indirect_parent.is_none() {
                        indirect_parent = Some(format!("{parent} ({})", role.label_cn()));
                    }
                }
            }
            SignalSource::Import => {
                // 与 ETW 同为窗口内执行证据：import 即真实使用（模块被加载），
                // 归因到包由采集层完成（钩子天然按包；cmdline 经路径/top_level 映射）
                if !in_window(ev.timestamp) {
                    continue;
                }
                remember_identity(ev, &mut identity_sessions, &mut identity_users);
                import_hits += count;
                if last_exec.is_none_or(|t| ev.timestamp > t) {
                    last_exec = Some(ev.timestamp);
                }
            }
            SignalSource::Atime => {
                atime_hit = true;
                if last_exec.is_none_or(|t| ev.timestamp > t) {
                    last_exec = Some(ev.timestamp);
                }
            }
            SignalSource::ShellConfig | SignalSource::Alias => {
                // 这两类单独走 shell_config_mentions，此处仅计数展示
            }
            // 漂移不出现在 UsageEvent（只用于证据链富化，见 lib::enrich_with_drift），
            // 事件流里出现该来源属于异常数据，忽略即可
            SignalSource::Drift => {}
        }
    }

    // 组织证据链（按强度排序，UI 直接展示）
    if history_hits > 0 {
        evidence.push(
            // last_seen 恒为 None：纯文本历史无逐条时间戳（mtime 是整批近似值），
            // 展示具体日期会误导，故 history 证据只报次数不报时间。
            Evidence::new(SignalSource::History, format!("typed {history_hits}x"))
                .with_last(None)
                .with_hits(history_hits),
        );
    }
    if etw_hits > 0 {
        let detail = match &indirect_parent {
            Some(p) => format!("executed {etw_hits}x via {p}"),
            None => format!("executed {etw_hits}x"),
        };
        evidence.push(
            Evidence::new(SignalSource::Etw, detail)
                .with_last(last_exec)
                .with_hits(etw_hits),
        );
    }
    if import_hits > 0 {
        evidence.push(
            Evidence::new(SignalSource::Import, format!("imported {import_hits}x"))
                .with_last(last_exec)
                .with_hits(import_hits),
        );
    }
    if atime_hit {
        evidence.push(
            Evidence::new(SignalSource::Atime, "binary access time touched").with_last(last_exec),
        );
    }
    if !shell_config_mentions.is_empty() {
        evidence.push(Evidence::new(
            SignalSource::ShellConfig,
            format!("in shell config: {}", shell_config_mentions.join(", ")),
        ));
    }

    let threshold = config
        .active_hits
        .unwrap_or_else(|| adaptive_active_hits(history_total));
    let has_recent_exec = last_exec.is_some_and(in_window);
    let in_shell_config = !shell_config_mentions.is_empty();

    // === 规则按优先级顺序判定，命中即停 ===

    // 规则 1: active —— 交互次数足够多，毫无疑问。
    // 计数是**全时段**历史（不按窗口过滤）：这是刻意的设计权衡——历史插值
    // 时间戳有误差，用它过滤会把真在用的包误降到 rare（误入清理候选，
    // 最危险方向）；宁可让「过去密集敲过、近期零使用」的包停留在 active
    // （偏保守）。窗口内的「近期没跑」由规则 2/3 的执行证据与 GUI 的
    // Last run 字段另行呈现。
    let verdict = if interactive_hits >= threshold {
        Verdict::Active
    }
    // 规则 2: indirect —— 近期执行过（含 ETW/atime），即使是脚本/agent 触发的
    // 注意：这条放在 history 计数判断之前，因为「昨天真的跑了」比「你很少敲」更强
    else if has_recent_exec {
        Verdict::Indirect
    }
    // 规则 3: rare —— 历史里出现过，但最近窗口内没跑过
    else if history_hits > 0 {
        Verdict::Rare
    }
    // 规则 4: integration —— 没跑过，但被 shell 配置引用
    else if in_shell_config {
        Verdict::Integration
    }
    // 规则 5: unused —— 所有信号全静默
    else {
        Verdict::Unused
    };

    let last_exec_days_ago =
        last_exec.map(|t| now.signed_duration_since(t).num_days().max(0) as u32);

    // 新装观察期：安装时间在 since 窗口内。观察期不改变判定档位，
    // 只在处置层把包挡在清理候选外（见 actions / GUI 预览）。
    let newly_installed = package.installed_at.is_some_and(|t| {
        now.signed_duration_since(t).num_days().max(0) <= config.since_days as i64
    });

    let identity = if identity_sessions.is_empty() && identity_users.is_empty() {
        None
    } else {
        Some(UsageIdentity {
            sessions: identity_sessions.into_iter().collect(),
            user_sids: identity_users.into_iter().collect(),
        })
    };

    VerdictResult {
        package: package.clone(),
        verdict,
        interactive_hits,
        last_exec_days_ago,
        in_shell_config,
        newly_installed,
        // 证据可观测性由编排层（lib.rs）按「钩子是否覆盖窗口」统一打标——
        // 单包判定只管信号，不知道全局观测者是否存在
        usage_unverifiable: false,
        identity,
        evidence,
    }
}

/// 批量判定：把事件按包归并，一次算出全部结果。
pub fn evaluate_all(
    packages: &[Package],
    events: &[UsageEvent],
    shell_config_index: &std::collections::HashMap<String, Vec<String>>,
    config: &AuditConfig,
    history_total: u32,
    now: DateTime<Utc>,
) -> Vec<VerdictResult> {
    // 先把事件按命令名（basename、小写）分桶一次。旧实现对每个包都扫一遍
    // 全量事件（369 包 × 29 万事件 = 1 亿次字符串比较，实测 verdict 阶段 95 秒）。
    // 现在的匹配语义与 Package::owns_binary 完全一致：命令名取 basename 后小写。
    let mut by_command: std::collections::HashMap<String, Vec<&UsageEvent>> =
        std::collections::HashMap::new();
    for e in events {
        by_command
            .entry(basename(&e.binary).to_ascii_lowercase())
            .or_default()
            .push(e);
    }
    packages
        .iter()
        // 依赖包不再在这里丢弃：阶段 1 起它们要可见（否则「为什么还在」永远
        // 回答不了）。处置层（actions/GUI）负责把依赖挡在可删候选外。
        // 忽略列表：包名或任一 bin 名匹配即跳过
        .filter(|p| {
            !config.ignore.iter().any(|ig| {
                let ig = basename(ig);
                basename(&p.name) == ig || p.binaries.iter().any(|b| basename(b) == ig)
            })
        })
        .filter(|p| config.managers.is_empty() || config.managers.contains(&p.manager))
        .map(|p| {
            let mut keys: std::collections::HashSet<String> = std::collections::HashSet::new();
            for key in p.binaries.iter().chain(std::iter::once(&p.name)) {
                keys.insert(basename(key).to_ascii_lowercase());
            }
            let matched_events: Vec<UsageEvent> = keys
                .iter()
                .flat_map(|k| by_command.get(k).into_iter().flatten())
                .map(|e| (*e).clone())
                .collect();

            // shell 配置引用：任一 bin 名或包名在索引里。
            // 索引键统一小写（见 signals::index_config_line），查询侧同样小写化。
            let mut mentions: Vec<String> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for key in p.binaries.iter().chain(std::iter::once(&p.name)) {
                if let Some(locs) = shell_config_index.get(&basename(key).to_ascii_lowercase()) {
                    for loc in locs {
                        if seen.insert(loc.clone()) {
                            mentions.push(loc.clone());
                        }
                    }
                }
            }
            mentions.sort();

            evaluate(p, &matched_events, &mentions, config, history_total, now)
        })
        .collect()
}

/// 是否为交互式 shell（这些父进程下的 ETW 事件算「可能是用户直接调用」）。
/// pub(crate)：signals::discount_probe_bursts 用同一名单区分「用户快速连打」
/// 与「自动化包装器批量探测」。
pub(crate) fn is_interactive_shell(parent: &str) -> bool {
    ProcessRole::of(parent, None) == ProcessRole::Human
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Manager;
    use chrono::TimeZone;

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 18, 0, 0, 0).unwrap()
    }

    fn pkg(name: &str, bin: &str) -> Package {
        let mut p = Package::new(name, Manager::Cargo);
        p.binaries.push(bin.into());
        p
    }

    #[test]
    fn adaptive_threshold_is_clamped() {
        assert_eq!(adaptive_active_hits(0), 3);
        assert_eq!(adaptive_active_hits(1000), 3);
        assert_eq!(adaptive_active_hits(10_000), 10);
        assert_eq!(adaptive_active_hits(1_000_000), 50);
    }

    #[test]
    fn all_silent_is_unused() {
        let r = evaluate(
            &pkg("dusty-tool", "dusty"),
            &[],
            &[],
            &AuditConfig::default(),
            1000,
            fixed_now(),
        );
        assert_eq!(r.verdict, Verdict::Unused);
        assert!(r.verdict.is_removable());
        assert!(r.evidence.is_empty());
    }

    #[test]
    fn heavy_history_is_active() {
        let now = fixed_now();
        let evs: Vec<UsageEvent> = (0..10)
            .map(|_| UsageEvent::new("dusty", now, SignalSource::History))
            .collect();
        let r = evaluate(
            &pkg("dusty-tool", "dusty"),
            &evs,
            &[],
            &AuditConfig::default(),
            1000, // 阈值=3
            now,
        );
        assert_eq!(r.verdict, Verdict::Active);
        assert_eq!(r.interactive_hits, 10);
    }

    #[test]
    fn recent_etw_from_make_is_indirect_not_unused() {
        let now = fixed_now();
        let mut ev = UsageEvent::new("dusty", now, SignalSource::Etw);
        ev.parent = Some("make.exe".into());
        ev.count = 1;
        let r = evaluate(
            &pkg("dusty-tool", "dusty"),
            &[ev],
            &[],
            &AuditConfig::default(),
            1000,
            now,
        );
        // 近期执行过 -> indirect，即使不是用户敲的
        assert_eq!(r.verdict, Verdict::Indirect);
        assert!(r.evidence.iter().any(|e| e.detail.contains("via make.exe")));
    }

    #[test]
    fn old_history_without_recent_exec_is_rare() {
        let now = fixed_now();
        let old = now - chrono::Duration::days(120);
        let ev = UsageEvent::new("dusty", old, SignalSource::History);
        let r = evaluate(
            &pkg("dusty-tool", "dusty"),
            &[ev],
            &[],
            &AuditConfig::default(),
            1000,
            now,
        );
        assert_eq!(r.verdict, Verdict::Rare);
        assert!(!r.in_shell_config);
    }

    #[test]
    fn shell_config_only_is_integration() {
        let r = evaluate(
            &pkg("direnv", "direnv"),
            &[],
            &[".bashrc:42".into()],
            &AuditConfig::default(),
            1000,
            fixed_now(),
        );
        assert_eq!(r.verdict, Verdict::Integration);
        assert!(r.in_shell_config);
    }

    #[test]
    fn shell_config_lookup_is_case_insensitive() {
        // 配置里 `Set-Alias Cat BAT` 建立的索引键是 "bat"（小写），
        // 包的 binaries 大小写任意（"Bat"）都必须命中 -> integration 而非 unused
        let mut index = std::collections::HashMap::new();
        index.insert("bat".to_string(), vec!["profile.ps1:3 (alias)".to_string()]);
        let mut p = Package::new("bat", Manager::Cargo);
        p.binaries = vec!["Bat".into()];
        let results = evaluate_all(
            &[p],
            &[],
            &index,
            &AuditConfig::default(),
            1000,
            fixed_now(),
        );
        assert_eq!(results[0].verdict, Verdict::Integration);
        assert!(results[0].in_shell_config);
    }

    #[test]
    fn precedence_recent_exec_beats_shell_config() {
        // 同时有 shell 配置和近期执行 -> indirect 优先于 integration
        let now = fixed_now();
        let ev = UsageEvent::new("direnv", now, SignalSource::Etw);
        let r = evaluate(
            &pkg("direnv", "direnv"),
            &[ev],
            &[".bashrc:42".into()],
            &AuditConfig::default(),
            1000,
            now,
        );
        assert_eq!(r.verdict, Verdict::Indirect);
    }

    #[test]
    fn etw_evidence_counts_only_events_inside_window() {
        let now = fixed_now();
        // 窗口外（60 天前）的 ETW 事件：不进证据链、不判 indirect
        let old = now - chrono::Duration::days(60);
        let mut ev_old = UsageEvent::new("dusty", old, SignalSource::Etw);
        ev_old.parent = Some("make.exe".into());
        let r = evaluate(
            &pkg("dusty-tool", "dusty"),
            &[ev_old],
            &[],
            &AuditConfig::default(),
            1000,
            now,
        );
        assert_eq!(r.verdict, Verdict::Unused);
        assert!(!r.evidence.iter().any(|e| e.source == SignalSource::Etw));

        // 窗口内事件正常计数与归因
        let ev_new = UsageEvent::new("dusty", now, SignalSource::Etw);
        let r = evaluate(
            &pkg("dusty-tool", "dusty"),
            &[ev_new],
            &[],
            &AuditConfig::default(),
            1000,
            now,
        );
        assert_eq!(r.verdict, Verdict::Indirect);
        assert!(r.evidence.iter().any(|e| e.detail.contains("executed 1x")));
    }

    #[test]
    fn recent_import_is_indirect_with_evidence() {
        let now = fixed_now();
        let mut ev = UsageEvent::new("PyMuPDF", now, SignalSource::Import);
        ev.count = 3;
        let r = evaluate(
            &pkg("PyMuPDF", "fitz"),
            &[ev],
            &[],
            &AuditConfig::default(),
            1000,
            now,
        );
        // import 是真实使用（模块被加载）——近期 import 即 indirect，证据带次数
        assert_eq!(r.verdict, Verdict::Indirect);
        assert!(r
            .evidence
            .iter()
            .any(|e| e.source == SignalSource::Import && e.detail.contains("imported 3x")));

        // 窗口外的旧 import 不构成近期执行证据
        let old = now - chrono::Duration::days(90);
        let ev_old = UsageEvent::new("PyMuPDF", old, SignalSource::Import);
        let r_old = evaluate(
            &pkg("PyMuPDF", "fitz"),
            &[ev_old],
            &[],
            &AuditConfig::default(),
            1000,
            now,
        );
        assert_eq!(r_old.verdict, Verdict::Unused);
    }

    #[test]
    fn identity_collects_only_real_usage_events_inside_window() {
        let now = fixed_now();
        let mut etw = UsageEvent::new("dusty", now, SignalSource::Etw);
        etw.parent = Some("pwsh.exe".into());
        etw.session_id = Some(1);
        etw.user_sid = Some("S-1-5-21-1".into());

        let mut import = UsageEvent::new("dusty", now, SignalSource::Import);
        import.session_id = Some(2);

        // 扫描器访问不是使用，身份也不能算进去
        let mut noise = UsageEvent::new("dusty", now, SignalSource::Etw);
        noise.parent = Some("MsMpEng.exe".into());
        noise.session_id = Some(3);

        // 窗口外的旧事件不参与当前身份集合
        let old = now - chrono::Duration::days(60);
        let mut stale = UsageEvent::new("dusty", old, SignalSource::Etw);
        stale.session_id = Some(9);

        let r = evaluate(
            &pkg("dusty-tool", "dusty"),
            &[etw, import, noise, stale],
            &[],
            &AuditConfig::default(),
            1000,
            now,
        );

        let identity = r.identity.expect("real events carry identity");
        assert_eq!(identity.sessions, vec![1, 2]);
        assert_eq!(identity.user_sids, vec!["S-1-5-21-1"]);
    }

    #[test]
    fn since_window_controls_indirect_boundary() {
        let now = fixed_now();
        let old = now - chrono::Duration::days(60);
        let ev = UsageEvent::new("dusty", old, SignalSource::Etw);
        // 默认 30 天窗口：60 天前的执行不算近期 -> 无 history -> 无 config -> unused
        let r30 = evaluate(
            &pkg("dusty-tool", "dusty"),
            std::slice::from_ref(&ev),
            &[],
            &AuditConfig::default(),
            1000,
            now,
        );
        assert_eq!(r30.verdict, Verdict::Unused);
        // 放宽到 90 天：变成 indirect
        let cfg = AuditConfig {
            since_days: 90,
            ..Default::default()
        };
        let r90 = evaluate(&pkg("dusty-tool", "dusty"), &[ev], &[], &cfg, 1000, now);
        assert_eq!(r90.verdict, Verdict::Indirect);
    }

    #[test]
    fn dependency_is_visible_but_ignore_still_filters() {
        let mut dep = pkg("libfoo", "libfoo");
        dep.is_dependency = true;
        let mut ignored = pkg("keepme", "keepme");
        ignored.binaries = vec!["keep-bin".into()];
        let normal = pkg("normal", "normal");
        let cfg = AuditConfig {
            ignore: vec!["keep-bin".into()],
            ..Default::default()
        };
        let map = std::collections::HashMap::new();
        let results = evaluate_all(&[dep, ignored, normal], &[], &map, &cfg, 1000, fixed_now());
        // 依赖包可见（不再是「从审计里消失」），但 actions 不会给它卸载命令；
        // ignore 仍然直接过滤。
        assert_eq!(results.len(), 2);
        assert!(results
            .iter()
            .any(|r| r.package.name == "libfoo" && r.package.is_dependency));
        assert!(results.iter().any(|r| r.package.name == "normal"));
    }

    #[test]
    fn recent_install_flags_newly_installed() {
        let now = fixed_now();
        let mut fresh = pkg("fresh-tool", "fresh");
        fresh.installed_at = Some(now - chrono::Duration::days(10));
        let mut stale = pkg("stale-tool", "stale");
        stale.installed_at = Some(now - chrono::Duration::days(120));

        let r_fresh = evaluate(&fresh, &[], &[], &AuditConfig::default(), 1000, now);
        let r_stale = evaluate(&stale, &[], &[], &AuditConfig::default(), 1000, now);
        // 观察期标志独立于判定档位：两者都判 unused，但新装的带观察期标志
        assert_eq!(r_fresh.verdict, Verdict::Unused);
        assert!(r_fresh.newly_installed);
        assert_eq!(r_stale.verdict, Verdict::Unused);
        assert!(!r_stale.newly_installed);

        // 安装时间缺失（采集层拿不到）：不视为新装
        let r_none = evaluate(
            &pkg("unknown", "unknown"),
            &[],
            &[],
            &AuditConfig::default(),
            1000,
            now,
        );
        assert!(!r_none.newly_installed);
    }
}
