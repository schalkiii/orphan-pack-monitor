# 包使用审计改造规划：从“多路信号投票”到“身份 + 观测 + 使用图”

- 日期：2026-12-03
- 基于：v0.3.0 加当前工作区未提交的 2026-11-24 优化（23 个文件，+2426 / -444）
- 目标：让每一条结论都能回答三个问题——谁用的、什么时候用的、如果删掉会影响谁
- 实施状态（2026-12-03 第三轮更新）：阶段 0/1 完成；阶段 2 角色分类 + ETW v2
  字段（pid/ppid/image/parent_image/session_id/user_sid）完成，4688 身份已补齐，
  End/duration 未做；阶段 3 全量包/依赖图/CLI 查询完成，PATH shadowed 做展示层标记，完整
  身份表未做；阶段 4 性能/存储/JSON schema v2 完成；阶段 6 v2 事件落库 +
  GUI 四档视图筛选完成，真实采样与实机截图已验证。记录见
  `doc/IMPLEMENTATION-2026-12-03-usage-graph.md`。

## 0. 一句话结论

现在的实现不是“信号不够多”，而是信号没有被组织成可核对的事实。

真正缺的是四样东西：

1. **身份**：包、安装目录、可执行文件、命令名、模块名、Python 环境之间没有稳定的对应关系，全靠包名和命令名做字符串匹配。
2. **观测覆盖**：采集器什么时候在看、看了多久，没有记录；于是“没看见”被当成了“没发生”。
3. **依赖关系**：依赖被当成包的一个布尔属性，直接从审计里隐藏；跨环境的依赖还被合并成一个集合。
4. **角色**：谁在调用——人、服务、代理、构建脚本、安装器、扫描器、审计工具自己——没有区分，只能靠“父进程是不是 shell”和一个补丁式的探测爆发折扣来猜。

继续往这个结构里加信号，只会让结果更难解释。正确的方向是换一层组织方式：

> **先把身份对齐，再记录谁在看、看了多久，最后用使用图解释为什么还在。**

![改造前后：从多路信号投票到身份、观测与使用图](usage-graph-plan.png)

## 1. 实测：现在的输出有多不可信

以下数字来自 2026-12-03 本机的一次真实审计（`cargo run -p orphan-audit -- audit --since 30d`）和审计后的数据库查询。

| 指标 | 实测值 | 含义 |
|---|---:|---|
| 一次审计耗时 | **147–159 秒**（两次实测） | npm 采集 20–43s，判定 53–55s，写库 30–36s，环境检测 17.5s |
| 数据库大小 | **106 MB** | 约 39 万条事件 |
| Python 发行包 | **332 个** | 系统 Python 3.13 一个环境 |
| 其中纯库（无命令行入口） | **260 个** | 完全不在审计清单里 |
| 实际进入判定的包 | **34 个** | 90 个采集结果里，56 个被当作依赖隐藏 |
| ETW 事件 | **94,110 条** | 其中只有 331 条（0.35%）能按包名/命令名命中 |
| import 事件 | **290,381 条** | 只有 4,996 条（1.7%）能按包名/命令名命中；按系统 Python 的发行包映射估算，正确归属后 19,566 条（6.7%） |
| 有 import 证据的发行包 | **128 个**（按系统解释器映射估算） | 当前报表里能看到 import 证据的 pip 包只有 4 个 |
| ETW 最近 30 天覆盖 | **1.55 天（5.2%）** | 采集端从 11-26 13:11 起停止，之后 7 天没有执行记录 |
| 当前 `unused`（可删候选） | **6 个** | 全部是在 5.2% 覆盖下得出的 |

### 1.1 覆盖率 5.2%，却给出 6 个“可删”

采集日志显示，最近 30 天里 ETW 只在这些时间段运行过：

```
11-23 14:46 – 11-26 13:11 之间若干段，合计 1.55 天
之后没有任何 heartbeat
```

也就是说，30 天里有 28.5 天没有执行观测。但审计仍然把 6 个包判成 `unused`，并生成清理候选。它们可能是真的没用，但当前数据没有资格下这个结论。

这类错误不是“偶尔不准”，而是**把观测者的缺席当成了被观测者的沉默**。

### 1.2 import 证据 98% 被丢掉

Python 钩子记录了 29 万条 import，其中绝大多数是标准库（`datetime`、`typing`、`pathlib` 等）。按系统解释器的发行包映射估算，真正属于已安装发行包的只有约 2 万条，覆盖 128 个发行包。

但当前消费端只做了两件事：

- 把原始 import 事件直接以“模块名”塞进事件流；
- 只对带命令行的 ETW 事件做 `python -m 模块` 映射。

结果：

- `fitz` 不会归到 `PyMuPDF`；
- `cv2` 不会归到 `opencv-python`；
- `PIL` 不会归到 `pillow`；
- `sklearn` 不会归到 `scikit-learn`；
- 只有模块名恰好等于包名的（`flake8`、`pytest`）能碰巧命中。

`module_to_package_map` 已经写好了，但它只被 `attribute_cmdline` 使用，原始 import 事件从未过这张表。这是当前实现里性价比最高的一个 bug。

### 1.3 332 个包，只审计 34 个

`mark_pip_dependencies` 做了两件事：

1. 只保留有 `console_scripts` 的包（纯库直接丢弃）；
2. 把“被任何已安装包 require”的包标成 `is_dependency`，随后在 `evaluate_all` 里整个过滤掉。

本机结果：

- 332 个发行包 → 79 个有命令行入口 → 56 个被标成依赖 → 34 个进入判定。
- `torch`、`transformers`、`numpy`、`pymupdf`、`fastapi`、`httpx`、`pytest` 等全部被隐藏。
- 依赖标记是**全局按包名**的：系统环境和 Doubao 沙箱环境里的同名包会互相影响。

这解释了一个核心感受：工具看到的不是“我的环境”，而是“我的环境里带命令行的那一小块”。

### 1.4 99.6% 的采集是噪音

当前管线是“全量收集 → 按名字过滤”：

- ETW 采集所有进程启动，不管它是不是包；
- import 钩子记录所有顶层模块，包括标准库；
- 所有事件写进 SQLite，再在判定时对每个包扫一遍全部事件。

`evaluate_all` 对 34 个包 × 39 万条事件做 `owns_binary`，并且把命中的事件整段 `clone()` 出来。这就是判定 53–55 秒的直接原因，也是数据库 106 MB 的直接原因。

按当前的命中率，真正与包有关的事件不超过 5,000 条。也就是说，**99% 的存储和计算都在处理与结论无关的东西**。

