//! winget 便携包采集。

use crate::model::{Confidence, Manager, Package};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use super::strip_exe;

// ---------------------------------------------------------------------------
// winget (portable)
// ---------------------------------------------------------------------------

/// winget 便携包采集：`WinGet\Links\<命令>.exe` 是指向
/// `WinGet\Packages\<包ID>\<命令>.exe` 的符号链接（Links 目录在 PATH 上）。
/// 解析链接目标、按包 ID 归组——bin 名就是链接名（用户实际输入的命令），
/// 映射精确（Confidence::Exact），install_path 供 atime 探测与观察期使用。
///
/// 只覆盖便携包：`winget list` 的 source=winget 无法区分「winget 安装」与
/// 「安装器自装、恰好匹配目录」（Git / GitHub CLI 等 MSI 应用即如此），也没有
/// bin 清单可用——纳入会产生无证据的「未用」误报，违背可反驳证据原则。
pub fn collect_winget() -> Result<Vec<Package>> {
    let Some(local) = dirs::data_local_dir() else {
        return Ok(Vec::new());
    };
    let links_dir = local.join(r"Microsoft\WinGet\Links");
    if !links_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut links: Vec<(String, Option<PathBuf>)> = Vec::new();
    for entry in
        std::fs::read_dir(&links_dir).with_context(|| format!("reading {}", links_dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // 读符号链接目标；读不到（断链/非链接）的条目跳过
        let target = std::fs::read_link(entry.path()).ok();
        links.push((name, target));
    }
    Ok(group_winget_portable(
        &links,
        &local.join(r"Microsoft\WinGet\Packages"),
    ))
}

/// 纯函数：把 Links 的（链接名 → 目标路径）按 `Packages\<包ID>\` 前缀归组为包。
/// 目标不在 Packages 根下的链接跳过（Links 可能含非便携包条目）。
fn group_winget_portable(
    links: &[(String, Option<PathBuf>)],
    packages_root: &Path,
) -> Vec<Package> {
    // BTreeMap 让输出按包 ID 有序、bin 排序——与 collect_all 的排序语义一致。
    // key = Packages 下的真实目录名（install_path 必须是它，不能是清洗后的 ID）
    let mut bins_by_dir: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for (link, target) in links {
        let Some(target) = target else { continue };
        let Ok(rel) = target.strip_prefix(packages_root) else {
            continue;
        };
        let Some(dir) = rel.components().next() else {
            continue;
        };
        bins_by_dir
            .entry(dir.as_os_str().to_string_lossy().into_owned())
            .or_default()
            .push(strip_exe(link).to_string());
    }
    bins_by_dir
        .into_iter()
        .map(|(dir, mut binaries)| {
            binaries.sort();
            let id = winget_id_from_package_dir(&dir);
            let mut p = Package::new(id, Manager::Winget);
            p.binaries = binaries;
            p.install_path = Some(packages_root.join(dir));
            p.confidence = Confidence::Exact;
            p
        })
        .collect()
}

/// WinGet 便携包的目录名 → **包 ID**。
///
/// 实测（2026-11-23，本机）：`WinGet\Packages` 下的目录名是
/// `<包ID>_<源名>_<源哈希>`（`astral-sh.uv_Microsoft.Winget.Source_8wekyb3d8bbwe`），
/// 而 `winget list` 报的 ID 是 `astral-sh.uv`。直接把目录名当包名/ID 会让
/// `winget uninstall --id ...` 必然失败（卸载命令对不上任何已装包）。
/// 规则：去掉最后两段 `_` 分隔的源信息；目录名不含该结构（无 `_`）时原样返回。
pub fn winget_id_from_package_dir(dir: &str) -> String {
    let parts: Vec<&str> = dir.split('_').collect();
    if parts.len() >= 3 && parts[parts.len() - 2].contains("Winget.Source") {
        return parts[..parts.len() - 2].join("_");
    }
    if parts.len() >= 3 && parts[parts.len() - 1].len() >= 8 {
        // 其它源同理：<id>_<source>_<hash>，hash 段是随机十六进制
        return parts[..parts.len() - 2].join("_");
    }
    dir.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winget_portable_groups_links_by_package_dir() {
        let root = Path::new(r"C:\W\Packages");
        let links = vec![
            (
                "rg.exe".to_string(),
                Some(root.join(r"BurntSushi.ripgrep.MSVC\rg.exe")),
            ),
            (
                "rga.exe".to_string(),
                Some(root.join(r"BurntSushi.ripgrep.MSVC\nested\rga.exe")),
            ),
            ("jq.exe".to_string(), Some(root.join(r"jqlang.jq\jq.exe"))),
            ("broken.exe".to_string(), None),
            (
                "outside.exe".to_string(),
                Some(PathBuf::from(r"C:\elsewhere\x.exe")),
            ),
        ];
        let ps = group_winget_portable(&links, root);
        assert_eq!(ps.len(), 2); // 断链与 Packages 根外目标跳过
        assert_eq!(ps[0].name, "BurntSushi.ripgrep.MSVC");
        assert_eq!(ps[0].binaries, vec!["rg", "rga"]); // bin = 链接名；排序稳定
        assert_eq!(
            ps[0].install_path.as_deref(),
            Some(Path::new(r"C:\W\Packages\BurntSushi.ripgrep.MSVC"))
        );
        assert_eq!(ps[0].confidence, Confidence::Exact);
        assert_eq!(ps[1].name, "jqlang.jq");
        assert!(ps[1].version.is_none()); // 目录布局不含版本信息
    }

    #[test]
    fn winget_package_dir_maps_to_real_package_id() {
        // 实测：Packages 目录名 `<id>_<source>_<hash>`，winget list 的 ID 是 astral-sh.uv
        assert_eq!(
            winget_id_from_package_dir("astral-sh.uv_Microsoft.Winget.Source_8wekyb3d8bbwe"),
            "astral-sh.uv"
        );
        // 无源后缀的目录名原样保留
        assert_eq!(
            winget_id_from_package_dir("BurntSushi.ripgrep.MSVC"),
            "BurntSushi.ripgrep.MSVC"
        );
        // 无后缀但含下划线的 ID（少见）：两段不触发清洗
        assert_eq!(winget_id_from_package_dir("Some_Tool"), "Some_Tool");
    }

    #[test]
    fn winget_group_uses_clean_id_but_keeps_install_path() {
        let root = PathBuf::from(r"C:\W\Packages");
        let links = vec![
            (
                "uv.exe".to_string(),
                Some(
                    root.join("astral-sh.uv_Microsoft.Winget.Source_8wekyb3d8bbwe")
                        .join("uv.exe"),
                ),
            ),
            (
                "broken.exe".to_string(),
                Some(PathBuf::from(r"C:\Other\x.exe")),
            ),
        ];
        let ps = group_winget_portable(&links, &root);
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].name, "astral-sh.uv");
        assert_eq!(
            ps[0].install_path,
            Some(root.join("astral-sh.uv_Microsoft.Winget.Source_8wekyb3d8bbwe"))
        );
        assert_eq!(ps[0].binaries, vec!["uv"]);
    }
}
