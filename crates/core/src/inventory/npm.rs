//! npm 全局包与卸载残骸采集。

use crate::model::{basename, Confidence, Manager, Package};
use anyhow::Result;
use std::path::{Path, PathBuf};

use super::strip_exe;

// ---------------------------------------------------------------------------
// npm (global)
// ---------------------------------------------------------------------------

/// npm 默认全局 prefix 解析（不运行 npm）。优先级与 npm 一致：
/// `npm_config_prefix` 环境变量 > 用户 .npmrc 的 prefix > Windows 默认 %APPDATA%\npm。
///
/// 不运行 `npm root -g` 的原因（2026-11-19 实测）：nodejs 官方安装的 npm 是
/// .cmd 脚本，CreateProcess 无法直接启动；即便经 `cmd /d /c` 转发成功，本机
/// 安全代理（TSD）也会吞掉非信任进程树下 node 的全部 stdout——连
/// `node -e "console.log(1)"` 都返回 exit 0 + 空输出（python/cmd 不受影响）。
/// 纯读文件免疫该问题，也省去子进程开销。
pub fn npm_default_prefix() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("npm_config_prefix") {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    if let Some(home) = dirs::home_dir() {
        if let Ok(rc) = std::fs::read_to_string(home.join(".npmrc")) {
            if let Some(p) = npmrc_prefix(&rc) {
                return Some(p);
            }
        }
    }
    // npmconf 的 Windows 内置默认：prefix = %APPDATA%\npm
    dirs::data_dir().map(|d| d.join("npm"))
}

/// 枚举本机**全部** npm 全局 prefix（多 node 环境检测）：
/// 1. 默认 prefix（npm_default_prefix）
/// 2. 版本管理器：nvm-windows（%APPDATA%\nvm\v*，各版本自带 node_modules）、
///    fnm（%LOCALAPPDATA%\fnm\node-versions\*\installation）
/// 3. 标记扫描：%APPDATA% / %LOCALAPPDATA% 下两层目录内符合 npm prefix 指纹的
///    目录（判定见 is_npm_global_prefix）—— 2026-11-19 实测捕获 QClaw 的独立
///    prefix `%APPDATA%\QClaw\npm-global`（无锁文件，靠 .cmd/.ps1 shim 对识别）
pub fn npm_global_prefixes() -> Vec<PathBuf> {
    let mut prefixes: Vec<PathBuf> = Vec::new();
    let push = |p: PathBuf, out: &mut Vec<PathBuf>| {
        if is_npm_global_prefix(&p) && !out.contains(&p) {
            out.push(p);
        }
    };
    if let Some(p) = npm_default_prefix() {
        push(p, &mut prefixes);
    }
    // nvm-windows：版本目录本身即 prefix
    if let Some(nvm) = dirs::data_dir().map(|d| d.join("nvm")) {
        if let Ok(entries) = std::fs::read_dir(&nvm) {
            for e in entries.flatten() {
                push(e.path(), &mut prefixes);
            }
        }
    }
    // fnm：node-versions\<ver>\installation 为 prefix（比标记扫描深一层，需显式枚举）
    if let Some(fnm) = dirs::cache_dir().map(|d| d.join("fnm").join("node-versions")) {
        if let Ok(versions) = std::fs::read_dir(&fnm) {
            for v in versions.flatten() {
                push(v.path().join("installation"), &mut prefixes);
            }
        }
    }
    // 标记扫描（默认 prefix / nvm 已在上面，重复会被去重）
    for root in [dirs::data_dir(), dirs::cache_dir()].into_iter().flatten() {
        scan_npm_prefix_mark(&root, 0, &mut prefixes);
    }
    prefixes
}

