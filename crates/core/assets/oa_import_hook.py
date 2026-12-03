"""orphan-audit import 钩子（python 侧宿主）。

由 `orphan-audit hooks install` 部署的 .pth 引用加载：每当解释器首次 import
一个顶层模块时，向 %APPDATA%\\orphan-audit\\imports\\events.jsonl 追加一行
JSON 事件（模块名 + 解析到的文件路径 + 解释器 + 时间戳）。core 的审计用
`origin` 路径 + dist 的 RECORD 精确归属到发行包；只有旧日志没有 origin 时
才退回 top_level.txt。

设计红线：本文件运行在**一切 python 进程内部**（含用户业务脚本），因此：
- 任何异常都必须吞掉（裸 try/except），绝不能影响解释器启动或业务 import；
- 零第三方依赖、单次 find_spec 开销一次 set 查询；
- 每个进程对同一顶层模块只记一次（sys.modules 缓存本来就保证 find_spec
  只在真实首次加载时被调）。
"""

import sys

try:
    import json
    import os

    _LOG_DIR = os.path.join(
        os.environ.get("APPDATA", os.path.expanduser("~")), "orphan-audit", "imports"
    )
    # OA_IMPORT_LOG 可整体重定向日志路径（测试隔离 / 避开被管控的目录）
    _LOG = os.environ.get("OA_IMPORT_LOG") or os.path.join(_LOG_DIR, "events.jsonl")
    _SELF = "oa_import_hook"  # 不记录钩子自身

    def _stdlib_root():
        try:
            import sysconfig

            return (sysconfig.get_paths().get("stdlib") or "").replace("\\", "/").lower()
        except Exception:
            return ""

    _STDLIB = _stdlib_root()
    # 标准库的 C 扩展在 `<prefix>\DLLs`，不在 `<prefix>\Lib` 下面；只按 Lib 前缀
    # 判会把 `Lib\site-packages\...` 也当成标准库（aiofiles 这类包因此从不落盘）
    _STDLIB_DLLS = []
    for _base in (sys.prefix, getattr(sys, "base_prefix", sys.prefix), sys.exec_prefix):
        try:
            _STDLIB_DLLS.append(
                (os.path.join(_base, "DLLs")).replace("\\", "/").lower()
            )
        except Exception:
            pass

    def _origin_of(top):
        """用 PathFinder 直接查 top-level 模块的文件路径（不触发 import）。

        不走 meta_path，避免递归触发本 finder；返回 None 表示找不到/命名空间包。
        """
        try:
            from importlib.machinery import PathFinder

            spec = PathFinder.find_spec(top, None)
            if spec is None:
                return None
            origin = spec.origin
            if not origin or origin in ("built-in", "frozen"):
                return None
            return origin
        except Exception:
            return None

    def _is_stdlib(origin):
        if not origin:
            return False
        p = origin.replace("\\", "/").lower()
        if any(p.startswith(d + "/") for d in _STDLIB_DLLS):
            return True
        if not _STDLIB or not p.startswith(_STDLIB):
            return False
        # 标准库根下面的 site-packages / dist-packages 是第三方，不是标准库
        rel = p[len(_STDLIB):].lstrip("/")
        return not (rel.startswith("site-packages") or rel.startswith("dist-packages"))

    def _record(top, origin):
        try:
            if _is_stdlib(origin):
                return  # 标准库不是发行包，写进去只会把日志撑大
            os.makedirs(os.path.dirname(_LOG) or _LOG_DIR, exist_ok=True)
            line = json.dumps(
                {
                    "kind": "py",
                    "module": top,
                    "origin": origin,
                    "interp": sys.executable,
                    "prefix": sys.prefix,
                    "ts": _utcnow(),
                }
            )
            with open(_LOG, "a", encoding="utf-8") as f:
                f.write(line + "\n")
        except Exception:
            pass

    def _utcnow():
        import datetime

        return datetime.datetime.now(datetime.timezone.utc).strftime(
            "%Y-%m-%dT%H:%M:%S.%f"
        )[:-3] + "Z"

    _seen = set()  # 每进程每顶层模块只记一次（importlib.util.find_spec 等查找
    # 会重复触发 find_spec，不去重会把「查一下」也计成使用）

    class _OaImportFinder:
        """只观察、不干预：find_spec 恒返回 None，import 流程照常走后续 finder。"""

        def find_spec(self, fullname, path=None, target=None):
            try:
                top = fullname.split(".")[0]
                if top not in _seen:
                    _seen.add(top)
                    if top != _SELF and "." not in fullname:
                        origin = _origin_of(top)
                        if origin:
                            _record(top, origin)
            except Exception:
                pass
            return None

    if "oa_import_hook_loaded" not in sys.modules:
        sys.modules["oa_import_hook_loaded"] = True  # 进程级防重复安装
        sys.meta_path.insert(0, _OaImportFinder())
except Exception:
    pass