### 1.5 审计工具在测自己

数据库里 `astral-sh.uv` 被判成 `active`，证据是：

```
executed 102x via orphan-audit-fixed.exe
```

这 102 次是测试/部署目录里的 `orphan-audit-fixed.exe` 在跑冒烟测试，不是用户在用 `uv`。同一份数据里还能看到审计工具自己每次启动 6 个 Python 解释器做清单采集（`-c "import importlib.metadata..."`），这些进程也全部进了 ETW 日志。

工具把自己算成了用户。这是“角色”缺失最直观的例子。

## 2. 为什么会这样：五个结构性问题

### 2.1 身份靠名字

`Package::owns_binary` 做的是：

```rust
basename(命令名).to_lowercase() == basename(bin).to_lowercase()
    || basename(包名).to_lowercase() == basename(命令名).to_lowercase()
```

这意味着：

- 两个包提供同名命令时，两个都会被记一次使用；
- 同一个包装在两个环境里时，两个实例都会被记一次使用；
- `rg.exe` 到底是 `cargo` 的 `ripgrep`，还是某个 npm 包带的副本，无法区分；
- `node.exe` 跑了哪个包的脚本，只能靠命令行里是否出现安装路径来猜。

Windows 本来给了更硬的标识：进程的完整镜像路径、文件的真实路径、模块的加载路径。当前采集端把路径丢掉了，只留 basename，于是只能回到名字匹配。

### 2.2 沉默当成没用

判定规则是“所有信号全静默 → unused”。但“静默”有两种完全不同的原因：

- 观测者在，确实没发生；
- 观测者不在，什么都没看见。

当前只有一个特例处理第二种情况：`usage_unverifiable` 只对 pip 库生效，判据是“import 钩子没有覆盖整个窗口”。ETW 停了 7 天、history 只覆盖部分 shell、atime 只有一次扫描，这些都没有进入判定。

### 2.3 依赖当成属性

`is_dependency: bool` 把“关系”压成了“属性”：

- 一个包被某个包 require，不代表用户不会直接 import 它；
- 依赖的依赖、跨环境的依赖、可选依赖、额外依赖，全被合并成一个集合；
- 依赖包被隐藏后，用户看不到“为什么它在这”“删了会影响谁”。

依赖应该是一张有方向的边，而不是一个让包消失的开关。

### 2.4 全量收集后过滤

采集端不知道包清单，所以全收；判定端知道包清单，但用最贵的方式过滤。正确的顺序反过来：**在写入之前解析身份，只保留能落到包上的观测，以及解释这些观测所必需的祖先进程。**

### 2.5 折扣规则补洞

`discount_probe_bursts` 和 `discount_swept_atimes` 都是对归因缺陷的补偿：

- 因为分不清“代理批量冒烟”和“用户真的在用”，所以按“同一非交互父进程、一分钟内 ≥5 个不同命令”整簇剔除；
- 因为分不清“安全软件扫盘”和“真实访问”，所以按“同一天 ≥5 个命令的 atime”剔除。

这些规则在实机上确实救过误判，但它们是在用统计特征猜角色。一旦有了进程树、会话、完整路径和角色分类，这些规则大部分可以删掉。

## 3. 目标模型

### 3.1 两张身份表

**包实例表**：一个包的一次安装。

```
PackageId = (manager, install_root, name)
```

例如：

```
pip  C:\Users\...\Python313\Lib\site-packages  numpy
pip  C:\Users\...\sandbox_runtime\...\site-packages  numpy
npm  C:\Users\...\Roaming\npm  pnpm
npm  C:\Users\...\Roaming\QClaw\npm-global  pnpm
```

同名不同环境是两条记录，不再互相污染。

**产物表**：包实际提供的文件、命令、模块。

```
Artifact {
  path,          // 真实路径，解析软链/ junction
  kind,          // exe / shim / script / module / package_dir
  package_id,
  env_id,
  on_path_rank,  // 在 PATH 里的优先级，0 最高；None = 不在 PATH
}
```

由产物表派生三张索引：

- `path -> package`：最长前缀匹配，用于 ETW 的镜像路径、atime、npm bin 脚本；
- `command -> [artifact]`：按 PATH 顺序排序，用于 history 里的命令名；
- `(env, module) -> package`：用于 import 钩子。

这张表建成后，`owns_binary` 这种全局名字匹配就可以退场。

### 3.2 四类观测

把现在的 8 个 `SignalSource` 收敛成四类**事实**，来源只作为字段：

| 观测类型 | 说明 | 能证明什么 | 不能证明什么 |
|---|---|---|---|
| `CommandTyped` | shell 历史里用户敲的命令 | 用户曾经想用 | 精确时间、是否真的执行成功 |
| `ProcessStart` | ETW 进程启动（完整路径、父子、会话） | 某个时刻确实执行了 | 是不是用户本人、是不是试跑 |
| `ModuleLoad` | Python/Node 钩子记录的模块加载（含加载路径） | 某个进程确实加载了这个库 | 加载者是不是用户、是不是一次性脚本 |
| `Reference` | shell 配置、依赖边、服务定义、项目 import | 它被某个东西保留着 | 最近有没有运行 |

`atime`、BAM 这类文件访问时间单独归为 `FileTouch`，只作旁证：

- 可以支持“最近可能用过”；
- 绝不能单独证明“没用”；
- 也不能单独把包抬成 `active`。

这条规则直接推翻当前“atime 命中就算近期执行”的做法，也会让 `discount_swept_atimes` 失去存在必要。

### 3.3 一个覆盖账本

每个采集器都要记录自己的观测区间：

```
Coverage {
  source,        // etw / import / history / atime / config
  channel,       // command / module / reference
  from, to,
  gaps,          // 中间断开的区间
  quality,       // continuous / sparse / point_only
  detail,        // 例如 "capture.log 14 段会话"
}
```

判定时先看覆盖，再看事件：

- `ProcessStart` 连续覆盖 ≥ 80% 窗口，且没有超过 3 天的空洞 → 可以支持“窗口内没执行”；
- `ModuleLoad` 钩子覆盖 ≥ 80% 窗口 → 可以支持“窗口内没加载”；
- `history` 是稀疏的：能证明“敲过”，不能证明“没敲过”；
- `atime` 是 `point_only`：永远不能支持“没用”。

覆盖不足时，状态是 `Unknown`，不是 `Unused`。

### 3.4 一张使用图

节点是包实例，边有三种：

