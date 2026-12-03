//! pip / uv / pipx 全局包采集。

use crate::model::{Confidence, Manager, Package};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{command_for, first_exe_on_path, run_command, strip_exe, tool_available};

// ---------------------------------------------------------------------------
// pip (CLI tools only) / uv tool / pipx
// ---------------------------------------------------------------------------

/// 采集 pip 全局包：对**每个**本机 python 环境（见 python_interpreters）运行
/// importlib.metadata 探测脚本，仅纳入提供命令行入口的包（纯库不属于路线 B 范畴），
/// 并剔除每个环境自带的引导设施（pip/setuptools/wheel——它们不是用户装的工具，
/// 多环境下逐个列出只会产生 ×N 的噪音行）。
pub fn collect_pip() -> Result<Vec<Package>> {
    let interpreters = python_interpreters();
    let timing = std::env::var_os("ORPHAN_AUDIT_TIMING").is_some();
    let mut outcomes: Vec<(usize, std::time::Duration, Result<Vec<Package>>)> = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (idx, py) in interpreters.into_iter().enumerate() {
            handles.push((
                idx,
                scope.spawn(move || {
                    let started = std::time::Instant::now();
                    let result = pip_packages_for(&py);
                    (started.elapsed(), result, py)
                }),
            ));
        }
        for (idx, handle) in handles {
            match handle.join() {
                Ok((elapsed, result, path)) => {
                    if timing {
                        eprintln!(
                            "[timing] pip {} ({:?}): {elapsed:?}",
                            path.display(),
                            result.as_ref().map(|p| p.len())
                        );
                    }
                    outcomes.push((idx, elapsed, result));
                }
                Err(_) => outcomes.push((
                    idx,
                    std::time::Duration::ZERO,
                    Err(anyhow::anyhow!("pip interpreter probe thread panicked")),
                )),
            }
        }
    });
    // 固定按解释器枚举顺序合并，避免并行调度改变同名包的来源顺序。
    outcomes.sort_by_key(|(idx, _, _)| *idx);
    let mut packages = Vec::new();
    for (_, _, result) in outcomes {
        if let Ok(mut ps) = result {
            packages.append(&mut ps);
        }
    }
    Ok(packages)
}

/// python 引导设施（环境自带的包，不参与审计）。
fn is_pip_infra(name: &str) -> bool {
    matches!(
        name.to_lowercase().replace('_', "-").as_str(),
        "pip" | "setuptools" | "wheel" | "pkg-resources" | "distribute"
    )
}

/// 用指定解释器枚举其 site-packages 里的发行包：输出**全部**发行包（含无入口的
/// 纯库）及其 `Requires-Dist` 基础依赖——依赖图的节点和边都在这里。
/// 失败（解释器损坏/输出不可解析）静默跳过该环境——多环境下单个坏环境
/// 不应让整个采集失败。
fn pip_packages_for(interpreter: &Path) -> Result<Vec<Package>> {
    const SCRIPT: &str = r#"
import json, sys
try:
    from importlib.metadata import distributions
except Exception:
    print(json.dumps([])); sys.exit(0)
out=[]
for d in distributions():
    name = d.metadata.get("Name")
    if not name:
        continue
    try:
        eps=[f"{ep.name}" for ep in d.entry_points if ep.group=="console_scripts"]
    except Exception:
        eps=[]
    reqs=[]
    for r in (d.metadata.get_all("Requires-Dist") or []):
        # 跳过 extra 依赖（`; extra == "..."`）：它们不是基础依赖
        if "extra ==" in r:
            continue
        # 截断版本约束 / extra 标记 / 环境标记，只留包名
        t = r.split(";")[0]
        for ch in ("[", "<", ">", "=", "!", "~", " ", "("):
            t = t.split(ch)[0]
        t = t.strip().replace("_", "-").replace(".", "-").lower()
        if t:
            reqs.append(t)
    out.append({"name":name,"version":d.version,"binaries":eps,
                "location":str(d.locate_file("")),"requires":reqs})
print(json.dumps(out))
"#;
    let mut cmd = Command::new(interpreter);
    cmd.args(["-c", SCRIPT]);
    let out = run_command(cmd)?;
    Ok(mark_pip_dependencies(parse_pip_dists(&out)?))
}

