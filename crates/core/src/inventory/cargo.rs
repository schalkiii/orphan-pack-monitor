//! Cargo 全局包采集：读 CARGO_HOME/.crates2.json。

use crate::model::{Confidence, Manager, Package};
use anyhow::{Context, Result};
use std::path::PathBuf;

use super::strip_exe;

// ---------------------------------------------------------------------------
// Cargo
// ---------------------------------------------------------------------------

/// cargo 的实际 HOME。优先 CARGO_HOME 环境变量，否则 ~/.cargo。
/// 注意：Windows 上 scoop/rustup 安装的 CARGO_HOME 可能不在用户目录，必须读环境变量。
pub fn cargo_home() -> PathBuf {
    if let Ok(h) = std::env::var("CARGO_HOME") {
        if !h.trim().is_empty() {
            return PathBuf::from(h);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cargo")
}

/// 解析 .crates2.json 文本（纯函数，便于单测）。
/// 结构：{ "installs": { "crate-name version (source)": { "version_req", "bins": [...], ... } } }
pub fn parse_crates2(raw: &str, cargo_bin_dir: PathBuf) -> Result<Vec<Package>> {
    let json: serde_json::Value =
        serde_json::from_str(raw).with_context(|| "parsing .crates2.json")?;
    let mut packages = Vec::new();
    if let Some(installs) = json.get("installs").and_then(|v| v.as_object()) {
        for (key, val) in installs {
            // key 形如 "dusty 0.1.0 (registry+...)"，包名是第一个空格前的部分
            let name = key.split_whitespace().next().unwrap_or(key).to_string();
            // 实际字段：bins（不是 binaries）；版本在 version_req，形如 "=1.27.0" 或 null。
            // 兼容旧版 cargo 的 binaries/version 字段。
            let version = val
                .get("version_req")
                .and_then(|v| v.as_str())
                .or_else(|| val.get("version").and_then(|v| v.as_str()))
                .map(|s| s.trim_start_matches('=').to_string());
            let binaries: Vec<String> = val
                .get("bins")
                .or_else(|| val.get("binaries"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str())
                        .map(|s| strip_exe(s).to_string())
                        .collect()
                })
                .unwrap_or_default();
            let mut p = Package::new(name, Manager::Cargo);
            p.version = version;
            p.binaries = binaries;
            p.install_path = Some(cargo_bin_dir.clone());
            p.confidence = Confidence::Exact;
            packages.push(p);
        }
    }
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(packages)
}

/// 采集 cargo 全局安装（读 CARGO_HOME/.crates2.json）。
pub fn collect_cargo() -> Result<Vec<Package>> {
    let home = cargo_home();
    let meta = home.join(".crates2.json");
    if !meta.exists() {
        return Ok(Vec::new());
    }
    let raw =
        std::fs::read_to_string(&meta).with_context(|| format!("reading {}", meta.display()))?;
    parse_crates2(&raw, home.join("bin"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crates2_parsing_shape() {
        // 内置 fixture 替代真机 .crates2.json，避免文件缺失时测试空转
        let raw = r#"{"installs":{"ripgrep 14.1.0 (registry+https://github.com/rust-lang/crates.io-index)":{"version_req":"=14.1.0","bins":["rg"]},"oldtool 0.1.0 (registry+…)":{"binaries":["oldtool"]}}}"#;
        let ps = parse_crates2(raw, PathBuf::from(r"C:\u\.cargo\bin")).unwrap();
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].name, "oldtool"); // 按名排序
        assert_eq!(ps[0].binaries, vec!["oldtool"]); // 旧版字段兼容
        assert_eq!(ps[1].name, "ripgrep");
        assert_eq!(ps[1].version.as_deref(), Some("14.1.0"));
        assert_eq!(ps[1].binaries, vec!["rg"]);
        assert_eq!(
            ps[1].install_path.as_deref(),
            Some(std::path::Path::new(r"C:\u\.cargo\bin"))
        );
    }
}