/// 在 `dir` 下找 npm 全局 prefix 标记目录（`<dir>\node_modules\.package-lock.json`），
/// 最多下探 `depth` 层。首层跳过已知大而无关的系统目录（Packages/Temp 等数百子目录）。
/// npm 全局 prefix 判定（多 prefix 检测的复合标记，任一命中即认定）：
/// - `node_modules\.package-lock.json` 存在（npm v7+ 全局安装写锁文件）；或
/// - node_modules 旁有**同名成对的 .cmd/.ps1 命令 shim**——npm 在 Windows
///   prefix 根为每个全局命令同时生成两者（2026-11-19 实测 QClaw 的独立
///   prefix `%APPDATA%\QClaw\npm-global` 无锁文件，但有 agently-cli.cmd/.ps1）。
///
/// 前置排除：根上有 package.json 的是 node **项目**目录（prefix 根没有），
/// 其 node_modules 是项目依赖，不能当全局包审计。
fn is_npm_global_prefix(p: &Path) -> bool {
    if !p.join("node_modules").is_dir() || p.join("package.json").is_file() {
        return false;
    }
    if p.join("node_modules").join(".package-lock.json").is_file() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(p) else {
        return false;
    };
    entries.flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.strip_suffix(".cmd")
            .is_some_and(|stem| p.join(format!("{stem}.ps1")).is_file())
    })
}

fn scan_npm_prefix_mark(dir: &Path, depth: u8, out: &mut Vec<PathBuf>) {
    const SKIP: [&str; 8] = [
        "temp",
        "packages",
        "microsoft",
        "d3dscache",
        "comms",
        "squirreltemp",
        "crashdumps",
        "notification",
    ];
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        if is_npm_global_prefix(&p) && !out.contains(&p) {
            out.push(p.clone());
        }
        let Some(name) = p.file_name().map(|n| n.to_string_lossy().to_lowercase()) else {
            continue;
        };
        if depth == 0 && !SKIP.contains(&name.as_str()) && !name.starts_with('.') {
            scan_npm_prefix_mark(&p, 1, out);
        }
    }
}

/// 从 .npmrc 文本取 prefix（ini 格式：`prefix = 路径`，可带引号；# / ; 为注释）。
fn npmrc_prefix(rc: &str) -> Option<PathBuf> {
    for line in rc.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == "prefix" {
                let v = v.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() {
                    return Some(PathBuf::from(v));
                }
            }
        }
    }
    None
}

/// 解析 npm package.json 的 bin 字段（string 或 object 两种形态）。
/// 字符串形态 `{"bin": "bin/x.js"}` 时 npm 创建的可执行名是**包名**
/// （scoped 包取末段），不是脚本文件名——与 npm 实际行为一致。
fn npm_bin_names(pkg_json: &Path, package_name: &str) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(pkg_json) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(bin) = v.get("bin") else {
        return Vec::new();
    };
    match bin {
        serde_json::Value::String(_) => vec![strip_exe(basename(package_name)).to_string()],
        serde_json::Value::Object(map) => map
            .keys()
            .map(|k| strip_exe(basename(k)).to_string())
            .collect(),
        _ => Vec::new(),
    }
}

/// 采集 npm 全局包：枚举**每个**全局 prefix 的 `node_modules`（含 @scope 子目录），
/// 读各包自己的 package.json——与 `npm ls -g --json` 的数据源相同，但不依赖
/// node 子进程（见 npm_default_prefix）。多 prefix 见 npm_global_prefixes。
pub fn collect_npm() -> Result<Vec<Package>> {
    let mut packages = Vec::new();
    for prefix in npm_global_prefixes() {
        // npm_global_prefixes 只返回带 node_modules 的目录，无需再判存在
        packages.extend(npm_packages_under(&prefix.join("node_modules")));
    }
    mark_npm_dependencies(&mut packages);
    Ok(packages)
}

/// npm 全局包之间的依赖边。只连**本机全局清单里真实存在**的包：
/// package.json 的 dependencies 可能指向嵌套在包内 node_modules 的依赖，
/// 那些不是全局安装的包，不能凭空出现在 required_by 里。
fn mark_npm_dependencies(packages: &mut [Package]) {
    let installed: std::collections::HashMap<String, usize> = packages
        .iter()
        .enumerate()
        .map(|(i, p)| (p.name.to_ascii_lowercase(), i))
        .collect();
    for i in 0..packages.len() {
        let owner = packages[i].name.clone();
        let requires = packages[i].requires.clone();
        for r in requires {
            if let Some(&j) = installed.get(&r.to_ascii_lowercase()) {
                if j != i {
                    packages[j].required_by.push(owner.clone());
                }
            }
        }
    }
    for p in packages.iter_mut() {
        p.required_by.sort();
        p.required_by.dedup();
        p.is_dependency = !p.required_by.is_empty();
    }
}