```
depends_on:      A 需要 B（同一环境）
provides:        包 -> 命令 / 模块 / 文件
shadows:         同一条命令的多个提供者，按 PATH 排序
```

根是“最近真实发生过的意图”：

- 用户在某个 shell 里敲的命令；
- 某个服务/守护进程拉起的子进程；
- 某个代理会话（Trae、Doubao、Codex 等）拉起的命令；
- 某个构建脚本（cargo、npm run、make）拉起的命令；
- 某个进程加载的模块；
- 某个 shell 配置/服务定义/项目 import 的引用。

从根出发，沿 `provides` 和 `depends_on` 走：

- 走得到的包 → `active` / `occasional` / `via_dependency`；
- 走不到、但所有相关通道都覆盖了 → `dormant` / `never`；
- 走不到、通道没覆盖 → `unknown`；
- 装了但命令被别的包挡住 → `unreachable`（这是“装了但用不到”，和“没用”不同）。

这套思路和 Knip 的“从入口文件出发，走不到的依赖就是没用”是同构的，只是我们的入口不是源码文件，而是最近发生过的真实动作。

### 3.5 两个结论分开

现在的五档把“用没用”和“能不能删”混在一条轴上。建议拆成两个字段：

```
UsageState:
  active          窗口内有直接使用，频率足够
  occasional      窗口内有直接使用，但很少
  dormant         窗口内无直接使用，历史/旧观测有；覆盖充分
  never           覆盖充分，从未见使用
  via_dependency  自己没有直接使用，但被一个在用的包依赖
  unknown         覆盖不足，无法判断
  unreachable     装了但当前 PATH 被挡住 / 启动器损坏

RemovalAssessment:
  eligible        bool
  blockers        [CoverageGap, RequiredBy(active), NewlyInstalled,
                   ReferencedByConfig, SharedArtifact]
  impact          { removes: [...], breaks: [...] }
```

旧的 `Verdict` 五档可以作为兼容视图保留一个版本：

- `active` ← `active`
- `indirect` ← 任何一种非人类角色的直接使用（服务/代理/构建），证据里写清楚是谁
- `rare` ← `occasional` / `dormant`
- `integration` ← `Reference` 命中
- `unused` ← `never` / `unreachable`，且 `RemovalAssessment.eligible = true`

但界面和 JSON 应该逐步以新字段为主，不再让 `unused` 一个词承担“真的没用”“没看见”“依赖被隐藏”三种含义。

### 3.6 判定流程

```
for package in inventory:
    obs = observations(package.id)
    cov = coverage.for(package.channels)

    if package.shadowed and obs.module.is_empty():
        state = unreachable
    elif obs.direct_recent:
        state = active or occasional       # 按频率/角色
    elif obs.direct_old:
        state = dormant
    elif any(dependent in active_set):
        state = via_dependency
    elif cov.sufficient_for_all_channels:
        state = never
    else:
        state = unknown

    removal.eligible = state in {dormant, never}
        and cov.sufficient_for_all_channels
        and not required_by_active
        and not newly_installed
        and not referenced_by_config
```

关键点：**“没看见”永远走不到 `never`**。

### 3.7 三个真实包的故事

**`astral-sh.uv`（现在误判 active）**

- 现在：`executed 102x via orphan-audit-fixed.exe` → active。
- 改造后：这 102 条的会话根是 `orphan-audit-fixed.exe`，角色 `self`，全部剔除。真实的 `uv` 使用记录是 0 条；执行通道覆盖 5.2% → `unknown`，不能删。
- 用户看到的解释：`只在审计工具自测中出现过 102 次，已排除；最近 30 天执行记录只覆盖 1.55 天，无法判断你是否用过。`

**`torch`（现在完全看不见）**

- 现在：被 5 个包 require → `is_dependency` → 从审计里消失。
- 改造后：作为 332 个包之一出现在清单里；显示 `被 easyocr、paddleocr 等依赖`；如果近 9 天有 import 记录，显示加载次数和加载者；没有直接证据则显示 `via_dependency` 或 `unknown`。
- 用户看到的解释：`没有被你直接 import；被 3 个包依赖，其中 2 个近 30 天有使用；不能单独删除。`

**`pnpm`（现在判 active，但证据混在一起）**

- 现在：typed 35 次 + ETW 36 次 + atime 命中 → active。
- 改造后：`你在 pwsh 里敲过 36 次，最近 12-01 18:32；执行记录覆盖 5.2%，但历史能证明你确实在用` → active。两个 prefix 的 `pnpm` 只有 PATH 上第一个算直接使用，另一个标 `shadowed`。
- 用户看到的解释：`你在这个终端里用过 36 次；另一个 npm prefix 里也装了一个，但被当前 PATH 挡住。`

## 4. 分阶段实施

每个阶段都可以独立提交、独立验收，不需要一次性重写。

### 阶段 0：覆盖账本，把“看不见”和“没用”分开

**工作量**：2–3 天
**收益**：立刻消除最危险的误判；界面开始说真话。

改哪些文件：

- 新增 `crates/core/src/coverage.rs`
- `crates/core/src/etw.rs`：解析 `capture.log` 的会话启停与 heartbeat，输出覆盖区间
- `crates/core/src/imports.rs`：从钩子文件/`.pth` 安装时间推导 import 覆盖
- `crates/core/src/signals.rs`：history 覆盖（首尾条目 + `sparse`）、atime 状态
- `crates/core/src/model.rs`：`Coverage`、`Channel`、`VerdictResult.coverage`、`RemovalAssessment`
- `crates/core/src/verdict.rs`：接收覆盖账本；覆盖不足 → `Unknown`
- `crates/core/src/actions.rs`：候选判断改用 `removal.eligible`
- `crates/gui/src/view.rs`：顶部覆盖条、“无法判断”分组

关键实现：

1. `etw::capture_coverage(window)` 读 `capture.log`：
   - `capture session started` / `capture session stopped` 配对；
   - heartbeat 间隔 > 3 分钟视为空洞；
   - 没有 stop 的最后一段，以最后一个 heartbeat 为终点。
2. `imports::hook_coverage()`：
   - 钩子文件 mtime、每个 `.pth` 的 mtime；
   - 每个解释器一个区间；
   - Node 的 `NODE_OPTIONS` 只对安装后启动的进程生效，标 `partial`。
3. `CoverageLedger::sufficient(channel, window)`：
   - 连续覆盖 ≥ 80%；
   - 最大空洞 ≤ 3 天；
   - `history` 和 `atime` 永不满足“证明缺席”。

验收：