/// pip 发行包名归一化（PEP 503：`-` / `_` / `.` 等价，大小写不敏感）。
pub fn normalize_dist_name(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '-' | '_' | '.' => '-',
            other => other.to_ascii_lowercase(),
        })
        .collect()
}

/// 一个 python 发行包的探测结果（pip 采集内部形态：依赖图需要 requires）。
#[derive(Debug, Clone, PartialEq)]
pub struct PipDist {
    pub package: Package,
    /// Requires-Dist 里的基础依赖名（已归一化、已剔除 extra 依赖）。
    pub requires: Vec<String>,
}

/// 解析 python 探测脚本的 JSON（全量发行包；字段缺失按空处理）。
pub fn parse_pip_dists(out: &str) -> Result<Vec<PipDist>> {
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(out.trim()).with_context(|| "parsing python distribution json")?;
    let mut dists = Vec::new();
    for r in rows {
        let Some(name) = r.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let mut p = Package::new(name, Manager::Pip);
        p.version = r
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        p.binaries = r
            .get("binaries")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        p.install_path = r
            .get("location")
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        p.confidence = Confidence::Inferred;
        let requires = r
            .get("requires")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        dists.push(PipDist {
            package: p,
            requires,
        });
    }
    Ok(dists)
}

/// 依赖标记：被**本环境已安装**的其它发行包 Requires-Dist 引用的包标为
/// is_dependency（依赖包永不进入清理候选）。这是 pip 侧此前缺失的一环——
/// 实测本机 71 个 CLI 包里 49 个是别的包的依赖（numpy 被 36 个包依赖、
/// httpx 被 5 个依赖），全被当成可删候选。
///
/// 阶段 1 起返回**全部**发行包（含无入口的纯库）：库不是「不属于审计范畴」，
/// 而是以前看不见。依赖标记保留，但不再在这里丢弃；处置层（actions/GUI）
/// 负责把依赖挡在可删候选外。
pub fn mark_pip_dependencies(mut dists: Vec<PipDist>) -> Vec<Package> {
    let installed: std::collections::HashMap<String, usize> = dists
        .iter()
        .enumerate()
        .map(|(i, d)| (normalize_dist_name(&d.package.name), i))
        .collect();
    // 先保留正向边（requires），再一次性反推反向边（required_by）：
    // 判定层要回答的「删了它会影响谁」靠的就是反向边。
    for i in 0..dists.len() {
        // Requires-Dist 可能重复（同一发行包的不同 extra 会各写一次），
        // 去重后正向边才是「它需要哪些包」而不是「元数据写了几行」。
        let mut requires = dists[i].requires.clone();
        requires.sort();
        requires.dedup();
        let owner = dists[i].package.name.clone();
        dists[i].package.requires = requires.clone();
        let own = normalize_dist_name(&dists[i].package.name);
        for r in requires {
            if r == own {
                continue;
            }
            if let Some(&j) = installed.get(&r) {
                if j != i {
                    dists[j].package.required_by.push(owner.clone());
                }
            }
        }
    }
    for d in &mut dists {
        d.package.required_by.sort();
        d.package.required_by.dedup();
        d.package.is_dependency = !d.package.required_by.is_empty();
    }
    dists
        .into_iter()
        .filter(|d| !is_pip_infra(&d.package.name))
        .map(|d| d.package)
        .collect()
}