/// 枚举 node_modules 目录（普通包 + @scope/<pkg>；跳过 .bin 等点开头条目——
/// 顶层与 scope 子层都跳：npm 从不把点前缀目录当包装，这类目录只可能是
/// 基础设施（.pnpm）或安全代理的隔离暂存（实测 TSD 把已卸载的包改名成
/// `.opencli-XXXX` 留在 scope 目录下，不跳过会让已删除的包「死而复生」）。
/// package.json 缺失/损坏的目录跳过（npm ls 会标记 invalid，我们直接不列）。
fn npm_packages_under(modules: &Path) -> Vec<Package> {
    let mut packages = Vec::new();
    let Ok(entries) = std::fs::read_dir(modules) else {
        return packages;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(file_name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue; // .bin / .cache 等基础设施目录
        }
        if file_name.starts_with('@') {
            // scope 目录本身不是包，其下每个子目录才是
            if let Ok(subs) = std::fs::read_dir(&path) {
                for sub in subs.flatten() {
                    let sub_path = sub.path();
                    let Some(sub_name) = sub_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                    else {
                        continue;
                    };
                    if sub_name.starts_with('.') {
                        continue; // 同顶层：隔离暂存 / 基础设施目录不是包
                    }
                    let pkg_name = format!("{file_name}/{sub_name}");
                    if let Some(p) = npm_pkg_from_dir(&sub_path)
                        .or_else(|| npm_pkg_fallback(&sub_path, &pkg_name))
                    {
                        packages.push(p);
                    }
                }
            }
        } else if let Some(p) =
            npm_pkg_from_dir(&path).or_else(|| npm_pkg_fallback(&path, &file_name))
        {
            packages.push(p);
        }
    }
    packages
}

/// 从 node_modules 下的包目录组装 Package（package.json 缺 name / 解析失败返回 None）。
fn npm_pkg_from_dir(dir: &Path) -> Option<Package> {
    let raw = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let name = v.get("name")?.as_str()?.to_string();
    let mut p = Package::new(name.clone(), Manager::Npm);
    p.version = v
        .get("version")
        .and_then(|x| x.as_str())
        .map(str::to_string);
    // 精确映射：bin 字段（string 形态的可执行名是包名，见 npm_bin_names）
    p.binaries = npm_bin_names(&dir.join("package.json"), &name);
    // 依赖边：dependencies / optionalDependencies / peerDependencies 的键。
    // 反向边在 collect_npm 里按「本机全局清单真实存在」过滤，不凭空造节点。
    for key in ["dependencies", "optionalDependencies", "peerDependencies"] {
        if let Some(deps) = v.get(key).and_then(|x| x.as_object()) {
            p.requires.extend(deps.keys().cloned());
        }
    }
    p.requires.sort();
    p.requires.dedup();
    p.install_path = Some(dir.to_path_buf());
    p.confidence = if p.binaries.is_empty() {
        // 没有 bin 字段的全局包通常是纯库，不提供 CLI -> 不纳入路线 B 的匹配
        Confidence::None
    } else {
        Confidence::Exact
    };
    Some(p)
}

/// package.json 不可读时的兜底：包目录名作包名，bin/ 子目录的脚本文件名作
/// 命令名。npm 包 bin 字段的 key 通常与脚本同名但不保证——置信度降为
/// Inferred（GUI / 报告标注「推断」提示复核）。
/// 典型场景：终端安全软件（TSD）把 agent 安装的包文件加密重命名为 *.IPGSD
/// （目录名与文件名保留、内容不可读），package.json 因此读不到（2026-11-19 实测）。
fn npm_pkg_fallback(dir: &Path, name: &str) -> Option<Package> {
    let mut p = Package::new(name.to_string(), Manager::Npm);
    p.binaries = npm_bins_from_dir(&dir.join("bin"));
    p.install_path = Some(dir.to_path_buf());
    p.confidence = if p.binaries.is_empty() {
        Confidence::None
    } else {
        Confidence::Inferred
    };
    Some(p)
}