- 本机 30 天窗口：6 个候选全部变成 `unknown`，原因写明“执行记录只覆盖 1.55 天”。
- 用固定窗口 `2026-11-23 14:46 – 2026-11-26 13:11` 回放（这段有连续覆盖）：候选可以正常判定，说明账本不是“一律 unknown”，而是按窗口判断。
- 新增测试：
  - 覆盖 10% → `Unknown`；
  - 覆盖 95% → `Never`；
  - 新装观察期仍然阻止候选；
  - history 存在但稀疏 → 不能证明 `Never`。

风险：

- `unknown` 会变多，用户可能觉得“什么都没告诉我”。界面必须同时给出“最近一次见到是什么时候”“还差多少覆盖才能判断”，并把“要看多久”说清楚。

### 阶段 1：import 归属，先把 Python 世界接上

**工作量**：3–4 天
**收益**：让 128 个有真实 import 的发行包进入视野；事件量降到 1/10。

改哪些文件：

- `crates/core/assets/oa_import_hook.py`（或 `hooks.rs` 里的内嵌字符串）：
  - 记录 `origin`（`spec.origin` 或 `module.__file__`）；
  - 记录 `interp`（`sys.executable`）、`prefix`（`sys.prefix`）；
  - 跳过 `sys.stdlib_module_names`、builtin/frozen、`origin is None`；
  - 写 `imports/events-YYYY-MM-DD.jsonl`，按天分文件，避免 rename 轮转竞态；
  - 只记非标准库且落在 site-packages/venv 内的模块。
- `crates/core/assets/oa_node_hook.cjs`：
  - 记录 `resolved` 绝对路径、`argv1`；
  - 跳过 `node:` 内置模块和不在 `node_modules` 下的路径。
- `crates/core/src/imports.rs`：
  - 新 `ModuleIndex`：`(env, module) -> PackageId`，优先用 `origin` 路径 + dist 的 `RECORD` 文件归属，回退 `packages_distributions()` / `top_level.txt`；
  - `read_import_events_since` 返回带 `origin`、`interp` 的结构；
  - 原始 import 事件先过 `ModuleIndex`，再变成包级观测；
  - 未命中任何包的模块直接丢弃（保留计数用于诊断）。
- `crates/core/src/inventory.rs`：
  - pip 采集不再只取 `console_scripts`；返回全部 dist；
  - 每个 dist 带上 `requires`、`files`（或 top-level 目录）、`env_id`；
  - `is_dependency` 暂时保留，但不再过滤；先做到“可见”。
- `crates/core/src/lib.rs`：
  - 把 `module_map` 接到 raw import 事件上；
  - 移除“import 只用于 pip 库”的特殊分支。

验收：

- 用现有 29 万条日志回放：
  - 相关 import 事件 ≤ 25,000；
  - `fitz` → `PyMuPDF`、`cv2` → 对应 OpenCV 发行包、`PIL` → `pillow`、`sklearn` → `scikit-learn` 全部正确；
  - 128 个有 import 证据的发行包可见。
- 钩子开销：Python 启动增加 < 10ms；日志 < 5MB/30 天。
- 未命中模块不再写库。

风险：

- `cv2` 可能同时被 `opencv-python`、`opencv-contrib-python`、`opencv-python-headless` 声明；必须用 `origin` 路径 + RECORD 归属来消歧，不能只靠 `packages_distributions()`。
- Python < 3.10 没有 `sys.stdlib_module_names`，需要回退到 `sys.builtin_module_names` + 路径判断。

### 阶段 2：进程身份和角色，别再猜“谁跑的”

**工作量**：4–6 天
**收益**：自测、代理冒烟、服务调用、构建调用各归其位；删掉两个折扣规则。

改哪些文件：