/// 枚举本机**全部** python 环境（多环境检测，返回解释器 exe 路径，去重）：
/// 1. `py -0p`——py 启动器注册表里的一切（系统安装 / 自定义注册 / uv / conda），
///    2026-11-19 实测能发现 CodeBuddy 注册的 venv 与 uv 托管解释器；
/// 2. 常见安装根目录（文件系统兜底，py 缺失时仍能发现）；
/// 3. PATH 上首个 python.exe（保持旧采集行为：主解释器必在列）。
///
/// 项目内 .venv 不扫：那些包是项目依赖而非全局 CLI 工具（经 py 注册的除外）。
pub fn python_interpreters() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let add = |p: PathBuf, out: &mut Vec<PathBuf>| {
        // 小写比较去重（py -0p 与 fs 枚举可能给出大小写不同的同一路径）
        if p.is_file() && !out.iter().any(|x| same_path(x, &p)) {
            out.push(p);
        }
    };
    let mut py_cmd = Command::new("py");
    py_cmd.arg("-0p");
    if let Ok(o) = run_command(py_cmd) {
        for p in parse_py_list(&o) {
            add(p, &mut out);
        }
    }
    for root in python_install_roots() {
        add(root.join("python.exe"), &mut out);
    }
    if let Some(p) = first_exe_on_path("python") {
        add(p, &mut out);
    }
    out
}

/// 解析 `py -0p` 输出（纯函数，便于单测）。每行形如：
/// ` -V:3.13 *        C:\Program Files\Python313\python.exe`
/// （tag 后可能有 `*` 默认标记；**路径可含空格**，须取行尾整段）。
pub fn parse_py_list(out: &str) -> Vec<PathBuf> {
    out.lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let rest = line.strip_prefix("-V:")?;
            // 跳过 tag 与可选的 "*" 标记，剩余整段（trim 后）是解释器路径
            let after_tag = rest.split_once(char::is_whitespace).map(|(_, s)| s)?;
            let after_tag = after_tag
                .trim_start()
                .strip_prefix("* ")
                .unwrap_or(after_tag);
            let path = after_tag.trim_start();
            (!path.is_empty()).then(|| PathBuf::from(path))
        })
        .collect()
}

/// 常见 python 安装根目录（每根下应有 python.exe 与 Lib\site-packages）：
/// 系统安装、用户安装、conda 基环境与命名环境、uv 托管解释器
/// （uv 目录实测可能位于 %LOCALAPPDATA% 或 %APPDATA%）。
fn python_install_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let glob = |dir: &Path, prefix: &str, out: &mut Vec<PathBuf>| {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                if p.is_dir() && name.starts_with(prefix) {
                    out.push(p);
                }
            }
        }
    };
    // 系统安装：C:\Program Files\Python3*（含 x86）
    glob(Path::new(r"C:\Program Files"), "Python3", &mut roots);
    glob(Path::new(r"C:\Program Files (x86)"), "Python3", &mut roots);
    // 用户安装：%LOCALAPPDATA%\Programs\Python\Python3*
    if let Some(user_py) = dirs::cache_dir().map(|d| d.join("Programs").join("Python")) {
        glob(&user_py, "Python3", &mut roots);
    }
    // conda：~/anaconda3|miniconda3 基环境 + envs\* 命名环境
    if let Some(home) = dirs::home_dir() {
        for base in ["anaconda3", "miniconda3"] {
            let root = home.join(base);
            if root.join("python.exe").is_file() {
                roots.push(root.clone());
            }
            let envs = root.join("envs");
            if let Ok(entries) = std::fs::read_dir(&envs) {
                for e in entries.flatten() {
                    if e.path().join("python.exe").is_file() {
                        roots.push(e.path());
                    }
                }
            }
        }
    }
    // uv 托管：%LOCALAPPDATA%\uv\python\* 与 %APPDATA%\uv\python\*
    for uv_root in [dirs::cache_dir(), dirs::data_dir()].into_iter().flatten() {
        let py_dir = uv_root.join("uv").join("python");
        if let Ok(entries) = std::fs::read_dir(&py_dir) {
            for e in entries.flatten() {
                if e.path().join("python.exe").is_file() {
                    roots.push(e.path());
                }
            }
        }
    }
    roots
}