/// bin/ 子目录的脚本文件名 → 命令名候选。只收 .js/.mjs/.cjs/.ts 并去后缀；
/// 其他扩展名（*.IPGSD 加密残留、README 等）一律不收。
fn npm_bins_from_dir(bin_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(bin_dir) else {
        return Vec::new();
    };
    let mut bins: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name
                .strip_suffix(".js")
                .or_else(|| name.strip_suffix(".mjs"))
                .or_else(|| name.strip_suffix(".cjs"))
                .or_else(|| name.strip_suffix(".ts"))?;
            if stem.ends_with(".d") {
                return None; // .d.ts 类型声明不是可执行入口
            }
            Some(stem.to_string())
        })
        .collect();
    bins.sort();
    bins.dedup();
    bins
}

// ---------------------------------------------------------------------------
// npm 卸载残骸检测
// ---------------------------------------------------------------------------

/// 检测全部 npm prefix 根上的**孤儿启动器**（npm uninstall 半途失败留下的
/// 死文件，实机取证见 R10 报告：包目录已删、启动器三件套仍在，敲命令撞死
/// 启动器报错）。检测语义见 `npm_orphan_shims_in`。
pub fn npm_orphan_shims() -> Vec<crate::model::OrphanShim> {
    let mut out = Vec::new();
    for prefix in npm_global_prefixes() {
        out.extend(npm_orphan_shims_in(&prefix));
    }
    out
}