- `etw-capture/src/main.rs`：
  - 事件 schema v2：`pid`、`ppid`、`image`（完整路径）、`parent_image`、`session`、`user`、`cmd`、`start`、`end`、`duration`；
  - `ImageFileName` 归一化：`\Device\HarddiskVolumeN\...` → 盘符；`\SystemRoot\` → `%SystemRoot%`；`\??\` 前缀剥离；
  - 记录 opcode 2（End）或内存配对，给每个进程一个持续时间；
  - 保留 v1 读取兼容。
- `crates/core/src/etw.rs`：
  - 读 v2，建 `ProcessNode` 树；
  - `pid -> image` 缓存 + rundown（DCStart）补全采集开始前已存在的父进程；
  - 归一化路径，按 `path -> package` 解析。
- 新增 `crates/core/src/actors.rs`：
  - `Actor::{User, Agent, Service, Build, Installer, Scanner, Self, Unknown}`；
  - 规则：根祖先镜像 + 命令行 + 会话 + 是否交互 shell；
  - 默认名单：`orphan-audit*`、`etw-capture*` 为 `Self`；`Doubao`、`Trae`、`Codex`、`WorkBuddy` 等为 `Agent`；`MsMpEng`、`360*`、`QQPCMgr` 等为 `Scanner`；`pip`、`npm`、`winget`、`uv` 的安装动作为 `Installer`；`cargo`、`rustc`、`node-gyp`、`msbuild` 为 `Build`；长生命周期服务（如 `MoviePilot`）为 `Service`。
  - 名单可配置，未知默认 `Unknown`，不参与“用户使用”计数。
- `crates/core/src/signals.rs`：
  - 删除 `discount_probe_bursts`、`discount_swept_atimes`；
  - 试跑判定：同一会话内多个短命进程 + `--help/--version/-h/-V` + 角色为 `Agent` → `trial` 标记，不算直接使用；
  - atime 只保留 `FileTouch` 旁证。
- `crates/core/src/verdict.rs`：
  - `Indirect` 拆成“服务/代理/构建”三种证据描述；
  - `self` 角色的事件永不计数。
- `crates/core/src/actions.rs`：
  - 候选排除 `self`、`installer`、`scanner` 执行的包。

验收：

- `astral-sh.uv` 不再因 `orphan-audit-fixed.exe` 判 active。
- `MoviePilot` 拉起的子进程归 `Service`；`Trae/Doubao` 归 `Agent`；`cargo/rustc` 归 `Build`；`MsMpEng` 归 `Scanner`。
- 构造测试：6 秒内 9 个 `--help` → 一个 `trial` 会话，0 个 active。
- 旧 v1 日志（没有 pid/path）仍能解析；路径解析失败时退回名字匹配，并标记 `inferred`。

风险：

- 父进程 PID 会被复用；用 `pid + start_time` 做键，查不到父进程时标 `parent_guess`，不要硬猜。
- 角色名单不可避免是启发式；把规则和命中理由写进证据链，允许用户反驳。

### 阶段 3：身份表 + 依赖图 + 全量包

**工作量**：5–8 天
**收益**：从“34 个 CLI 包”变成“你的真实环境”；依赖关系可见；清理有影响分析。

改哪些文件：

- 新增 `crates/core/src/identity.rs`：
  - `PackageId`、`Artifact`、`CommandBinding`、`ModuleBinding`、`IdentityIndex`；
  - `path_to_package` 最长前缀 + 真实路径解析；
  - `command_to_package` 按 PATH 顺序；
  - `module_to_package` 按环境。
- 新增 `crates/core/src/graph.rs`：
  - `DependencyEdge { from, to, kind, source }`；
  - `reachable(roots) -> HashMap<PackageId, Reach>`；
  - `impact(package) -> { removes, breaks }`。
- `crates/core/src/inventory.rs`：
  - 返回 `Inventory { instances, artifacts, environments, edges }`；
  - pip：解析 `Requires-Dist`（用 `pep508_rs` 或等价的小解析器，评估 environment marker）；
  - npm：读每个全局包的 `package.json` 的 `dependencies` / `optionalDependencies` / `peerDependencies`，在同一个 prefix 的 `node_modules` 里解析实际目录；
  - uv/pipx：每个工具 venv 单独成环境，解析其 `site-packages` 的 requires；
  - cargo/winget：根节点，无依赖边。
- `crates/core/src/verdict.rs`：
  - 改成 `assess(inventory, observations, coverage, graph)`；
  - 依赖传播：`via_dependency`；
  - 清理资格和影响分析。
- `crates/core/src/actions.rs`：
  - `clean` 按“根包 + 独占依赖”分组；
  - 不再为依赖包单独生成卸载命令；
  - 生成脚本里附“删了会影响谁”。
- `crates/core/src/store.rs`：
  - 新表：`package_instances`、`artifacts`、`command_bindings`、`module_bindings`、`dependencies`、`observations`、`coverage`、`daily_usage`；
  - `PRAGMA user_version = 4`；
  - 旧 `usage_events` 保留只读一个版本，之后删除。
- `crates/cli/src/main.rs`：
  - `why <包名>`：打印使用故事、依赖路径、覆盖情况；
  - `deps <包名>`：打印它依赖谁、谁依赖它；
  - `coverage`：打印各采集器的覆盖区间。

验收：

- 本机清单从 90 个变成 332+ 个（Python）+ npm/cargo/winget；原来的 56 个“隐藏依赖”全部可见，标注“被 X 依赖”。
- `torch`、`numpy`、`pymupdf` 不再消失；有 import 证据的显示直接使用，没有的显示 `via_dependency` 或 `unknown`。
- 同名多环境：PATH 赢家算直接使用，另一个标 `shadowed`；`pip uninstall` 命令带完整环境路径。
- 构造测试：A→B→C，使用 A → B/C `via_dependency`；A 不再使用 → 三者作为一组进入候选，单独删 B 被阻止。
- 清理脚本只包含根包；影响列表非空时必须显示。

风险：

- 332 个包会让界面信息过载。默认折叠依赖包，提供“只看根包 / 只看可删 / 只看未知”的过滤。
- 依赖元数据可能缺失（pip 的 extras、marker、npm 的 peer）；缺失时保守处理：不传播“可删”，只显示“关系未知”。

### 阶段 4：存储、性能和界面

**工作量**：4–6 天
**收益**：审计从约 150 秒降到 5 秒以内；数据库从 106MB 降到 30MB 以内；界面能讲清“为什么”。

改哪些文件：

- `crates/core/src/store.rs`：
  - 写入前解析身份，只存与包相关的观测 + 必要的祖先/会话；
  - `INSERT OR IGNORE` 去重，键 `(kind, at, package_id, pid)`；
  - 原始观测保留 90 天，日聚合永久保留；
  - 不再存完整命令行；只存解析后的 `artifact`、`module`、`actor`、`session`，以及脱敏后的 `argv0`。
- `crates/core/src/verdict.rs`：
  - `evaluate_all` 改成按 `PackageId` 建索引，O(包 + 观测)，不再为每个包扫全部事件、不再 `clone`。
- `crates/core/src/inventory.rs`：
  - 环境检测（`py -0p` + 安装根目录扫描）结果缓存到配置，默认 24 小时刷新一次；本机这一项占 17.5 秒。
- `crates/gui/src/view.rs` / `main.rs`：
  - 表格列：包名 / 使用状态 / 最近直接使用 / 谁在用 / 依赖 / 大小 / 环境；
  - 右栏三块：使用故事（时间线）、为什么还在（依赖路径）、观测覆盖（哪些通道、覆盖多少）；
  - 顶部覆盖条：`执行 11-23–11-26（5%）`、`导入 11-24 起（30%）`、`历史 2024-02 起（稀疏）`；
  - 清理页：按根包分组，显示“删除 A 会一并移除 B/C；D 仍被 E 使用”；
  - `unknown` 单独一组，不进入“可删”。
- `crates/cli/src/main.rs`：
  - 文本输出按状态分组；
  - JSON schema v2：`usage`、`coverage`、`removal`；旧字段保留一个版本。

验收：

- 本机审计 < 5 秒；数据库 < 30MB；内存 < 200MB。
- 每个 `unused` 都能在界面上看到覆盖说明；没有覆盖说明的 `unused` 视为 bug。
- JSON schema 有快照测试；旧消费者至少还能读到 `verdict`、`package`、`evidence`。

风险：

- 迁移期间新旧表并存，代码路径要防止双写/双读不一致；先只写新表，旧表只读。

### 阶段 5（可选）：补盲，不改变主路径
- **Sysmon**：如果机器已经装了 Sysmon，读 `Microsoft-Windows-Sysmon/Operational` 的 Event ID 1。它比 ETW 多 `ParentImage`、`ParentCommandLine`、`User`、`IntegrityLevel`、`ProcessGuid`，可以作为更富的进程来源。不作为依赖，没装就退回 ETW。
- **BAM/DAM**：`HKLM\SYSTEM\CurrentControlSet\Services\bam\State\UserSettings\<SID>`，值是完整路径 + 最后执行时间。两个硬限制：
  - 只保留约 7 天；
  - 通过命令行启动的控制台程序通常不记录。
  所以只适合给 GUI 应用（winget 安装的桌面程序）做“最近执行”旁证，不能当 CLI 的主证据。
- **Prefetch**：能给出运行次数和最近 8 次时间，但在 SSD/新系统上是否生成取决于配置，且不区分包；只作可选旁证。
- **项目静态 import 扫描**：对用户指定的项目根目录做 `import x` / `require('x')` 扫描，产出 `Reference` 观测。它证明“项目需要这个包”，不证明“最近运行过”。适合回答“torch 为什么在这”，不适合单独判 `unused`。
- **4688**：本机实测 94,110 条 ETW 事件全部带命令行，非解释器进程（如 msedge、powershell）也不例外，说明 legacy 事件在这台机器上已经带命令行；4688 的增量价值需要用“去重后的覆盖率”证明，不能默认它是主路径。建议降级为 fallback：只有解释器进程的命令行缺失率超过 5% 时才启用，不再常驻轮询注册表。

### 阶段 6（2026-12-03 第二轮，已完成）：把 v2 身份真正用起来

**目标**：v2 事件不只在内存里存在；审计落库后重新打开、离线报告和 GUI 仍能看到
`pid/ppid/image/parent_image/session_id/user_sid`。同时把“哪些行值得看”做成
可切换的视图，而不是只靠一个“依赖/库”开关。

**范围**

- `crates/core/src/model.rs`：`UsageEvent` 增加 `session_id`、`user_sid`；
  旧日志缺字段按 None。
- `crates/core/src/etw.rs`：JSONL 读写同步扩展；`append_now_v2` 带 session/user。
- `etw-capture/src/main.rs`：legacy Process 事件解析 `SessionId`；legacy 事件
  本身不带 `UserSID`，按 PID 读进程令牌补齐（权限不足留空）。4688 路径在第三轮
  已补：`SubjectUserSid` 优先、session 按 PID 查、`parent_image` 留空。
- `crates/core/src/store.rs`：`usage_events` 增加六列（pid/ppid/image/
  parent_image/session_id/user_sid），幂等迁移；写回时保留，不再在落库时丢掉。
- `gui/src/view.rs` / `main.rs`：四档视图筛选——`全部` / `根包` / `可删` /
  `未知`；默认根包。可删 = unused + 可观测 + 有卸载命令；未知 = `usage_unverifiable`。
- 文档：README、AGENTS、实施记录同步；界面改动附前后对比图。

**验收**

- `store` 往返测试：写入带 v2 字段的事件，读回后六个字段不丢。
- `etw` 读写测试：v1 旧行仍能解析，v2 新行字段完整。
- GUI 测试：四档筛选的行数与 `Row` 字段一致；切换档位清空勾选。
- 实测：`orphan-audit audit --since 30d` 结果不变；GUI 能显示筛选后的行。

**明确不做**

- ETW 进程 End/duration（legacy 事件没有稳定的结束配对，先不引入假精度）；
- trial 会话（保留现有折扣规则兜底）；
- Sysmon/BAM/Prefetch。

## 5. 代码结构变化

现在：

```
core/
  model.rs       所有结构
  inventory.rs   所有采集器 + 依赖过滤
  signals.rs     历史/配置/atime/折扣
  imports.rs     钩子消费 + 模块映射
  etw.rs         ETW JSONL 读取
  verdict.rs     五档判定
  actions.rs     卸载命令
  store.rs       SQLite
  lib.rs         编排