/// Windows 路径大小写不敏感的相等比较（py -0p 与 fs 枚举可能给出大小写不同的写法）。
fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// 解析 python entry_points 探测脚本的 JSON 输出（纯函数，便于单测）。
/// 兼容旧形状（无 requires 字段，按空处理）。
pub fn parse_pip_entrypoints(out: &str) -> Result<Vec<Package>> {
    Ok(parse_pip_dists(out)?
        .into_iter()
        .map(|d| d.package)
        .collect())
}

/// `uv tool list` 输出解析（纯函数，便于单测）：
/// 头行 "name vX.Y.Z"（或 "name vX.Y.Z (path)"），子行 "- bin"。
pub fn parse_uv_list(out: &str) -> Vec<Package> {
    let mut packages = Vec::new();
    let mut current: Option<Package> = None;
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- ") {
            if let Some(p) = current.as_mut() {
                p.binaries.push(strip_exe(rest.trim()).to_string());
            }
        } else {
            if let Some(p) = current.take() {
                packages.push(p);
            }
            // 格式: "name vX.Y.Z" 或 "name vX.Y.Z (path)"，path 段是 venv 目录
            // （atime 探测与新装观察期都依赖 install_path，不能丢）
            let mut parts = trimmed.split_whitespace();
            let name = parts.next().unwrap_or("").to_string();
            let version = parts
                .find(|s| s.starts_with('v'))
                .map(|s| s[1..].to_string());
            let install_path = trimmed
                .find('(')
                .and_then(|i| trimmed[i + 1..].strip_suffix(')'))
                .map(PathBuf::from);
            let mut p = Package::new(name, Manager::Uv);
            p.version = version;
            p.install_path = install_path;
            p.confidence = Confidence::Exact;
            current = Some(p);
        }
    }
    if let Some(p) = current {
        packages.push(p);
    }
    packages
}

pub fn collect_uv() -> Result<Vec<Package>> {
    if !tool_available("uv") {
        return Ok(Vec::new());
    }
    let mut cmd = command_for("uv");
    cmd.args(["tool", "list"]);
    let out = run_command(cmd)?;
    let mut packages = parse_uv_list(&out);
    // `uv tool list` 只在可编辑安装时打印 "(path)"；常规安装的 venv 目录按
    // UV_TOOL_DIR（默认 %APPDATA%\uv\tools）\<包名> 推导。install_path 缺失会让
    // atime 探测失效（实测 headroom-ai 的 install_path 为空）。
    if packages.iter().any(|p| p.install_path.is_none()) {
        if let Some(root) = uv_tool_dir() {
            for p in &mut packages {
                if p.install_path.is_none() {
                    let cand = root.join(&p.name);
                    if cand.is_dir() {
                        p.install_path = Some(cand);
                    }
                }
            }
        }
    }
    Ok(packages)
}

/// uv 工具 venv 根目录：`UV_TOOL_DIR` > `%APPDATA%\uv\tools`（uv 默认）。
fn uv_tool_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("UV_TOOL_DIR") {
        if !d.is_empty() {
            return Some(PathBuf::from(d));
        }
    }
    dirs::data_dir().map(|d| d.join("uv").join("tools"))
}

