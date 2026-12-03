//! import 钩子事件：python `.pth` / node `NODE_OPTIONS --require` 钩子的**消费端**。
//!
//! 与 etw.rs 同构：钩子（由 `orphan-audit hooks install` 部署，运行在各解释器/
//! node 进程内部）把每次顶层 import / node_modules 解析追加为一行 JSONL；
//! 本模块只读不写采集逻辑。与 ETW 互补的准确率优势：
//! - ETW 只见 `python.exe` 启动，无法归因到包；import 钩子天然按模块/包归因
//! - 覆盖 IDE / agent / 项目脚本的一切 import 使用（shell 历史/配置完全看不到）
//! - 每条事件带精确时间戳（PSReadLine 历史无时间戳）
//!
//! 日志格式（每行一条）：
//!   {"kind":"py","module":"fitz","ts":"2026-11-19T…","interp":"C:\\…\\python.exe"}
//!   {"kind":"js","module":"firecrawl-cli","ts":"…","exe":"node.exe"}
//! node 侧 module 已是 node_modules 首段包名（scoped 保留 @scope/pkg 形态）。

use crate::model::{Manager, Package, SignalSource, UsageEvent};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 默认 import 事件日志：数据目录下 imports/events.jsonl（与 etw/ 平级）。
/// OA_IMPORT_LOG 可整体重定向（钩子写侧与 deep 模式同环境变量，测试隔离 /
/// 避开被管控目录）；读写两侧共用本函数，覆盖自然一致。
pub fn default_import_log_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("OA_IMPORT_LOG") {
        if !p.trim().is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    dirs::data_dir().map(|d| d.join("orphan-audit").join("imports").join("events.jsonl"))
}

/// 钩子宿主目录：hooks install 把钩子文件部署到这里，.pth / NODE_OPTIONS 引用它。
pub fn default_hook_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("orphan-audit").join("hooks"))
}

/// 钩子是否已安装（hooks install 部署的标记文件在钩子目录里；uninstall 会摘除）。
pub fn hooks_installed() -> bool {
    default_hook_dir().is_some_and(|d| d.join("oa_node_hook.cjs").is_file())
}

/// 模块 / 文件路径 → 发行包的身份索引。
///
/// 这是 import 归因的核心：模块名（`fitz`）本身不是包名（`PyMuPDF`），
/// 多个环境还可能各装一份同名包。优先级：
/// 1. **精确 origin 路径**：dist 的 `RECORD` 列出 `fitz/__init__.py` →
///    `site-packages/fitz/__init__.py` 的完整路径只属于一个包；
/// 2. **npm/cargo 的安装目录前缀**：`node_modules/@scope/pkg/...` 归到该包；
/// 3. **top_level.txt / RECORD 顶层名**：只在旧日志没有 origin 时兜底。
///
/// 边界：如果 origin 明确落在 site-packages / node_modules 里却匹配不到任何
/// 已安装包，**不回退按模块名猜测**——那正是跨环境误归因的来源。
#[derive(Debug, Clone, Default)]
pub struct ModuleIndex {
    /// 顶层模块名（小写）→ 包名。
    by_module: HashMap<String, String>,
    /// 精确文件路径（小写、正斜杠）→ 包名。
    by_origin: HashMap<String, String>,
    /// 安装目录前缀（小写、正斜杠）→ 包名；按长度降序，长前缀优先。
    path_owners: Vec<(String, String)>,
}

impl ModuleIndex {
    pub fn build(packages: &[Package]) -> Self {
        let mut idx = Self::default();
        // 同一个 site-packages 根只扫一遍：332 个包逐个扫整根会做 10 万次
        // METADATA 读取。先按根分组，再一次性把该根里的 dist 归给 owner。
        let mut python_roots: HashMap<PathBuf, Vec<String>> = HashMap::new();
        for p in packages {
            match p.manager {
                Manager::Npm | Manager::Cargo => {
                    if let Some(root) = &p.install_path {
                        idx.path_owners.push((normalize_path(root), p.name.clone()));
                    }
                    // node 的 module 字段本身就是包名；cargo 的 bin 名也直接可用
                    idx.by_module
                        .entry(p.name.to_ascii_lowercase())
                        .or_insert_with(|| p.name.clone());
                    for b in &p.binaries {
                        idx.by_module
                            .entry(b.to_ascii_lowercase())
                            .or_insert_with(|| p.name.clone());
                    }
                }
                Manager::Pip | Manager::Uv | Manager::Pipx => {
                    for root in python_site_roots(p) {
                        python_roots.entry(root).or_default().push(p.name.clone());
                    }
                }
                _ => {}
            }
        }
        for (root, names) in python_roots {
            idx.index_python_site(&root, &names);
        }
        idx.path_owners
            .sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
        idx
    }