```

目标（不追求一次性拆完，按阶段演进）：

```
core/
  model.rs          只留公共类型
  inventory/
    mod.rs          汇总为 Inventory
    cargo.rs
    npm.rs
    pip.rs
    winget.rs
  identity.rs       PackageId / Artifact / 三张索引
  observe/
    mod.rs          Observation 枚举
    history.rs
    etw.rs
    import.rs
    atime.rs
    config.rs
  coverage.rs       覆盖账本
  actors.rs         角色分类
  graph.rs          依赖边 + 可达性
  assess.rs         使用状态 + 清理资格
  actions.rs        卸载命令 / 影响分析
  store.rs
  lib.rs
```

关键类型（示意）：

```rust
pub struct PackageId {
    pub manager: Manager,
    pub install_root: PathBuf,
    pub name: String,
}

pub struct Artifact {
    pub path: PathBuf,
    pub kind: ArtifactKind,
    pub package: PackageId,
    pub env: EnvId,
    pub on_path_rank: Option<u32>,
}

pub enum ObservationKind {
    CommandTyped,
    ProcessStart,
    ModuleLoad,
    Reference,
    FileTouch, // 旁证
}

pub struct Observation {
    pub kind: ObservationKind,
    pub at: DateTime<Utc>,
    pub package: Option<PackageId>,
    pub actor: Actor,
    pub session: Option<SessionId>,
    pub artifact: Option<PathBuf>,
    pub module: Option<String>,
    pub trial: bool,
    pub source: &'static str,
}
```

## 6. 存储与隐私

建议的表：

```sql
package_instance(id TEXT PRIMARY KEY, manager TEXT, env TEXT, name TEXT,
                 version TEXT, root TEXT, installed_at TEXT, channels TEXT)
artifact(id INTEGER PRIMARY KEY, package_id TEXT, path TEXT, kind TEXT,
         env TEXT, on_path_rank INTEGER)
command_binding(command TEXT, artifact_id INTEGER, rank INTEGER)
module_binding(env TEXT, module TEXT, package_id TEXT)
dependency(from_id TEXT, to_id TEXT, kind TEXT, source TEXT)
observation(id INTEGER PRIMARY KEY, kind TEXT, at TEXT, package_id TEXT,
            artifact TEXT, actor TEXT, session TEXT, trial INTEGER, source TEXT)
coverage(source TEXT, channel TEXT, from_ts TEXT, to_ts TEXT, gaps TEXT,
         quality TEXT, detail TEXT)
daily_usage(package_id TEXT, day TEXT, channel TEXT, actor TEXT,
            hits INTEGER, last_at TEXT, PRIMARY KEY(package_id, day, channel, actor))
