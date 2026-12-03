//! 清单采集层：枚举各包管理器安装的全局包。
//!
//! 每个采集器遵循同一原则：
//! 1. 缺失的包管理器不报错，只是贡献空列表（与 shelfware 一致）。
//! 2. 一律走各管理器的公开接口（命令行 JSON / 元数据文件），不猜测、不 scraping。
//! 3. 包->二进制映射尽量精确：cargo 读 .crates2.json，npm 读 package.json 的 bin 字段。

mod cargo;
mod npm;
mod pip;
mod winget;

pub use cargo::{cargo_home, collect_cargo, parse_crates2};
pub use npm::{
    collect_npm, npm_default_prefix, npm_global_prefixes, npm_orphan_shims, npm_orphan_shims_in,
};
pub use pip::{
    collect_pip, collect_pipx, collect_uv, mark_pip_dependencies, normalize_dist_name,
    parse_pip_dists, parse_pip_entrypoints, parse_pipx_json, parse_py_list, parse_uv_list,
    python_interpreters, PipDist,
};
pub use winget::{collect_winget, winget_id_from_package_dir};

use crate::model::{basename, Manager, Package};
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
/// Windows 子进程隐藏控制台窗口标志；run_command 与 etw/signals 的探测命令共用。
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 统一执行外部命令并返回 stdout。Windows 下隐藏控制台窗口。
pub fn run_command(mut cmd: Command) -> Result<String> {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd
        .output()
        .with_context(|| format!("failed to spawn {:?}", cmd.get_program()))?;
    if !out.status.success() {
        anyhow::bail!(
            "command {:?} exited with {}:\n{}",
            cmd.get_program(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 构造外部工具命令。Windows 上 npm 等是 .cmd 脚本，而 CreateProcess 只能直接
/// 启动 .exe——PATH 上找不到 `<name>.exe` 时回退 `cmd /d /c`（由 cmd 按
/// PATHEXT 解析 npm.cmd；实测 2026-11-19：nodejs 官方安装只有 npm / npm.cmd，
/// 无 npm.exe，此前 collect_npm 因探测失败而整体静默为空）。
/// 含引号/空格参数的调用（python -c）只会出现在 .exe 直启路径上
/// （无 .exe 时 tool_available 已先返回 false），不受 cmd 转义影响。
pub fn command_for(program: &str) -> Command {
    #[cfg(windows)]
    if !exe_on_path(program) {
        let mut c = Command::new("cmd");
        c.arg("/d").arg("/c").arg(program);
        return c;
    }
    Command::new(program)
}

/// `<program>.exe` 是否在 PATH 上（Windows）。.cmd/.bat 脚本无法被
/// CreateProcess 直接启动，不算在内。与 first_exe_on_path 同一探测
/// （后者返回完整路径，此处只需存在性）。
#[cfg(windows)]
fn exe_on_path(program: &str) -> bool {
    first_exe_on_path(program).is_some()
}

/// 探测命令是否可用。
pub fn tool_available(name: &str) -> bool {
    let mut cmd = command_for(name);
    cmd.arg("--version");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

/// PATH 上第一个 `<name>.exe` 的完整路径（command_for 与 python 环境枚举共用；
/// .bat 形态跳过——如 QClaw 的 python.bat 是转发 shim，不是独立环境）。
fn first_exe_on_path(name: &str) -> Option<PathBuf> {
    let exe = format!("{name}.exe");
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(&exe))
            .find(|p| p.is_file())
    })
}

/// 汇总全部可用的采集器。
pub fn collect_all() -> (Vec<Package>, Vec<String>) {
    collect_collectors(collector_table().to_vec())
}

/// 只跑指定管理器的采集器（CLI `--manager` 的前置过滤）。
/// 空切片 = 全部；没有对应采集器的管理器（go/brew/scoop）返回显式警告，
/// 不再让调用方误以为“已经扫过”。
pub fn collect_selected(selected: &[Manager]) -> (Vec<Package>, Vec<String>) {
    let all = collector_table();
    if selected.is_empty() {
        return collect_collectors(all.to_vec());
    }
    let mut warnings = Vec::new();
    let chosen: Vec<CollectorEntry> = all
        .into_iter()
        .filter(|(_, manager, _)| selected.contains(manager))
        .collect();
    for manager in selected {
        if !collector_table()
            .iter()
            .any(|(_, available, _)| available == manager)
        {
            warnings.push(format!(
                "[{}] no inventory collector is implemented for this manager",
                manager.as_str()
            ));
        }
    }
    let (packages, mut collector_warnings) = collect_collectors(chosen);
    warnings.append(&mut collector_warnings);
    (packages, warnings)
}

type Collector = fn() -> Result<Vec<Package>>;
type CollectorEntry = (&'static str, Manager, Collector);

fn collector_table() -> [CollectorEntry; 6] {
    [
        ("cargo", Manager::Cargo, collect_cargo),
        ("npm", Manager::Npm, collect_npm),
        ("pip", Manager::Pip, collect_pip),
        ("uv", Manager::Uv, collect_uv),
        ("pipx", Manager::Pipx, collect_pipx),
        ("winget", Manager::Winget, collect_winget),
    ]
}

/// 并行执行独立采集器。每个采集器只读本机状态，互不依赖；按固定顺序 join，
/// 保证包排序与警告顺序与串行版本一致。单个采集器 panic 降级为警告，
/// 不让一个坏采集器拖垮整次审计。
fn collect_collectors(collectors: Vec<CollectorEntry>) -> (Vec<Package>, Vec<String>) {
    let mut packages = Vec::new();
    let mut warnings = Vec::new();
    let timing = std::env::var_os("ORPHAN_AUDIT_TIMING").is_some();
    let mut outcomes: Vec<(&'static str, std::time::Duration, Result<Vec<Package>>)> = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (name, _, collector) in collectors {
            handles.push((
                name,
                scope.spawn(move || {
                    let started = std::time::Instant::now();
                    let result = collector();
                    (started.elapsed(), result)
                }),
            ));
        }
        for (name, handle) in handles {
            match handle.join() {
                Ok((elapsed, result)) => outcomes.push((name, elapsed, result)),
                Err(_) => warnings.push(format!("[{name}] collector thread panicked")),
            }
        }
    });
    for (name, elapsed, result) in outcomes {
        if timing {
            eprintln!("[timing] inventory {name}: {elapsed:?}");
        }
        match result {
            Ok(mut ps) => packages.append(&mut ps),
            Err(e) => warnings.push(format!("[{name}] collector failed: {e:#}")),
        }
    }
    packages.sort_by(|a, b| {
        a.manager
            .as_str()
            .cmp(b.manager.as_str())
            .then_with(|| a.name.cmp(&b.name))
    });
    (packages, warnings)
}

/// 去掉 Windows 可执行后缀，统一比较 basename。
pub fn strip_exe(s: &str) -> &str {
    let base = basename(s);
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .or_else(|| base.strip_suffix(".bat"))
        .unwrap_or(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_exe_handles_windows_suffixes() {
        assert_eq!(strip_exe(r"C:\x\bin\rg.exe"), "rg");
        assert_eq!(strip_exe("npm.cmd"), "npm");
        assert_eq!(strip_exe("plain.bat"), "plain");
        assert_eq!(strip_exe("/usr/bin/rg"), "rg");
    }
}