    fn index_python_site(&mut self, root: &Path, packages: &[String]) {
        let owners: HashMap<String, &str> = packages
            .iter()
            .map(|p| (crate::inventory::normalize_dist_name(p), p.as_str()))
            .collect();
        for dist in dist_info_dirs(root) {
            let Some(dist_name) = dist_metadata_name(&dist) else {
                continue;
            };
            let Some(package) = owners.get(&crate::inventory::normalize_dist_name(&dist_name))
            else {
                continue;
            };
            for module in top_level_modules_for_dist(&dist) {
                self.by_module
                    .entry(module.to_ascii_lowercase())
                    .or_insert_with(|| (*package).to_string());
            }
            for rel in record_files(&dist) {
                let full = root.join(&rel);
                self.by_origin
                    .entry(normalize_path(&full))
                    .or_insert_with(|| (*package).to_string());
                if let Some(top) = top_component(&rel) {
                    self.by_module
                        .entry(top)
                        .or_insert_with(|| (*package).to_string());
                }
            }
        }
    }

    /// 顶层模块名 → 包名（`attribute_cmdline` 的 `python -m` 分支共用）。
    pub fn module_map(&self) -> HashMap<String, String> {
        self.by_module.clone()
    }

    /// 把一个 import 事件归到包名。`origin` 是钩子记录的模块文件路径
    /// （Python 的 `spec.origin` / Node 的 `resolved`）。
    pub fn resolve(&self, module: &str, origin: Option<&str>) -> Option<String> {
        if let Some(origin) = origin {
            let norm = normalize_path(Path::new(strip_file_url(origin)));
            if let Some(pkg) = self.by_origin.get(&norm) {
                return Some(pkg.clone());
            }
            if let Some((_, pkg)) = self
                .path_owners
                .iter()
                .find(|(root, _)| path_under(&norm, root))
            {
                return Some(pkg.clone());
            }
            // 明确在第三方目录里却对不上：宁可丢掉，也不跨环境猜
            if is_third_party_path(&norm) {
                return None;
            }
        }
        self.by_module.get(&module.to_ascii_lowercase()).cloned()
    }
}

/// 把一行 import JSON 归因到包；没有可用映射时返回 None。
pub fn read_import_events_since_indexed(
    path: &Path,
    since: Option<DateTime<Utc>>,
    index: &ModuleIndex,
) -> anyhow::Result<Vec<UsageEvent>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(path)?;
    let mut events = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let (Some(module), Some(ts_str)) = (
            v.get("module").and_then(|x| x.as_str()),
            v.get("ts").and_then(|x| x.as_str()),
        ) else {
            continue;
        };
        let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) else {
            continue;
        };
        let ts = ts.with_timezone(&Utc);
        if since.is_some_and(|s| ts < s) {
            continue;
        }
        let origin = v
            .get("origin")
            .and_then(|x| x.as_str())
            .or_else(|| v.get("resolved").and_then(|x| x.as_str()));
        let Some(package) = index.resolve(module, origin) else {
            continue;
        };
        let mut ev = UsageEvent::new(package, ts, SignalSource::Import);
        ev.command_line = origin.map(str::to_string);
        events.push(ev);
    }
    Ok(events)
}

/// Python 侧的 site-packages 根（pip 直接给根；uv/pipx 给 venv 根）。
fn python_site_roots(p: &Package) -> Vec<PathBuf> {
    let Some(root) = p.install_path.as_ref() else {
        return Vec::new();
    };
    if root.file_name().is_some_and(|n| {
        let n = n.to_string_lossy().to_ascii_lowercase();
        n == "site-packages" || n == "dist-packages"
    }) {
        return vec![root.clone()];
    }
    let mut out = Vec::new();
    let lib = root.join("Lib").join("site-packages");
    if lib.is_dir() {
        out.push(lib);
    }
    if let Ok(entries) = std::fs::read_dir(root.join("lib")) {
        for e in entries.flatten() {
            let sp = e.path().join("site-packages");
            if sp.is_dir() {
                out.push(sp);
            }
        }
    }
    out
}

/// 读 dist 的 `RECORD`，只保留可能是模块 origin 的文件（.py/.pyd/.so/.dll）。
fn record_files(dist_dir: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(dist_dir.join("RECORD")) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| {
            let rel = line.split(',').next()?.trim();
            if rel.is_empty() || rel.contains("..") {
                return None;
            }
            let rel = rel.replace('\\', "/");
            let lower = rel.to_ascii_lowercase();
            (lower.ends_with(".py")
                || lower.ends_with(".pyd")
                || lower.ends_with(".so")
                || lower.ends_with(".dll"))
            .then_some(rel)
        })
        .collect()
}