```

原则：

- **先解析，再入库**：不能落到包的 import/进程事件不入库；祖先/会话只保留解释所需的最小字段。
- **不存原始命令行**：命令行可能含 token、密码、URL 参数。入库前解析出 `-m 模块`、`artifact 路径`、`--help/--version` 等派生字段，然后丢弃原文。需要排障时用 `--store-command-lines` 显式开启，并设置保留期。
- **去重**：`(kind, at, package_id, pid)` 唯一；ETW 重放/日志重复不会膨胀。
- **保留期**：原始观测 90 天；日聚合永久；月度快照继续用于 drift。
- **迁移**：`user_version` 从当前版本升到 4；旧 `usage_events` 只读保留一个版本，之后删除。事件可重新采集，不需要逐行迁移。

## 7. 界面

不需要把界面推倒重来，但要让“结论”和“依据”在同一屏上说清楚。

表格：

```
包名            使用状态     最近直接使用      谁在用          依赖              大小     环境
pnpm            active      12-01 18:32      你（pwsh）      -                12 MB    默认
astral-sh.uv    unknown     -                未观察到        -                8 MB     winget
torch           via_dep     -                -               被 easyocr 等 3 个  2.4 GB   Python313
```

右栏（选中包）：

1. **使用故事**
   - `你在 pwsh 里敲过 36 次，最近 12-01 18:32`
   - `执行记录里 36 次都由 pwsh.exe 拉起`
   - `另一个 prefix 里也装了 pnpm，但 PATH 上排第二，未计入`
2. **为什么还在**
   - `被 easyocr 依赖；easyocr 近 30 天有 3 次 import`
   - 或者 `没有任何依赖者，也没有直接使用`
3. **观测覆盖**
   - `执行记录：11-23–11-26，覆盖 5.2%`
   - `导入钩子：11-24 起，覆盖 30%`
   - `历史：2024-02 起，稀疏`
4. **如果删除**
   - `会一并移除：无`
   - `会影响：easyocr（如果先删 torch，easyocr 会缺依赖）`

顶部覆盖条是常驻的，不是警告横幅。它应该像“信号强度”一样一直在，让用户知道当前结论的分量。

清理页：

- 默认只显示 `eligible = true` 的根包；
- 每个根包展开显示“独占依赖”；
- 删除前显示影响列表；
- 依赖包不单独提供删除按钮，只能通过父包或显式“强制”操作。

## 8. 调研：哪些现成数据能用，哪些不能用

### 能用，且应该成为主路径

**ETW 进程事件**

`Process_V2_TypeGroup1` 的字段包括 `ProcessId`、`ParentId`、`SessionId`、`UserSID`、`ImageFileName`、`CommandLine`；其中 `ImageFileName` 是“可执行文件的路径”。本机实测 legacy provider 的 94,110 条事件全部带命令行，连 msedge、powershell 这类非解释器进程也有，所以 4688 不是唯一来源；它的增量价值要用去重后的覆盖率验证。关键工作是把 `\Device\HarddiskVolumeN\...` 归一化成盘符路径，然后用路径而不是 basename 归属。

参考：<https://learn.microsoft.com/th-th/Windows/win32/etw/process-v2-typegroup1>

**Python 的发行包元数据**

- `importlib.metadata.packages_distributions()` 给出“顶层模块 → 发行包”的映射；
- `distribution.files` / `RECORD` 给出包实际安装的文件；
- `requires` 给出 `Requires-Dist`；
- `pip inspect` 输出完整的 JSON（含 `metadata`、`metadata_location`、`files`、`direct_url`），可以作为交叉校验。

参考：

- <https://pip.pypa.io/en/latest/reference/inspect-report/>
- <https://pip.pypa.io/en/latest/cli/pip_inspect/>

**Node 的 `package.json`**

- 全局包的 `dependencies` / `optionalDependencies` / `peerDependencies` 可以建依赖边；
- `bin` 字段给出命令；
- 钩子里 `require.resolve` / `import.meta.resolve` 的返回值给出实际文件路径，按 `node_modules` 边界归包。
- `npm ls -g --json` 也能给出树，但本机的安全代理会吞掉 agent 进程树下 node 的 stdout，所以优先纯文件系统读取。

**Knip 的可达性思路**

Knip 从入口文件出发，沿 import 建图，走不到的依赖就是没用。这个“图 + 可达性”的框架可以直接借用；区别是我们的入口不是源码文件，而是最近发生过的真实动作（命令、进程、模块加载、服务/代理会话）。

参考：<https://knip.dev/explanations/how-knip-works>

### 能用，但只能做旁证

**Sysmon Event ID 1**

字段更富：`Image`、`ParentImage`、`ParentCommandLine`、`User`、`IntegrityLevel`、`ProcessGuid`、`Hashes`。如果机器已经装了 Sysmon，可以直接读它的 Operational 日志，省掉自己解析父进程的麻烦；但不应该要求用户为了这个工具装驱动。

参考：<https://learn.microsoft.com/en-us/sysinternals/downloads/sysmon>

**BAM / DAM**

注册表位置：`HKLM\SYSTEM\CurrentControlSet\Services\bam\State\UserSettings\<SID>`。值是完整路径 + 最后执行时间，按用户 SID 分组。

两个硬限制：

- 默认只保留约 7 天；
- 通过命令行启动的控制台程序通常不记录。

所以它只能给 GUI 应用做“最近执行”旁证，不能当 CLI 包的主证据。

参考：

- <https://belkasoft.com/bam-dam-analysis>
- <https://artefacts.help/windows_registry_bam_dam.html>
- <https://nk0.gitbook.io/dfir/windows/forensics/evidence-of-execution/bam>

**Prefetch**

能给出运行次数和最近 8 次时间，但在 SSD/新系统上是否生成取决于配置，而且一个 `.pf` 文件对应一个可执行文件路径，不直接对应包。只作可选旁证。

参考：<https://intel.mjolnirsecurity.com/artifact-prefetch>

### 不适用，明确不做

- **SRUM**：记录的是进程的资源使用（CPU/网络/磁盘），不是“哪个包被调用”；而且按进程，不按包。
- **Amcache**：记录安装/存在，不记录使用。
- **UserAssist**：只覆盖 GUI 启动，且是 ROT13 编码的注册表；对 CLI/库没有价值。
- **全量文件打开追踪（Kernel-File deep）**：能证明“某个文件被打开”，但噪音和开销都大；当前 deep 模式只是 spike，不应该成为默认路径。
- **驱动/minifilter**：为了一个审计工具装内核驱动，成本和风险都不成比例。

## 9. 不做什么

- 不继续加“按天/按分钟/按父进程”的折扣规则。每加一条，都是在给归因缺陷打补丁。
- 不把 `atime` 当成“用过”的主证据，也不把“没有 atime”当成“没用”。
- 不把静态 import 扫描当成运行时证据；它只能证明“项目需要”，不能证明“最近运行”。
- 不做自动卸载；清理永远需要用户显式确认。
- 不追求 100% 覆盖。目标不是“什么都知道”，而是“不知道的时候说不知道”。
- 不为了兼容旧 JSON 而继续让 `unused` 承担三种含义；旧字段保留一个版本，然后退役。

## 10. 验收与度量

### 标注集

请用户挑 20 个包，标记“我确实在用 / 我确实不用 / 不确定”。用这份标注集算：

- **误报可删率**：标“在用”的包里，被判 `eligible = true` 的比例，目标 0。
- **召回**：标“在用”的包里，能给出直接证据或依赖路径的比例，目标 ≥ 80%。
- **可解释率**：所有判定中，能说出“谁/何时/覆盖多少”的比例，目标 100%。
- **未知率**：`unknown` 占比。它不是越低越好；覆盖不足时高是诚实的。

### 场景测试

1. ETW 只覆盖 1/30 天 → 所有候选必须是 `unknown`。
2. 两个包提供同名命令，PATH 只命中第一个 → 第二个 `shadowed`，不记使用。
3. A→B→C，使用 A → B/C `via_dependency`；删除 A 后 B/C 变成 `never`（重审计模拟）。
4. 审计工具自测拉起 `uv` → `self`，不计使用。
5. 服务进程拉起子进程 → `Service`，不是 `Indirect`。
6. 钩子未安装 → module 通道 `unknown`，pip 库不进候选。
7. 旧 v1 ETW 日志 → 仍能解析，路径缺失时标 `inferred`。

### 性能

- 本机 332 个包 + 39 万条原始事件：
  - 审计 < 5 秒；
  - 数据库 < 30MB；
  - 内存 < 200MB；
  - 判定阶段 O(包 + 相关观测)，不再 O(包 × 全部事件)。

## 11. 排期建议

按收益排序，先做 0 和 1，能立刻把“假可删”和“import 白采”两个大洞补上。

| 周 | 内容 | 交付物 |
|---|---|---|
| 第 1 周 | 阶段 0 + 阶段 1 | 覆盖账本；`unknown` 档；import 正确归属；事件量降到 1/10 |
| 第 2 周 | 阶段 2 | ETW v2（pid/ppid/路径/时长）；角色分类；删除两个折扣规则 |
| 第 3 周 | 阶段 3 前半 | 身份表；全量 Python 包；PATH 优先级；shadowed |
| 第 4 周 | 阶段 3 后半 + 阶段 4 | 依赖图；清理影响分析；存储/性能；界面改造 |

如果只有一个人，建议按 3–4 周排；如果两个人并行，阶段 0/1 和阶段 2 可以同时做，阶段 3 依赖前两者的数据模型，不能提前。

## 12. 风险与取舍

**`unknown` 会变多**

这是诚实换来的。缓解方式：

- 界面同时显示“最近一次见到是什么时候”；
- 给出“还需要连续采集 N 天才能判断”的提示；
- 提供“只看有证据的包”的过滤，而不是把 `unknown` 藏起来。

**钩子的污染和性能**

Node 的 `NODE_OPTIONS --require` 是所有新 node 进程都会加载的，之前已经出过一次反斜杠路径导致 node 启动崩溃的事故。建议：

- Node 钩子保持可选，默认关闭；
- CLI 使用优先靠 ETW，库使用才靠钩子；
- 钩子文件做自检：路径不存在、Node 版本不支持、加载失败时自动静默退出；
- 安装/卸载继续成对摘除，保留第三方 `--require`。

**ETW 镜像路径不一定是全路径**

不同 Windows 构建/提供程序可能只给 basename。缓解：

- 采集时先尝试 `ImageFileName`，如果是 basename，用 `OpenProcess` + `QueryFullProcessImageNameW` 补一次（短命进程可能来不及，失败就退回名字匹配并标 `inferred`）；
- 消费端保留“名字匹配”作为最后手段，但不用于证明“没用”。

**多环境和 PATH 歧义**

历史里的命令名没有携带当时的 PATH。缓解：

- 用当前用户的 PATH 顺序解析，标 `inferred`；
- 同名多实例时，只有 PATH 赢家算直接使用，其余标 `shadowed`；
- `inferred` 映射不能单独支持“没用”的结论。

**依赖元数据不完整**

pip 的 extras/marker、npm 的 peer 依赖可能缺失。缓解：

- 缺失时保守：不传播“可删”，只显示“关系未知”；
- `pip inspect` / `npm ls` 只作为交叉校验，不作为唯一来源。

**数据库迁移**

旧库 106MB，事件可重新采集。建议：

- 新表与旧表并存一个版本；
- 旧 `usage_events` 只读；
- 快照保留，事件不迁移；
- 迁移失败时回退到“重建数据库”，不阻塞审计。

## 13. 参考

- Microsoft Learn，`Process_V2_TypeGroup1` 事件字段：<https://learn.microsoft.com/th-th/Windows/win32/etw/process-v2-typegroup1>
- Microsoft Learn，Sysmon：<https://learn.microsoft.com/en-us/sysinternals/downloads/sysmon>
- Belkasoft，BAM/DAM 保留期与限制：<https://belkasoft.com/bam-dam-analysis>
- artefacts.help，BAM/DAM 注册表位置：<https://artefacts.help/windows_registry_bam_dam.html>
- nk0 DFIR，BAM 不记录命令行程序：<https://nk0.gitbook.io/dfir/windows/forensics/evidence-of-execution/bam>
- Prefetch 取证说明：<https://intel.mjolnirsecurity.com/artifact-prefetch>
- pip，`pip inspect` JSON 规范：<https://pip.pypa.io/en/latest/reference/inspect-report/>
- pip，`pip inspect` 命令：<https://pip.pypa.io/en/latest/cli/pip_inspect/>
- Knip，基于入口文件的可达性分析：<https://knip.dev/explanations/how-knip-works>

## 附：本次实测的原始数据口径

- 审计命令：`cargo run -p orphan-audit -- audit --since 30d`
- 数据库：`%APPDATA%\orphan-audit\orphan-audit.db`
- 事件计数：`history 6,873`、`etw 94,110`、`import 290,381`、`atime 6`
- ETW 会话：`capture.log` 中 14 段，最近 30 天并集 1.55 天
- 采集端最后一条 heartbeat：`2026-11-26T13:11:03Z`，随后 `stop file detected`
- 钩子：6/6 Python 解释器、2/2 工具 venv、Node `NODE_OPTIONS` 已装
- 导入日志：20,797,336 字节，1,437 行无法解析
- Python 环境：系统 Python 3.13 有 332 个发行包，其中 260 个纯库
- 当前清单：90 个包（pip 79、npm 5、cargo 4、uv 1、winget 1），56 个被标依赖，34 个进入判定
