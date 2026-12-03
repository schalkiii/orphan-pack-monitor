//! 深度模式（opt-in）：把 site-packages / node_modules 下的文件打开事件归因成包。

use anyhow::{anyhow, bail, Context, Result};
use ferrisetw::parser::Parser;
use ferrisetw::provider::{kernel_providers, Provider};
use ferrisetw::schema_locator::SchemaLocator;
use ferrisetw::trace::{stop_trace_by_name, KernelTrace, TraceTrait, UserTrace};
use ferrisetw::EventRecord;
use orphan_audit_core::etw;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::diagnostics::diag;

/// deep 模式独立的内核会话名（与常驻采集互不影响）。
const DEEP_TRACE_NAME: &str = "orphan-audit-deep";

/// 深度模式（opt-in spike）：Kernel-File 订阅，把 site-packages / node_modules
/// 下的文件打开事件归因成包写入 import 事件日志。内核无路径过滤，事件洪流
/// 由本进程用户态丢弃——CPU 代价可感知，只在前台手动短时运行。
pub(super) fn run_deep() -> Result<()> {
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
pub(super) fn package_from_watched_path(path: &str) -> Option<String> {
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