/// 路径的顶层模块名：`fitz/__init__.py` → `fitz`，`cv2/cv2.pyd` → `cv2`。
fn top_component(rel: &str) -> Option<String> {
    let first = rel.split('/').next()?;
    if first.is_empty()
        || first == ".."
        || first.ends_with(".dist-info")
        || first.ends_with(".egg-info")
        || first == "__pycache__"
        || first == "Scripts"
        || first == "bin"
    {
        return None;
    }
    let name = first
        .strip_suffix(".py")
        .or_else(|| first.strip_suffix(".pyd"))
        .or_else(|| first.strip_suffix(".so"))
        .or_else(|| first.strip_suffix(".dll"))
        .unwrap_or(first);
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

fn normalize_path(p: &Path) -> String {
    p.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("//?/")
        .to_ascii_lowercase()
}

fn strip_file_url(s: &str) -> &str {
    s.strip_prefix("file:///")
        .or_else(|| s.strip_prefix("file://"))
        .unwrap_or(s)
}

fn path_under(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn is_third_party_path(norm: &str) -> bool {
    norm.contains("/site-packages/")
        || norm.contains("/dist-packages/")
        || norm.contains("/node_modules/")
}

/// import 日志缺失时的降级警告；None = 正常态（日志在，或压根没装钩子）。
///
/// 实机取证 2026-11-20：安全代理把整个 events.jsonl 隔离成 `.IPGSD` 副本后，
/// `read_import_events_since` 对缺失文件返回空且零提示——import 证据静默归零，
/// 靠它撑住 indirect 的包会无声滑向 unused（误判可删方向）。ETW 侧的
/// 「降级必须显式」原则在此对称补齐。钩子写侧是 append 模式，用户自己
/// 进程的下次 import 会自动重建日志，无需工具侧干预。
/// 安全代理隔离日志文件时的影子路径（events.jsonl → events.jsonl.IPGSD）。
/// 只拼路径查存在性，**绝不读内容**（TSD 红线）。审计警告与 `hooks status`
/// 诊断（CLI）共用。
pub fn shadow_path(log: &Path) -> PathBuf {
    let mut s = log.as_os_str().to_os_string();
    s.push(".IPGSD");
    PathBuf::from(s)
}

pub fn import_log_warning(log: &Path, hooks_installed: bool) -> Option<String> {
    if log.exists() || !hooks_installed {
        return None;
    }
    let shadow = shadow_path(log);
    if shadow.is_file() {
        Some(format!(
            "[imports] log was quarantined by security software ({}); import evidence \
             unavailable — it self-recreates on your next import",
            shadow.display()
        ))
    } else {
        Some(
            "[imports] log missing but hooks are installed — no import events recorded \
             yet (or the log was moved)"
                .into(),
        )
    }
}

/// 从落盘日志读取 import 事件（带 since 窗口过滤；None = 不过滤）。
/// 缺 module / ts 的行视为损坏数据跳过（钩子写侧保证原子单行追加）。
pub fn read_import_events_since(
    path: &Path,
    since: Option<DateTime<Utc>>,
) -> anyhow::Result<Vec<UsageEvent>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(path)?;
    let mut events = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let (Some(module), Some(ts_str)) = (
            v.get("module").and_then(|x| x.as_str()),
            v.get("ts").and_then(|x| x.as_str()),
        ) else {
            continue;
        };
        let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) else {
            continue;
        };
        let ts = ts.with_timezone(&Utc);
        if since.is_some_and(|s| ts < s) {
            continue;
        }
        events.push(UsageEvent::new(module, ts, SignalSource::Import));
    }
    Ok(events)
}

/// 测试与手工探针用：追加一条 import 事件。
pub fn append_import_event(path: &Path, module: &str, kind: &str) -> anyhow::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let rec = serde_json::json!({
        "kind": kind,
        "module": module,
        "ts": Utc::now().to_rfc3339(),
    });
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{rec}")?;
    Ok(())
}

/// 构建 顶层模块名 -> 包名 映射（仅 pip 系：npm 的 import 事件本身就是包名）。
/// 数据源是 site-packages 里各 `*.dist-info/top_level.txt`（pip 标准产物，
/// 纯文件读取，不 spawn python——TSD 树内 python stdout 不可靠的教训同 npm）。
///
/// 关键边界：多个 pip 包共享同一个 site-packages 根时，**根只扫一次**，
/// 且模块归属由 `dist-info` 的包名决定——旧实现按“每个包扫一遍根、先写入者
/// 通吃”会把整个根的所有模块都记到第一个包，既慢（×包数）又错。
pub fn module_to_package_map(packages: &[Package]) -> HashMap<String, String> {
    use crate::inventory::normalize_dist_name;
    use crate::model::Manager;

    // 只保留当前审计清单里的 pip/uv/pipx 包名，避免把依赖包/系统包也映射进来。
    let mut owners: HashMap<String, String> = HashMap::new();
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut seen_roots = std::collections::HashSet::new();
    for p in packages {
        let root = match p.manager {
            Manager::Pip => p.install_path.clone(),
            Manager::Uv | Manager::Pipx => p
                .install_path
                .as_ref()
                .map(|r| r.join("Lib").join("site-packages")),
            _ => None,
        };
        if let Some(root) = root {
            if seen_roots.insert(root.clone()) {
                roots.push(root);
            }
            owners
                .entry(normalize_dist_name(&p.name))
                .or_insert_with(|| p.name.clone());
        }
    }

    let mut map = HashMap::new();
    for root in roots {
        for dist in dist_info_dirs(&root) {
            let Some(dist_name) = dist_metadata_name(&dist) else {
                continue;
            };
            let Some(package_name) = owners.get(&normalize_dist_name(&dist_name)) else {
                continue;
            };
            for module in top_level_modules_for_dist(&dist) {
                map.entry(module.to_ascii_lowercase())
                    .or_insert_with(|| package_name.clone());
            }
        }
    }
    map
}

/// 枚举一个 site-packages 目录下的 `*.dist-info` / `*.egg-info` 目录。
fn dist_info_dirs(site_packages: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(site_packages) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            e.path().is_dir() && (name.ends_with(".dist-info") || name.ends_with(".egg-info"))
        })
        .map(|e| e.path())
        .collect()
}