/// 单个 prefix 的孤儿启动器检测。判定规则（保守，宁可漏报不可误报）：
/// - stem 候选 = `X.cmd` 存在，或 `X.ps1` 与无扩展名伴生 `X` 同时存在
///   （npm 三件套必含 sh 形态；孤立 .ps1 可能是用户自己的脚本，不列）；
/// - node 自管核心命令 npm/npx/corepack 排除（nvm/fnm 版本 prefix 根有之，
///   其包目录形态随版本管理器而变，不值得逐布局适配）；
/// - `.bat` 一律不碰——npm 从不生成 .bat（QClaw 的 pip.bat/python.bat 是
///   用户自建转发脚本）；
/// - 孤儿 = 本 prefix 包集合无人 `owns_binary(stem)` 且 `node_modules/<stem>`
///   目录不存在（后者兜底 TSD 加密 fallback 包的归属：fallback 包名取目录名）。
///
/// 残骸文件清单含 `.IPGSD` 隔离副本，但**只拼路径查存在性，绝不读内容**
/// （TSD 加密红线）。
pub fn npm_orphan_shims_in(prefix: &Path) -> Vec<crate::model::OrphanShim> {
    // stem 收集（大小写不敏感去重；目录即使叫 *.cmd 也不是启动器）
    let mut stems: Vec<String> = Vec::new();
    let push_stem = |stem: &str, stems: &mut Vec<String>| {
        if !stems.iter().any(|s| s.eq_ignore_ascii_case(stem)) {
            stems.push(stem.to_string());
        }
    };
    let Ok(entries) = std::fs::read_dir(prefix) else {
        return Vec::new();
    };
    for e in entries.flatten() {
        if !e.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".cmd") {
            push_stem(stem, &mut stems);
        } else if let Some(stem) = name.strip_suffix(".ps1") {
            // npm 三件套必含无扩展名 sh 脚本；无伴生的孤立 .ps1 不算
            if prefix.join(stem).is_file() {
                push_stem(stem, &mut stems);
            }
        }
    }
    stems.sort();

    let packages = npm_packages_under(&prefix.join("node_modules"));
    let mut out = Vec::new();
    for stem in stems {
        let lower = stem.to_ascii_lowercase();
        if matches!(lower.as_str(), "npm" | "npx" | "corepack") {
            continue; // node 自管核心命令
        }
        let owned = packages.iter().any(|p| p.owns_binary(&stem))
            || prefix.join("node_modules").join(&stem).is_dir();
        if owned {
            continue;
        }
        let mut files = Vec::new();
        for suffix in ["", ".cmd", ".ps1", ".IPGSD", ".cmd.IPGSD", ".ps1.IPGSD"] {
            let p = prefix.join(format!("{stem}{suffix}"));
            if p.is_file() {
                files.push(p);
            }
        }
        if !files.is_empty() {
            out.push(crate::model::OrphanShim {
                prefix: prefix.to_path_buf(),
                bin: stem,
                files,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_prefix_mark_scan_finds_prefixes_and_skips_noise() {
        let dir = std::env::temp_dir().join(format!("oa_npm_mark_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // 两层命中（锁文件标记）：vendor\npm-global\node_modules\.package-lock.json
        let locked = dir.join("QClaw").join("npm-global").join("node_modules");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join(".package-lock.json"), "{}").unwrap();
        // 两层命中（shim 对标记，QClaw 实测布局）：无锁文件但有同名 .cmd/.ps1
        let shim_based = dir.join("Vendor2").join("npm-global");
        std::fs::create_dir_all(shim_based.join("node_modules")).unwrap();
        std::fs::write(shim_based.join("tool.cmd"), "@echo off").unwrap();
        std::fs::write(shim_based.join("tool.ps1"), "").unwrap();
        // 首层命中：<root>\npm\node_modules\.package-lock.json（默认 prefix 布局）
        let npm = dir.join("npm").join("node_modules");
        std::fs::create_dir_all(&npm).unwrap();
        std::fs::write(npm.join(".package-lock.json"), "{}").unwrap();
        // node 项目目录：node_modules + 成对 shim 但根上有 package.json → 排除
        let project = dir.join("myproject");
        std::fs::create_dir_all(project.join("node_modules")).unwrap();
        std::fs::write(project.join("package.json"), "{}").unwrap();
        std::fs::write(project.join("build.cmd"), "").unwrap();
        std::fs::write(project.join("build.ps1"), "").unwrap();
        // 无任何标记的应用 node_modules：不算 npm 全局 prefix
        std::fs::create_dir_all(dir.join("someapp").join("node_modules")).unwrap();
        // 噪音目录（Packages）内部即使有标记也不下探
        let noise = dir.join("Packages").join("deep").join("node_modules");
        std::fs::create_dir_all(&noise).unwrap();
        std::fs::write(noise.join(".package-lock.json"), "{}").unwrap();

        let mut out = Vec::new();
        scan_npm_prefix_mark(&dir, 0, &mut out);
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(out.contains(&dir.join("QClaw").join("npm-global")));
        assert!(out.contains(&shim_based));
        assert!(out.contains(&dir.join("npm")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn npmrc_prefix_parses_ini_and_ignores_comments() {
        assert_eq!(
            npmrc_prefix("prefix = C:\\npm-global\n"),
            Some(PathBuf::from("C:\\npm-global"))
        );
        assert_eq!(
            npmrc_prefix("prefix = \"C:/quoted path\"\n"),
            Some(PathBuf::from("C:/quoted path"))
        );
        assert_eq!(
            npmrc_prefix("# c\n; c2\nregistry=https://x\nother=1\n"),
            None
        );
        assert_eq!(npmrc_prefix(""), None);
    }

    #[test]
    fn npm_scan_enumerates_plain_scoped_and_libonly_packages() {
        let root = std::env::temp_dir().join(format!("oa_npm_scan_{}", std::process::id()));
        std::fs::create_dir_all(root.join(".bin")).unwrap(); // 基础设施目录须跳过
        let mk = |rel: &str, name: &str, bin: Option<&str>| {
            let dir = root.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            let bin_json = match bin {
                Some(b) => format!(r#","bin":{{"{b}":"bin/x.js"}}"#),
                None => String::new(),
            };
            std::fs::write(
                dir.join("package.json"),
                format!(r#"{{"name":"{name}","version":"1.0.0"{bin_json}}}"#),
            )
            .unwrap();
        };
        mk("plain-tool", "plain-tool", Some("plain"));
        mk(r"@scope\scoped", "@scope/scoped", Some("scoped"));
        mk("lib-only", "lib-only", None);
        // package.json 不可读（如被安全软件加密重命名）：兜底 = 目录名 + bin/ 脚本名
        let broken = root.join("broken-tool");
        std::fs::create_dir_all(broken.join("bin")).unwrap();
        std::fs::write(broken.join("bin").join("mystery.js"), "x").unwrap();
        std::fs::write(broken.join("bin").join("mystery.js.IPGSD"), "x").unwrap();

        let ps = npm_packages_under(&root);
        let mut names: Vec<&str> = ps.iter().map(|p| p.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec!["@scope/scoped", "broken-tool", "lib-only", "plain-tool"]
        );
        let broken = ps.iter().find(|p| p.name == "broken-tool").unwrap();
        assert_eq!(broken.binaries, vec!["mystery"]); // .IPGSD 残留不收
        assert_eq!(broken.confidence, Confidence::Inferred);
        assert!(broken.version.is_none());
        let scoped = ps.iter().find(|p| p.name == "@scope/scoped").unwrap();
        assert_eq!(scoped.binaries, vec!["scoped"]);
        assert_eq!(scoped.confidence, Confidence::Exact);
        assert!(scoped
            .install_path
            .as_deref()
            .is_some_and(|p| p.ends_with(r"@scope\scoped")));
        let lib = ps.iter().find(|p| p.name == "lib-only").unwrap();
        assert!(lib.binaries.is_empty());
        assert_eq!(lib.confidence, Confidence::None);
        assert_eq!(lib.version.as_deref(), Some("1.0.0"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn npm_reverse_edges_only_for_installed_globals() {
        let mut a = Package::new("tool-a", Manager::Npm);
        a.requires = vec!["tool-b".into(), "not-installed".into()];
        let mut b = Package::new("tool-b", Manager::Npm);
        b.binaries = vec!["tool-b".into()];
        let mut ps = vec![a, b];
        mark_npm_dependencies(&mut ps);
        assert_eq!(ps[1].required_by, vec!["tool-a"]);
        assert!(ps[1].is_dependency);
        assert!(ps[0].required_by.is_empty());
        assert!(!ps[0].is_dependency);
        // 不存在的依赖不生成节点/反向边
        assert_eq!(ps[0].requires.len(), 2); // 正向边保留元数据，反向边只连真实包
    }

    #[test]
    fn npm_bin_string_and_object_shapes() {
        let dir = std::env::temp_dir().join(format!("oa_npm_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pj = dir.join("package.json");
        std::fs::write(&pj, r#"{"bin":{"tool":"bin/tool.js","other":"bin/o.js"}}"#).unwrap();
        let mut bins = npm_bin_names(&pj, "pkg");
        bins.sort();
        assert_eq!(bins, vec!["other", "tool"]);
        // 字符串形态的可执行名是包名（scoped 包取末段），不是脚本文件名
        std::fs::write(&pj, r#"{"bin":"bin/single.js"}"#).unwrap();
        assert_eq!(npm_bin_names(&pj, "single"), vec!["single"]);
        assert_eq!(npm_bin_names(&pj, "@scope/tool"), vec!["tool"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn npm_packages_under_skips_dot_dirs_incl_scope_children() {
        // 已卸载的包被安全代理改名成 `.opencli-XXXX` 留在 scope 目录下：
        // 顶层与 @scope 子层的点前缀目录都不是包，绝不能让它「死而复生」
        let root = std::env::temp_dir().join(format!("oa_npm_dots_{}", std::process::id()));
        let modules = root.join("node_modules");
        std::fs::create_dir_all(modules.join("@scope").join("real-pkg")).unwrap();
        std::fs::create_dir_all(modules.join("@scope").join(".quarantined-Xy12")).unwrap();
        std::fs::create_dir_all(modules.join(".pnpm-store")).unwrap();
        std::fs::create_dir_all(modules.join("plain")).unwrap();
        for (pj, name) in [
            (
                modules.join("@scope").join("real-pkg").join("package.json"),
                "real",
            ),
            (modules.join("plain").join("package.json"), "plain"),
        ] {
            std::fs::write(pj, format!(r#"{{"name":"{name}","version":"1.0.0"}}"#)).unwrap();
        }
        let mut names: Vec<String> = npm_packages_under(&modules)
            .into_iter()
            .map(|p| p.name)
            .collect();
        names.sort();
        // 名字取自 package.json 的 name 字段（与真实采集一致）；点前缀目录不出现
        assert_eq!(names, vec!["plain", "real"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn orphan_shims_flag_leftovers_and_keep_everything_owned() {
        // 伪造一个 npm prefix：活包（bin 字段精确 + 加密 fallback + 目录名兜底）
        // 与孤儿三件套并存，验证六类反例
        let prefix = std::env::temp_dir().join(format!("oa_shims_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&prefix);
        let modules = prefix.join("node_modules");
        // 活包：bin 字段精确归属
        std::fs::create_dir_all(modules.join("live-pkg")).unwrap();
        std::fs::write(
            modules.join("live-pkg").join("package.json"),
            r#"{"name":"live-pkg","bin":{"live":"bin/l.js"}}"#,
        )
        .unwrap();
        // 加密 fallback 包：package.json 不可读，bin/ 脚本名归属（confidence 推断）
        std::fs::create_dir_all(modules.join("broken-pkg").join("bin")).unwrap();
        std::fs::write(
            modules.join("broken-pkg").join("bin").join("mystery.js"),
            "x",
        )
        .unwrap();
        // 归属反例的启动器：bin 字段归属（live）与 fallback bins 归属（mystery）
        for f in ["live", "live.cmd", "live.ps1", "mystery.cmd"] {
            std::fs::write(prefix.join(f), "x").unwrap();
        }
        // 孤儿三件套 + IPGSD 伴生（包目录已删）
        for f in ["orphan", "orphan.cmd", "orphan.ps1", "orphan.cmd.IPGSD"] {
            std::fs::write(prefix.join(f), "x").unwrap();
        }
        // 半套残缺：.ps1 + 无扩展名伴生（cmd 被 TSD 吃掉）仍是孤儿
        for f in ["half", "half.ps1"] {
            std::fs::write(prefix.join(f), "x").unwrap();
        }
        // 非候选：孤立 .ps1（无 sh 伴生，可能是用户自己的脚本）
        std::fs::write(prefix.join("lone.ps1"), "x").unwrap();
        // 非候选：.bat 不是 npm 产物（QClaw 的 pip.bat/python.bat 实测布局）
        std::fs::write(prefix.join("pip.bat"), "@echo off").unwrap();
        // 非候选：node 自管核心命令
        for f in ["npm", "npm.cmd", "npm.ps1", "npx.cmd", "corepack.ps1"] {
            std::fs::write(prefix.join(f), "x").unwrap();
        }
        // 非候选：目录即使叫 *.cmd 也不是启动器
        std::fs::create_dir_all(prefix.join("weird.cmd")).unwrap();

        let shims = npm_orphan_shims_in(&prefix);
        let bins: Vec<&str> = shims.iter().map(|s| s.bin.as_str()).collect();
        assert_eq!(bins, vec!["half", "orphan"], "{shims:?}");
        let orphan = shims.iter().find(|s| s.bin == "orphan").unwrap();
        assert_eq!(orphan.files.len(), 4, "sh + cmd + ps1 + IPGSD: {orphan:?}");
        assert!(orphan.files.contains(&prefix.join("orphan.cmd.IPGSD")));
        let half = shims.iter().find(|s| s.bin == "half").unwrap();
        assert_eq!(half.files.len(), 2, "{half:?}");
        assert_eq!(half.prefix, prefix);
        let _ = std::fs::remove_dir_all(&prefix);
    }

    #[test]
    fn orphan_shim_ownership_covers_fallback_and_dir_name() {
        // 归属双保险的第二条：包目录存在但 package.json 不可读时，
        // node_modules/<stem> 目录本身即是归属证据（fallback 包名取目录名）
        let prefix = std::env::temp_dir().join(format!("oa_shims_own_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&prefix);
        let modules = prefix.join("node_modules");
        std::fs::create_dir_all(modules.join("enc-pkg").join("bin")).unwrap();
        std::fs::write(modules.join("enc-pkg").join("bin").join("enc-pkg.js"), "x").unwrap();
        for f in ["enc-pkg", "enc-pkg.cmd", "enc-pkg.ps1"] {
            std::fs::write(prefix.join(f), "x").unwrap();
        }
        // bin 名与目录名不同（bin key ≠ 脚本名）：目录名兜底使其不算孤儿
        assert!(npm_orphan_shims_in(&prefix).is_empty());
        // 包目录移除后同一组启动器立即成为孤儿
        std::fs::remove_dir_all(modules.join("enc-pkg")).unwrap();
        let shims = npm_orphan_shims_in(&prefix);
        assert_eq!(shims.len(), 1);
        assert_eq!(shims[0].bin, "enc-pkg");
        let _ = std::fs::remove_dir_all(&prefix);
    }
}
