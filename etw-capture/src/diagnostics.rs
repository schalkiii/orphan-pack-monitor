//! 诊断输出与日志轮转：GUI 子系统没有控制台，一切诊断落 capture.log。

use orphan_audit_core::etw;
use std::path::PathBuf;

/// 无窗口运行系统命令并收集输出（CREATE_NO_WINDOW；被 GUI/计划任务拉起时不弹窗）。
pub(super) fn run_hidden(program: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .creation_flags(orphan_audit_core::inventory::CREATE_NO_WINDOW);
    cmd.output()
}

/// 守护侧诊断：GUI 子系统 + 计划任务拉起时无控制台，这是诊断的唯一去处。
/// 一行一条时间戳记录，写 `<数据目录>/etw/capture.log`（与 events.jsonl 同目录）。
/// 交互运行时诊断同时上 stderr（终端立即可见）。
pub(super) fn log_diag(msg: &str) {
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
pub(super) fn diag(msg: &str) {
    eprintln!("[etw-capture] {msg}");
    log_diag(msg);
}

/// 单文件日志上限：超过则在启动时轮转。64MB 足够覆盖审计窗口回看
/// （消费端 core::etw::read_etw_log_since 只取 since 窗口内事件）。
pub(super) const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;

/// 日志超过 max 时轮转：`<log>` 改名为 `<log>.1`（旧 .1 覆盖），随后正常新建追加。
/// 轮转失败（如句柄被占）只警告不中断——继续追加原文件。
pub(super) fn rotate_log_if_huge(log: &std::path::Path, max: u64) {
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