/// 从 `METADATA` / `PKG-INFO` 读取包名；缺失时从目录名去掉版本后缀。
fn dist_metadata_name(dist_dir: &Path) -> Option<String> {
    for file in ["METADATA", "PKG-INFO"] {
        let Ok(raw) = std::fs::read_to_string(dist_dir.join(file)) else {
            continue;
        };
        for line in raw.lines() {
            if let Some(name) = line.strip_prefix("Name:") {
                let name = name.trim();
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
    }
    let file_name = dist_dir.file_name()?.to_string_lossy().to_string();
    let stem = file_name
        .strip_suffix(".dist-info")
        .or_else(|| file_name.strip_suffix(".egg-info"))?
        .to_string();
    // `<name>-<version>`：版本段以数字开头；包名内部允许连字符，
    // 从右往左找第一个“数字开头”的段，避免把 `foo-bar-1.0` 截成 `foo`。
    let mut parts: Vec<&str> = stem.split('-').collect();
    while let Some(last) = parts.last() {
        if last.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            parts.pop();
        } else {
            break;
        }
    }
    let name = parts.join("-");
    (!name.is_empty()).then_some(name)
}

/// 读取单个 dist-info 的 `top_level.txt` 模块名。
fn top_level_modules_for_dist(dist_dir: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(dist_dir.join("top_level.txt")) else {
        return Vec::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// 把带命令行的事件按命令行里的包路径/`-m 模块` 归因成包级事件。
/// ETW 的 binary 只是进程镜像名（node.exe/python.exe），对解释器类进程
/// 必须靠 command_line 里的路径指向（npm bin 脚本、site-packages 内脚本）
/// 或 `-m <模块>`（经 top_level 映射）才能落到具体包。
/// 管理动作天然排除：`pip uninstall -y numpy` / `npm uninstall -g pkg`
/// 不含任何包 install_path，不会归因出事件。
pub fn attribute_cmdline(
    events: &[UsageEvent],
    packages: &[Package],
    module_map: &HashMap<String, String>,
) -> Vec<UsageEvent> {
    use crate::model::Manager;

    // 路径小写化是事件 × 包的热循环里最贵的分配；包清单在整次归因中不变，
    // 先算一次。按 packages 原顺序保留 Owner，归因输出顺序与旧实现一致。
    enum Owner<'a> {
        Cargo(&'a Package),
        Path(&'a Package, String),
    }
    let owners: Vec<Owner<'_>> = packages
        .iter()
        .filter_map(|p| match p.manager {
            Manager::Pip => None,
            Manager::Cargo => Some(Owner::Cargo(p)),
            _ => p
                .install_path
                .as_ref()
                .map(|path| Owner::Path(p, path.to_string_lossy().to_ascii_lowercase())),
        })
        .collect();
    let has_cargo = owners.iter().any(|owner| matches!(owner, Owner::Cargo(_)));

    let mut out = Vec::new();
    for ev in events {
        // 只处理 ETW 命令行：import 事件已经按模块/RECORD 归因好了，
        // 它的 command_line 是模块文件路径，拿它再跑一遍路径匹配既重复又慢
        // （29 万条 import × 369 包的子串扫描是实测 6.6 秒的大头）。
        if ev.source != SignalSource::Etw {
            continue;
        }
        let Some(cmd) = &ev.command_line else {
            continue;
        };
        // 只有解释器/外壳/cargo 的命令行才可能指向包脚本；msedge、steam 这类
        // 长命令行既不可能归因，做小写化和分词只是浪费（ETW 94k 条里大多数）。
        let bin = crate::model::basename(&ev.binary).to_ascii_lowercase();
        let relevant = matches!(
            bin.as_str(),
            "python.exe"
                | "pythonw.exe"
                | "node.exe"
                | "node"
                | "cmd.exe"
                | "powershell.exe"
                | "pwsh.exe"
                | "bash.exe"
                | "bash"
                | "sh"
        ) || bin.starts_with("cargo");
        if !relevant {
            continue;
        }
        let cmd_lower = cmd.to_ascii_lowercase();
        // 命令行分词只做一次：cargo 匹配需要 token，旧实现每个 cargo 包都
        // 把整条（常含多行脚本的）命令行重新分一次词。
        // 先做廉价的子串判断：不含 "cargo" 的命令行不可能命中任何 cargo 包，
        // 不必为它分词（94k 条 ETW 里绝大多数是 msedge/powershell 的长命令行）。
        let tokens = (has_cargo && cmd_lower.contains("cargo")).then(|| split_cmd_tokens(cmd));
        // 1) 命令行包含某包 install_path（大小写不敏感 + **边界**匹配——
        //    命令行引号/转义形态多变，路径子串是最稳健的锚点，但必须落在
        //    目录边界上：`node_modules\lodash` 是 `node_modules\lodash-cli`
        //    的子串，无边界检查会把相邻包的执行误归因过来。
        //    pip 除外：其 install_path 是同解释器全部 pip 包共享的
        //    site-packages 根，命中无法区分是哪个包——路径归因整体跳过，
        //    pip 的命令行归因由下方 `-m 模块` → top_level 映射承担）
        for owner in &owners {
            match owner {
                // cargo 的 install_path 是 rustup/插件共享的 bin 目录：
                // `cargo.exe` 自己的命令行必然命中该目录，会把所有插件一起
                // 归因成「执行过」。因此 cargo 只看可执行文件是否该插件，
                // 或是否 `cargo <sub>` 分发。
                Owner::Cargo(p) => {
                    let matched = tokens
                        .as_deref()
                        .is_some_and(|toks| cargo_event_matches(toks, p));
                    if matched {
                        let mut hit =
                            UsageEvent::new(p.name.clone(), ev.timestamp, SignalSource::Import);
                        hit.command_line = Some(cmd.clone());
                        out.push(hit);
                    }
                }
                Owner::Path(p, path_str) => {
                    if path_str.len() > 4 && contains_at_boundary(&cmd_lower, path_str) {
                        let mut hit =
                            UsageEvent::new(p.name.clone(), ev.timestamp, SignalSource::Import);
                        hit.command_line = Some(cmd.clone());
                        out.push(hit);
                    }
                }
            }
        }
        // 2) `python -m <模块>`：模块名经 top_level 映射归到包
        if let Some(module) = dash_m_module(cmd) {
            if let Some(pkg) = module_map.get(&module.to_ascii_lowercase()) {
                let mut hit = UsageEvent::new(pkg.clone(), ev.timestamp, SignalSource::Import);
                hit.command_line = Some(cmd.clone());
                out.push(hit);
            }
        }
    }
    out
}

/// 大小写不敏感的**边界**子串匹配：needle 在 haystack 中出现，且出现段的
/// 末尾要么到串尾、要么紧跟目录分隔符 `\`（正斜杠形态的命令行本就不含
/// 反斜杠 install_path，不会产生假边界）。
fn contains_at_boundary(haystack: &str, needle: &str) -> bool {
    let mut from = 0usize;
    while let Some(at) = haystack[from..].find(needle) {
        let end = from + at + needle.len();
        if end == haystack.len() || haystack.as_bytes()[end] == b'\\' {
            return true;
        }
        from += at + 1;
    }
    false
}

/// 按空白切分命令行，尊重双引号（路径常含空格：`"C:\Program Files\nodejs\node.exe"`）。
fn split_cmd_tokens(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for ch in cmd.chars() {
        match ch {
            '"' => in_quote = !in_quote,
            c if c.is_whitespace() && !in_quote => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// cargo 事件是否真的在调用该插件：直接执行插件 exe（`cargo-binstall.exe`），
/// 或经 cargo 分发（`cargo binstall` / `cargo install-update`）。仅凭共享的
/// `~/.cargo/bin` 目录命中不算——那会把 `cargo build` 记成所有插件都被用过。
/// `toks` 由调用方按事件预分词，避免每个 cargo 包重复切整条命令行。
fn cargo_event_matches(toks: &[String], p: &Package) -> bool {
    let Some(first) = toks.first() else {
        return false;
    };
    let exec = first.trim_start_matches(r"\??\").to_ascii_lowercase();
    let exec_base = crate::model::basename(&exec).to_ascii_lowercase();
    let exec_stem = exec_base.trim_end_matches(".exe");
    let is_plugin_exe = p
        .binaries
        .iter()
        .any(|b| b.to_ascii_lowercase().trim_end_matches(".exe") == exec_stem);
    if is_plugin_exe {
        return true;
    }
    if exec_base != "cargo" && exec_base != "cargo.exe" {
        return false;
    }
    let Some(sub) = toks
        .iter()
        .skip(1)
        .find(|t| !t.starts_with('-'))
        .map(|t| t.to_ascii_lowercase())
    else {
        return false;
    };
    let target = format!("cargo-{sub}");
    p.binaries
        .iter()
        .any(|b| b.to_ascii_lowercase().trim_end_matches(".exe") == target)
        || p.name.eq_ignore_ascii_case(&target)
}

/// 提取 `-m <模块>` 的模块名（只在 python 风格命令行里出现；取 -m 后首个 token）。
fn dash_m_module(cmd: &str) -> Option<String> {
    let mut words = cmd.split_whitespace();
    while let Some(w) = words.next() {
        if w == "-m" {
            let m = words.next()?;
            let top = m.split('.').next().unwrap_or(m);
            if top.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !top.is_empty() {
                return Some(top.to_string());
            }
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Manager;
    use chrono::TimeZone;

    #[test]
    fn shadow_path_appends_ipgsd_suffix() {
        // 影子 = 原路径 + ".IPGSD"（hooks status 与审计警告共用同一拼法）
        assert_eq!(
            shadow_path(Path::new(r"C:\d\imports\events.jsonl")),
            PathBuf::from(r"C:\d\imports\events.jsonl.IPGSD")
        );
    }

    #[test]
    fn import_log_warning_distinguishes_quarantine_from_fresh() {
        let dir = std::env::temp_dir().join(format!("oa_impw_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("events.jsonl");
        // 日志在 → 无警告（正常采集态）
        std::fs::write(&log, "{}\n").unwrap();
        assert!(import_log_warning(&log, true).is_none());
        // 日志缺失 + 未装钩子 → 无警告（没装钩子就没有 import 信号）
        assert!(import_log_warning(&log, false).is_none());
        // 日志缺失 + 钩子在装 + .IPGSD 影子 → 点名隔离成因（实机 2026-11-20 形态）
        std::fs::remove_file(&log).unwrap();
        std::fs::write(dir.join("events.jsonl.IPGSD"), "x").unwrap();
        let w = import_log_warning(&log, true).unwrap();
        assert!(w.contains("quarantined by security software"), "{w}");
        assert!(w.contains("self-recreates"), "{w}");
        // 日志缺失 + 钩子在装 + 无影子 → 尚无事件（新装钩子的正常早期态）
        std::fs::remove_file(dir.join("events.jsonl.IPGSD")).unwrap();
        let w = import_log_warning(&log, true).unwrap();
        assert!(w.contains("no import events recorded yet"), "{w}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_jsonl_roundtrip_and_window() {
        let dir = std::env::temp_dir().join(format!("oa_imp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("events.jsonl");
        std::fs::create_dir_all(&dir).unwrap();
        // 损坏行与缺字段行先落盘，再追加有效事件（fs::write 会截断，顺序不能反）
        std::fs::write(
            &p,
            "not json\n{\"kind\":\"py\"}\n{\"kind\":\"py\",\"module\":\"x\",\"ts\":\"bad\"}\n",
        )
        .unwrap();
        append_import_event(&p, "fitz", "py").unwrap();
        append_import_event(&p, "firecrawl-cli", "js").unwrap();
        append_import_event(&p, "mcp", "py").unwrap();
        let evs = read_import_events_since(&p, None).unwrap();
        assert_eq!(evs.len(), 3, "3 valid events survive corrupt lines");
        assert!(evs.iter().all(|e| e.source == SignalSource::Import));
        assert!(evs.iter().any(|e| e.binary == "fitz"));
        // 窗口过滤：早于窗口的行被剔除
        let since = Utc::now() - chrono::Duration::hours(1);
        assert_eq!(read_import_events_since(&p, Some(since)).unwrap().len(), 3);
        let old = Utc::now() + chrono::Duration::days(4000); // 未来窗口 → 全剔除
        assert!(read_import_events_since(&p, Some(old)).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_log_is_empty_not_error() {
        let p = std::env::temp_dir().join(format!("oa_imp_missing_{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert!(read_import_events_since(&p, None).unwrap().is_empty());
    }

    #[test]
    fn import_log_path_honors_env_override() {
        // 环境变量优先（与钩子写侧同一变量）；空白值视为未设置
        std::env::set_var("OA_IMPORT_LOG", r"C:\oa-test\events.jsonl");
        assert_eq!(
            default_import_log_path(),
            Some(PathBuf::from(r"C:\oa-test\events.jsonl"))
        );
        std::env::set_var("OA_IMPORT_LOG", "   ");
        assert_ne!(
            default_import_log_path(),
            Some(PathBuf::from("   ")),
            "空白值回退默认路径"
        );
        std::env::remove_var("OA_IMPORT_LOG");
    }

    #[test]
    fn module_map_shared_root_maps_each_dist_info_to_its_owner() {
        let dir = std::env::temp_dir().join(format!("oa_imp_shared_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let site = dir.join("site-packages");
        for (dist, pkg, module) in [
            ("alpha-1.0.dist-info", "Alpha", "alpha_mod"),
            ("beta-2.0.dist-info", "Beta", "beta_mod"),
        ] {
            let di = site.join(dist);
            std::fs::create_dir_all(&di).unwrap();
            std::fs::write(di.join("METADATA"), format!("Name: {pkg}\nVersion: 1.0\n")).unwrap();
            std::fs::write(di.join("top_level.txt"), format!("{module}\n")).unwrap();
        }
        let mut alpha = Package::new("Alpha", Manager::Pip);
        alpha.install_path = Some(site.clone());
        let mut beta = Package::new("Beta", Manager::Pip);
        beta.install_path = Some(site.clone());
        let map = module_to_package_map(&[alpha, beta]);
        // 旧实现按每个包扫整根、先写入者通吃，会把 beta_mod 也映射到 Alpha。
        assert_eq!(map.get("alpha_mod").map(String::as_str), Some("Alpha"));
        assert_eq!(map.get("beta_mod").map(String::as_str), Some("Beta"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn module_map_reads_top_level_txt() {
        let dir = std::env::temp_dir().join(format!("oa_imp_map_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let site = dir.join("site-packages");
        let di = site.join("pymupdf-1.24.0.dist-info");
        std::fs::create_dir_all(&di).unwrap();
        std::fs::write(di.join("top_level.txt"), "fitz\npymupdf\n").unwrap();
        let mut p = Package::new("PyMuPDF", Manager::Pip);
        p.install_path = Some(site.clone());
        let map = module_to_package_map(&[p]);
        // 契约：键为模块名小写（查询方 attribute_cmdline 负责 lowercase）
        assert_eq!(map.get("fitz").map(String::as_str), Some("PyMuPDF"));
        assert_eq!(map.get("pymupdf").map(String::as_str), Some("PyMuPDF"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn module_index_uses_record_origin_and_refuses_cross_env_guess() {
        let dir = std::env::temp_dir().join(format!("oa_midx_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let site = dir.join("site-packages");
        let di = site.join("pymupdf-1.24.0.dist-info");
        std::fs::create_dir_all(&di).unwrap();
        std::fs::write(di.join("METADATA"), "Name: PyMuPDF\nVersion: 1.24.0\n").unwrap();
        std::fs::write(
            di.join("RECORD"),
            "fitz/__init__.py,sha256=abc,10\nfitz/utils.py,sha256=def,20\n",
        )
        .unwrap();
        let mut p = Package::new("PyMuPDF", Manager::Pip);
        p.install_path = Some(site.clone());
        let idx = ModuleIndex::build(&[p]);

        // 精确 origin：即使模块名不是包名也能归对
        let origin = site.join("fitz").join("__init__.py");
        assert_eq!(
            idx.resolve("fitz", Some(&origin.to_string_lossy())),
            Some("PyMuPDF".into())
        );
        // 旧日志没有 origin：top_level.txt / RECORD 顶层名兜底
        assert_eq!(idx.resolve("fitz", None), Some("PyMuPDF".into()));
        // 明确在第三方目录却对不上：不按模块名跨环境猜（返回 None）
        let foreign = dir
            .join("other-env")
            .join("site-packages")
            .join("fitz")
            .join("__init__.py");
        assert_eq!(idx.resolve("fitz", Some(&foreign.to_string_lossy())), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn module_index_maps_node_modules_path_to_package() {
        let idx = ModuleIndex::build(&[{
            let mut p = Package::new("tokentracker-cli", Manager::Npm);
            p.install_path = Some(PathBuf::from(r"C:\npm\node_modules\tokentracker-cli"));
            p
        }]);
        // Node 钩子写 file:// URL；路径前缀归到包
        assert_eq!(
            idx.resolve(
                "tokentracker-cli",
                Some("file:///C:/npm/node_modules/tokentracker-cli/bin/tracker.js")
            ),
            Some("tokentracker-cli".into())
        );
        // 另一个 node_modules 下的同名目录不属于本包
        assert_eq!(
            idx.resolve(
                "other",
                Some("file:///D:/other/node_modules/other/index.js")
            ),
            None
        );
    }

    #[test]
    fn indexed_import_reader_drops_unmapped_and_stdlib() {
        let dir = std::env::temp_dir().join(format!("oa_idxread_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let site = dir.join("site-packages");
        let di = site.join("pymupdf-1.24.0.dist-info");
        std::fs::create_dir_all(&di).unwrap();
        std::fs::write(di.join("METADATA"), "Name: PyMuPDF\n").unwrap();
        std::fs::write(di.join("RECORD"), "fitz/__init__.py,,\n").unwrap();
        let mut p = Package::new("PyMuPDF", Manager::Pip);
        p.install_path = Some(site.clone());
        let idx = ModuleIndex::build(&[p]);

        let log = dir.join("events.jsonl");
        let origin = site.join("fitz").join("__init__.py");
        std::fs::write(
            &log,
            format!(
                "{{\"kind\":\"py\",\"module\":\"fitz\",\"origin\":\"{}\",\"ts\":\"2026-12-03T00:00:00Z\"}}\n\
                 {{\"kind\":\"py\",\"module\":\"datetime\",\"origin\":\"C:/Python313/Lib/datetime.py\",\"ts\":\"2026-12-03T00:00:01Z\"}}\n\
                 {{\"kind\":\"py\",\"module\":\"unknown\",\"origin\":\"C:/x/site-packages/unknown/__init__.py\",\"ts\":\"2026-12-03T00:00:02Z\"}}\n",
                origin.to_string_lossy().replace('\\', "\\\\")
            ),
        )
        .unwrap();
        let evs = read_import_events_since_indexed(&log, None, &idx).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].binary, "PyMuPDF");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cargo_shared_bin_dir_does_not_attribute_cargo_itself() {
        let now = Utc.with_ymd_and_hms(2026, 11, 23, 0, 0, 0).unwrap();
        let bin = PathBuf::from(r"C:\u\.cargo\bin");
        let mut binstall = Package::new("cargo-binstall", Manager::Cargo);
        binstall.install_path = Some(bin.clone());
        binstall.binaries = vec!["cargo-binstall".into()];
        let mut update = Package::new("cargo-update", Manager::Cargo);
        update.install_path = Some(bin);
        update.binaries = vec!["cargo-install-update".into()];
        let pkgs = vec![binstall, update];
        let map = HashMap::new();
        let mk = |cmd: &str| {
            let mut ev = UsageEvent::new("cargo.exe", now, SignalSource::Etw);
            ev.command_line = Some(cmd.to_string());
            ev
        };

        // rustup 的 cargo.exe 与插件共享 bin 目录：`cargo build` 不能把插件记成用过
        let build = attribute_cmdline(
            &[mk(r#""C:\u\.cargo\bin\cargo.exe" build --release"#)],
            &pkgs,
            &map,
        );
        assert!(build.is_empty(), "cargo build must not mark plugins used");

        // 直接执行插件 exe / cargo <sub> 分发 → 正确归因
        let direct = attribute_cmdline(
            &[mk(r#""C:\u\.cargo\bin\cargo-binstall.exe" --version"#)],
            &pkgs,
            &map,
        );
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].binary, "cargo-binstall");

        let sub = attribute_cmdline(
            &[mk(r#""C:\u\.cargo\bin\cargo.exe" binstall ripgrep"#)],
            &pkgs,
            &map,
        );
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].binary, "cargo-binstall");

        let update_sub = attribute_cmdline(&[mk("cargo install-update -a")], &pkgs, &map);
        assert_eq!(update_sub.len(), 1);
        assert_eq!(update_sub[0].binary, "cargo-update");
    }

    #[test]
    fn cmdline_attribution_by_path_and_dash_m() {
        let now = Utc.with_ymd_and_hms(2026, 11, 19, 0, 0, 0).unwrap();
        let mut tracker = Package::new("tokentracker-cli", Manager::Npm);
        tracker.install_path = Some(PathBuf::from(r"C:\npm\node_modules\tokentracker-cli"));
        let mut pymupdf = Package::new("PyMuPDF", Manager::Pip);
        pymupdf.install_path = Some(PathBuf::from(r"C:\py\Lib\site-packages"));
        let pkgs = vec![tracker, pymupdf];
        let mut map = HashMap::new();
        map.insert("fitz".to_string(), "PyMuPDF".to_string());

        let mk = |cmd: &str| {
            let mut ev = UsageEvent::new("node.exe", now, SignalSource::Etw);
            ev.command_line = Some(cmd.to_string());
            ev
        };
        let events = vec![
            mk(r#"node C:\npm\node_modules\tokentracker-cli\bin\tracker.js"#),
            {
                let mut e = UsageEvent::new("python.exe", now, SignalSource::Etw);
                e.command_line = Some("python -m fitz tools".into());
                e
            },
            mk(r#"pip uninstall -y numpy"#), // 管理动作：无路径 → 不归因
            mk(r#"rg pattern"#),             // 无命令行的事件不参与
            UsageEvent::new("rg", now, SignalSource::Etw),
        ];
        let hits = attribute_cmdline(&events, &pkgs, &map);
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().any(|e| e.binary == "tokentracker-cli"));
        assert!(hits.iter().any(|e| e.binary == "PyMuPDF"));
    }

    #[test]
    fn cmdline_attribution_requires_path_boundary() {
        // 前缀相邻包：`node_modules\lodash` 不得吃掉 `node_modules\lodash-cli` 的执行
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        let mut lo = Package::new("lodash", Manager::Npm);
        lo.install_path = Some(PathBuf::from(r"C:\npm\node_modules\lodash"));
        let mut lo_cli = Package::new("lodash-cli", Manager::Npm);
        lo_cli.install_path = Some(PathBuf::from(r"C:\npm\node_modules\lodash-cli"));
        let mut ev = UsageEvent::new("node.exe", now, SignalSource::Etw);
        ev.command_line = Some(r"node C:\npm\node_modules\lodash-cli\bin\cli.js".into());
        let hits = attribute_cmdline(&[ev], &[lo.clone(), lo_cli.clone()], &HashMap::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].binary, "lodash-cli");
        // 精确路径（边界在串尾）仍命中
        let mut ev = UsageEvent::new("node.exe", now, SignalSource::Etw);
        ev.command_line = Some(r"node C:\npm\node_modules\lodash".into());
        let hits = attribute_cmdline(&[ev], &[lo, lo_cli], &HashMap::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].binary, "lodash");
    }

    #[test]
    fn pip_shared_site_packages_root_is_not_attribution_path() {
        // pip 的 install_path 是共享 site-packages 根：含该路径的命令行
        // 不得归因到任何 pip 包（否则一条命令行打中同解释器的全部 pip 包）
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        let site = PathBuf::from(r"C:\py\Lib\site-packages");
        let mut a = Package::new("pkg-a", Manager::Pip);
        a.install_path = Some(site.clone());
        let mut b = Package::new("pkg-b", Manager::Pip);
        b.install_path = Some(site);
        // npm 包不受影响：其 install_path 包级唯一，边界命中照常归因
        let mut n = Package::new("tool", Manager::Npm);
        n.install_path = Some(PathBuf::from(r"C:\npm\node_modules\tool"));
        let mut ev = UsageEvent::new("python.exe", now, SignalSource::Etw);
        ev.command_line = Some(
            r"python C:\py\Lib\site-packages\pkg-a\__main__.py C:\npm\node_modules\tool\x.js"
                .into(),
        );
        let hits = attribute_cmdline(&[ev], &[a, b, n], &HashMap::new());
        assert_eq!(hits.len(), 1, "只归因 npm 包");
        assert_eq!(hits[0].binary, "tool");
    }

    #[test]
    fn dash_m_extracts_top_level_module() {
        assert_eq!(
            dash_m_module("python -m http.server 8000"),
            Some("http".into())
        );
        assert_eq!(dash_m_module("py -3.13 -m fitz"), Some("fitz".into()));
        assert_eq!(dash_m_module("node index.js"), None);
        assert_eq!(dash_m_module("python -m"), None);
    }
}