/// `pipx list --json` 输出解析（纯函数，便于单测）。
pub fn parse_pipx_json(out: &str) -> Result<Vec<Package>> {
    let json: serde_json::Value =
        serde_json::from_str(out).with_context(|| "parsing pipx list --json")?;
    let mut packages = Vec::new();
    if let Some(venvs) = json.get("venvs").and_then(|v| v.as_object()) {
        // pipx venvs 固定布局：<PIPX_HOME>/venvs/<name>（默认 %LOCALAPPDATA%\pipx）。
        // install_path 供 atime 探测与新装观察期使用。
        let pipx_home = std::env::var_os("PIPX_HOME")
            .map(PathBuf::from)
            .or_else(|| dirs::data_local_dir().map(|d| d.join("pipx")));
        for (name, val) in venvs {
            let mut p = Package::new(name, Manager::Pipx);
            p.version = val
                .get("metadata")
                .and_then(|m| m.get("main_package"))
                .and_then(|m| m.get("version"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            p.binaries = val
                .get("apps")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .map(|s| s.to_string())
                        .collect()
                })
                .unwrap_or_default();
            p.install_path = pipx_home.as_ref().map(|h| h.join("venvs").join(name));
            p.confidence = Confidence::Exact;
            packages.push(p);
        }
    }
    Ok(packages)
}

pub fn collect_pipx() -> Result<Vec<Package>> {
    if !tool_available("pipx") {
        return Ok(Vec::new());
    }
    let mut cmd = command_for("pipx");
    cmd.args(["list", "--json"]);
    let out = run_command(cmd)?;
    parse_pipx_json(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_py_list_extracts_paths_with_spaces() {
        // `py -0p` 实测格式：tag + 可选 * 默认标记 + 路径（可含空格，取行尾整段）
        let out = concat!(
            " -V:3.13 *        C:\\Program Files\\Python313\\python.exe\n",
            " -V:3.11          C:\\Users\\qi.shao\\CodeBuddy\\py311\\python.exe\n",
            " -V:Astral/CPython3.12.13 C:\\Users\\qi.shao\\AppData\\Roaming\\uv\\python\\cpython-3.12\\python.exe\n",
        );
        let paths = parse_py_list(out);
        assert_eq!(paths.len(), 3);
        assert_eq!(
            paths[0],
            PathBuf::from(r"C:\Program Files\Python313\python.exe")
        );
        assert!(paths[2].ends_with(r"cpython-3.12\python.exe"));
        // 非 -V 行（表头/错误输出）与无路径的残行都不产生条目
        assert!(parse_py_list("Installed Pythons found\n -V:broken\n").is_empty());
    }

    #[test]
    fn pip_infra_packages_are_excluded() {
        assert!(is_pip_infra("pip"));
        assert!(is_pip_infra("setuptools"));
        assert!(is_pip_infra("Wheel"));
        assert!(is_pip_infra("pkg_resources"));
        assert!(!is_pip_infra("httpx"));
        assert!(!is_pip_infra("pipx")); // 前缀相同但不是引导设施
    }

    #[test]
    fn uv_list_parses_headers_bins_and_path_suffix() {
        let out = "dusty v0.1.0\n- dusty\n- dustbin\n\nother v2.0.1 (C:\\tools\\other)\n- other\n";
        let ps = parse_uv_list(out);
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].name, "dusty");
        assert_eq!(ps[0].version.as_deref(), Some("0.1.0"));
        assert_eq!(ps[0].binaries, vec!["dusty", "dustbin"]);
        assert_eq!(ps[1].name, "other");
        assert_eq!(ps[1].version.as_deref(), Some("2.0.1")); // "(path)" 后缀不污染版本
        assert_eq!(ps[1].binaries, vec!["other"]);
        // "(path)" 段是 venv 目录，必须保留（atime 与新装观察期依赖）
        assert_eq!(
            ps[1].install_path.as_deref(),
            Some(std::path::Path::new(r"C:\tools\other"))
        );
        assert!(ps[0].install_path.is_none()); // 无 path 段的行保持 None
        assert!(parse_uv_list("").is_empty());
    }

    #[test]
    fn pipx_json_parses_venvs_apps_and_version() {
        let out = r#"{"venvs":{"ruff":{"metadata":{"main_package":{"version":"0.8.0"}},"apps":["ruff","ruff-lsp"]}}}"#;
        let ps = parse_pipx_json(out).unwrap();
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].name, "ruff");
        assert_eq!(ps[0].version.as_deref(), Some("0.8.0"));
        assert_eq!(ps[0].binaries, vec!["ruff", "ruff-lsp"]);
        // install_path 按 <PIPX_HOME>/venvs/<name> 推断（venvs 布局固定）
        let ip = ps[0].install_path.as_ref().expect("pipx install_path");
        assert!(ip.ends_with("ruff"), "got {}", ip.display());
        assert_eq!(parse_pipx_json("{}").unwrap(), Vec::<Package>::new());
    }

    #[test]
    fn pip_entrypoints_parses_name_binaries_location() {
        let out = r#"[{"name":"httpie","version":"3.2.0","binaries":["http","https"],"location":"C:\\py\\Lib\\site-packages"},{"version":"1.0"}]"#;
        let ps = parse_pip_entrypoints(out).unwrap();
        assert_eq!(ps.len(), 1); // 缺 name 的行跳过
        assert_eq!(ps[0].name, "httpie");
        assert_eq!(ps[0].binaries, vec!["http", "https"]);
        assert_eq!(
            ps[0].install_path,
            Some(PathBuf::from("C:\\py\\Lib\\site-packages"))
        );
    }

    #[test]
    fn pip_dependency_marking_covers_shared_site_packages() {
        // 实测形态：numpy 被 torch 依赖、httpx 被 huggingface_hub 依赖；
        // 纯库（无 console_scripts）不参与审计，但它的依赖边必须被计入
        let out = r#"[
          {"name":"numpy","version":"2.1","binaries":["f2py","numpy-config"],"location":"C:\\py\\Lib\\site-packages","requires":["python-dateutil"]},
          {"name":"torch","version":"2.6","binaries":["torchrun"],"location":"C:\\py\\Lib\\site-packages","requires":["numpy","sympy"]},
          {"name":"sympy","version":"1.13","binaries":["isympy"],"location":"C:\\py\\Lib\\site-packages","requires":["mpmath"]},
          {"name":"httpx","version":"0.27","binaries":["httpx"],"location":"C:\\py\\Lib\\site-packages","requires":[]},
          {"name":"datasets","version":"3.1","binaries":["datasets-cli"],"location":"C:\\py\\Lib\\site-packages","requires":["httpx"]},
          {"name":"purelib","version":"0.1","binaries":[],"location":"C:\\py\\Lib\\site-packages","requires":["numpy"]},
          {"name":"pip","version":"24","binaries":["pip"],"location":"C:\\py\\Lib\\site-packages","requires":[]},
          {"name":"standalone","version":"1.0","binaries":["standalone"],"location":"C:\\py\\Lib\\site-packages","requires":["missing-pkg"]}
        ]"#;
        let ps = mark_pip_dependencies(parse_pip_dists(out).unwrap());
        // 阶段 1：纯库也保留（可见），只剔除引导设施 pip；8 - 1 = 7
        assert_eq!(ps.len(), 7);
        let find = |n: &str| ps.iter().find(|p| p.name == n).unwrap();
        assert!(find("numpy").is_dependency, "被 torch / purelib 依赖");
        assert!(find("sympy").is_dependency, "被 torch 依赖");
        assert!(find("httpx").is_dependency, "被 datasets 依赖");
        assert!(!find("torch").is_dependency, "没人依赖 torch");
        assert!(!find("purelib").is_dependency, "纯库自身没被依赖");
        assert!(find("numpy").required_by.contains(&"torch".into()));
        assert!(find("numpy").required_by.contains(&"purelib".into()));
        assert!(find("torch").requires.contains(&"numpy".into()));
        assert!(
            find("datasets").required_by.is_empty(),
            "datasets 是直接装的，没人依赖它"
        );
        assert!(
            !find("standalone").is_dependency,
            "依赖未安装的包不算反向边"
        );
    }
}
