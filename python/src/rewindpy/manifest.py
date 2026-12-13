"""Deterministic run manifest recording, temp-path collision tracking, and static-mutation diffing."""

from __future__ import annotations

import collections
import hashlib
import inspect
import ipaddress
import json
import math
import os
import stat
import sys
import sysconfig
import tempfile
import threading
import types
import weakref
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Sequence

from . import _orig
from .protocol import normalize_fs_path

MANIFEST_SCHEMA = "rewind-manifest/v1"

_REWINDPY_DIR = os.path.realpath(os.path.dirname(__file__))
_STDLIB_DIRS: tuple[str, ...] = tuple(
    dict.fromkeys(
        os.path.realpath(p)
        for p in (
            sysconfig.get_path("stdlib"),
            sysconfig.get_path("platstdlib"),
        )
        if p
    )
)
_VENV_PREFIX_ROOTS: tuple[str, ...] = tuple(
    dict.fromkeys(
        os.path.realpath(p)
        for p in (sys.prefix, sys.base_prefix, sys.exec_prefix, sys.base_exec_prefix)
        if p and os.path.realpath(p) != "/"
    )
)
_EXCLUDED_MODULE_PREFIXES = ("rewindpy", "_pytest", "pytest", "pluggy")
_EXCLUDED_PATH_PARTS = frozenset(
    {".venv", "venv", "site-packages", "dist-packages", "_pytest", "pytest", "pluggy"}
)
_IGNORED_STATIC_TYPES: tuple[type[Any], ...] = (
    types.ModuleType,
    type,
    types.FunctionType,
    types.BuiltinFunctionType,
    types.MethodType,
    types.CodeType,
    types.FrameType,
    types.TracebackType,
    types.WrapperDescriptorType,
    types.MethodDescriptorType,
    types.ClassMethodDescriptorType,
    types.GetSetDescriptorType,
    types.MemberDescriptorType,
    threading.Thread,
    threading.Condition,
    threading.Semaphore,
    threading.BoundedSemaphore,
    threading.Barrier,
    _orig.orig_Thread,
    _orig.orig_stdlib_Event,
    _orig.RawEvent,
    type(_orig.orig_Lock()),
    type(_orig.orig_RLock()),
)
_WRITE_OPS = frozenset({"fs.write", "fs.delete", "fs.mkdir", "write"})
_READ_OPS = frozenset({"fs.read", "read"})
_MAX_SNAPSHOT_DEPTH = 8


def _resolve_real_path(raw_path: str | os.PathLike[str]) -> str:
    """Resolve real path with abspath fallback."""
    path_str = os.fspath(raw_path)
    try:
        return _orig.safe_realpath(path_str)
    except OSError:
        return _orig.safe_abspath(path_str)


def _is_subpath(real_path: str, real_root: str) -> bool:
    """Return True if real_path equals or resides under real_root."""
    try:
        return os.path.commonpath([real_root, real_path]) == real_root
    except ValueError:
        return False


def _normalize_macos_tmp_prefix(posix_path: str) -> str:
    """Normalize macOS /private/tmp prefix to /tmp for cross-platform consistency."""
    if posix_path == "/private/tmp":
        return "/tmp"
    if posix_path.startswith("/private/tmp/"):
        return "/tmp/" + posix_path[len("/private/tmp/") :]
    return posix_path


def _is_excluded_module_name(mod_name: str) -> bool:
    """Return True if module name belongs to rewindpy or pytest internals."""
    return any(
        mod_name == prefix or mod_name.startswith(prefix + ".")
        for prefix in _EXCLUDED_MODULE_PREFIXES
    )


def _is_stdlib_or_venv_path(real_path: str, project_root_real: str | None = None) -> bool:
    """Return True if real_path resides in stdlib, rewindpy, or a virtualenv/site-packages tree."""
    if _is_subpath(real_path, _REWINDPY_DIR):
        return True
    if any(_is_subpath(real_path, d) for d in _STDLIB_DIRS):
        return True
    for prefix_root in _VENV_PREFIX_ROOTS:
        if project_root_real is not None and prefix_root == project_root_real:
            continue
        if _is_subpath(real_path, prefix_root):
            return True
    parts = Path(real_path).parts
    return any(part in _EXCLUDED_PATH_PARTS for part in parts)


def _is_user_project_file(
    file_path: str | os.PathLike[str] | None,
    project_root: str | Path | None,
    extra_roots: tuple[str, ...] = (),
) -> bool:
    """Return True if file_path belongs to user code under project_root/extra_roots."""
    if not file_path:
        return False
    real_file = _resolve_real_path(file_path)
    if _is_subpath(real_file, _REWINDPY_DIR) or any(_is_subpath(real_file, d) for d in _STDLIB_DIRS):
        return False

    roots: list[str] = []
    if project_root is not None and str(project_root) != "":
        roots.append(_resolve_real_path(project_root))
    for root in extra_roots:
        if root:
            roots.append(_resolve_real_path(root))

    if not roots:
        return False

    for root in roots:
        if _is_subpath(real_file, root):
            rel = _orig.safe_relpath(real_file, root)
            rel_parts = Path(rel).parts
            if not any(part in _EXCLUDED_PATH_PARTS for part in rel_parts):
                return True
    return False


def _is_loopback_host(host: str) -> bool:
    """Return True if host refers to a loopback address (127.0.0.0/8, ::1, localhost)."""
    cleaned = host.strip().lower().strip("[]")
    if cleaned in ("localhost", "localhost.localdomain", "::1"):
        return True
    try:
        return ipaddress.ip_address(cleaned).is_loopback
    except ValueError:
        return cleaned.startswith("127.")


def _temp_roots() -> tuple[str, ...]:
    """Return resolved system temp root paths."""
    candidates = [tempfile.gettempdir(), "/tmp", "/private/tmp"]
    roots: list[str] = []
    for cand in candidates:
        resolved = _resolve_real_path(cand)
        if resolved not in roots:
            roots.append(resolved)
        abs_cand = _orig.safe_abspath(cand)
        if abs_cand not in roots:
            roots.append(abs_cand)
    return tuple(roots)


def normalize_manifest_path(raw_path: str | Path, project_root: str | None) -> str:
    """Normalize a path for deterministic run manifests."""
    real_path = _resolve_real_path(raw_path)
    if project_root is not None and str(project_root) != "":
        real_root = _resolve_real_path(project_root)
        if _is_subpath(real_path, real_root):
            return _orig.safe_relpath(real_path, real_root).replace(os.sep, "/")
    posix = _normalize_macos_tmp_prefix(real_path.replace("\\", "/"))
    return normalize_fs_path(posix)


class ManifestRecorder:
    """Thread-safe, PRNG-free recorder producing deterministic rewind-manifest/v1 JSON."""

    def __init__(
        self,
        project_root: str | Path | None = None,
        *,
        run_dir: str | Path | None = None,
    ) -> None:
        self._lock = _orig.orig_RLock()
        self._project_root: str | None = (
            _resolve_real_path(project_root) if project_root is not None and str(project_root) != "" else None
        )
        self._run_dir: str | None = (
            _resolve_real_path(run_dir) if run_dir is not None and str(run_dir) != "" else None
        )
        home_raw = _orig.orig_path_expanduser("~")
        home_real = _resolve_real_path(home_raw) if home_raw and home_raw != "~" else None
        self._home_dir: str | None = home_real if home_real and home_real != "/" else None

        self._files_read: dict[str, dict[str, Any]] = {}
        self._env_read: dict[str, str | None] = {}
        self._clock_reads_count: int = 0
        self._clock_apis: set[str] = set()
        self._entropy_reads: int = 0
        self._network_endpoints: dict[tuple[str, int | None, str], bool] = {}
        self._subprocesses: list[list[Any]] = []
        self._modules_loaded: set[str] = set()
        self._capabilities: set[str] = set()

    def _is_temp_or_dev_path(self, real_path: str) -> bool:
        if real_path == "/dev" or _is_subpath(real_path, "/dev"):
            return True
        if _is_subpath(real_path, "/var/tmp") or _is_subpath(real_path, "/private/var/tmp"):
            return True
        return any(_is_subpath(real_path, root) for root in _temp_roots())

    def _record_fs_capability_locked(self, real_path: str) -> None:
        if self._run_dir is not None and _is_subpath(real_path, self._run_dir):
            return
        if self._project_root is not None and _is_subpath(real_path, self._project_root):
            return
        if _is_stdlib_or_venv_path(real_path, self._project_root):
            return
        if (
            self._home_dir is not None
            and _is_subpath(real_path, self._home_dir)
            and (
                not self._is_temp_or_dev_path(real_path)
                or self._is_temp_or_dev_path(self._home_dir)
            )
        ):
            self._capabilities.add("fs:home")
            self._capabilities.add("fs:outside_project")
            return
        if self._is_temp_or_dev_path(real_path):
            return
        self._capabilities.add("fs:outside_project")

    def record_fs_access(self, raw_path: str | Path) -> None:
        """Record filesystem access for capability classification without reading contents."""
        with _orig.suspend_blockbuster():
            try:
                path_str = os.fspath(raw_path)
            except TypeError:
                return
            real_path = _resolve_real_path(path_str)
            with self._lock:
                self._record_fs_capability_locked(real_path)

    def record_file_read(self, raw_path: str | Path) -> None:
        """Record a regular file opened for reading with its SHA-256 digest and byte size."""
        with _orig.suspend_blockbuster():
            try:
                path_str = os.fspath(raw_path)
            except TypeError:
                return
            real_path = _resolve_real_path(path_str)
            if self._run_dir is not None and _is_subpath(real_path, self._run_dir):
                return
            try:
                st = _orig.orig_os_stat(real_path)
            except OSError:
                return
            if not stat.S_ISREG(st.st_mode):
                return

            hasher = hashlib.sha256()
            try:
                with _orig.orig_builtins_open(real_path, "rb") as fp:
                    while True:
                        chunk = fp.read(65536)
                        if not chunk:
                            break
                        hasher.update(chunk)
            except OSError:
                return

            norm_path = normalize_manifest_path(real_path, self._project_root)
            entry = {
                "path": norm_path,
                "sha256": hasher.hexdigest(),
                "size": int(st.st_size),
            }
            with self._lock:
                self._files_read[norm_path] = entry
                self._record_fs_capability_locked(real_path)

    def record_env_read(self, key: str, value: str | None) -> None:
        """Record an environment variable read."""
        key_str = str(key)
        val_str = None if value is None else str(value)
        with self._lock:
            self._env_read[key_str] = val_str

    def record_clock_read(self, api: str) -> None:
        """Record a wall/monotonic clock API read."""
        api_str = str(api)
        with self._lock:
            self._clock_reads_count += 1
            self._clock_apis.add(api_str)

    def record_entropy_read(self, count: int = 1) -> None:
        """Record nondeterministic entropy/RNG reads."""
        with self._lock:
            self._entropy_reads += int(count)

    def record_network_endpoint(
        self,
        host: str,
        port: int | None,
        direction: str,
        *,
        loopback_owned_by_tree: bool = False,
    ) -> None:
        """Record a socket bind/connect endpoint and update network capability badges."""
        host_str = str(host).strip()
        port_val = None if port is None else int(port)
        dir_str = str(direction)
        key = (host_str, port_val, dir_str)
        is_loopback = _is_loopback_host(host_str)
        with self._lock:
            prev_owned = self._network_endpoints.get(key, False)
            self._network_endpoints[key] = prev_owned or bool(loopback_owned_by_tree)
            self._capabilities.add("net:loopback" if is_loopback else "net:external")

    def record_subprocess(
        self,
        argv: Sequence[str] | str | bytes,
        cwd: str | Path | None = None,
        proc: Any = None,
        exit_code: int | None = None,
    ) -> list[Any]:
        """Record a subprocess invocation and update exec:<bin> capability badge."""
        with _orig.suspend_blockbuster():
            if isinstance(argv, bytes):
                argv_list = [os.fsdecode(argv)]
            elif isinstance(argv, str):
                argv_list = [argv]
            else:
                argv_list = [os.fsdecode(a) if isinstance(a, bytes) else str(a) for a in argv]

            if cwd is None:
                try:
                    cwd_str: str | Path = _orig.orig_os_getcwd()
                except OSError:
                    cwd_str = "."
            else:
                cwd_str = cwd
            norm_cwd = normalize_manifest_path(cwd_str, self._project_root)

            proc_ref: Any = None
            if proc is not None:
                try:
                    proc_ref = weakref.ref(proc)
                except TypeError:
                    proc_ref = proc

            entry: list[Any] = [argv_list, norm_cwd, proc_ref, exit_code]
            with self._lock:
                self._subprocesses.append(entry)
                if argv_list and argv_list[0]:
                    exe_name = os.path.basename(argv_list[0])
                    if exe_name:
                        self._capabilities.add(f"exec:{exe_name}")
            return entry

    def update_subprocess_exit_code(self, entry: list[Any], exit_code: int) -> None:
        """Persist an observed exit code on an existing subprocess entry."""
        with self._lock:
            entry[3] = int(exit_code)

    def record_module_loaded(
        self,
        module_name: str,
        module_file: str | Path | None = None,
    ) -> None:
        """Record a loaded user-project module name."""
        with _orig.suspend_blockbuster():
            if _is_excluded_module_name(module_name):
                return
            if module_file is not None:
                if not _is_user_project_file(module_file, self._project_root):
                    return
            else:
                mod = sys.modules.get(module_name)
                if mod is not None:
                    mod_file = getattr(mod, "__file__", None)
                    if not _is_user_project_file(mod_file, self._project_root):
                        return
            with self._lock:
                self._modules_loaded.add(module_name)

    def build_dict(self) -> dict[str, Any]:
        """Build the canonical sorted rewind-manifest/v1 dictionary."""
        with self._lock:
            files_read = [self._files_read[k] for k in sorted(self._files_read)]
            env_read = {k: self._env_read[k] for k in sorted(self._env_read)}
            clock_reads = {
                "count": self._clock_reads_count,
                "apis": sorted(self._clock_apis),
            }
            entropy_reads = self._entropy_reads

            net_items = [
                {
                    "host": host,
                    "port": port,
                    "direction": direction,
                    "loopback_owned_by_tree": owned,
                }
                for (host, port, direction), owned in self._network_endpoints.items()
            ]
            net_items.sort(
                key=lambda item: (
                    item["direction"],
                    item["host"],
                    -1 if item["port"] is None else item["port"],
                    item["loopback_owned_by_tree"],
                )
            )

            subproc_items: list[dict[str, Any]] = []
            for entry in self._subprocesses:
                argv_list, norm_cwd, proc_ref, cached_rc = entry
                if proc_ref is not None:
                    proc_obj = proc_ref() if isinstance(proc_ref, weakref.ref) else proc_ref
                    if proc_obj is not None:
                        rc = getattr(proc_obj, "returncode", None)
                        if rc is not None:
                            cached_rc = int(rc)
                            entry[3] = cached_rc
                subproc_items.append(
                    {
                        "argv": list(argv_list),
                        "cwd": norm_cwd,
                        "exit_code": cached_rc,
                    }
                )
            subproc_items.sort(
                key=lambda item: (
                    tuple(item["argv"]),
                    item["cwd"],
                    -1 if item["exit_code"] is None else item["exit_code"],
                )
            )

            modules_loaded = sorted(self._modules_loaded)
            capabilities = sorted(self._capabilities)

        return {
            "schema": MANIFEST_SCHEMA,
            "files_read": files_read,
            "env_read": env_read,
            "clock_reads": clock_reads,
            "entropy_reads": entropy_reads,
            "network_endpoints": net_items,
            "subprocesses": subproc_items,
            "modules_loaded": modules_loaded,
            "capabilities": capabilities,
        }

    def write_manifest(self, path: str | Path) -> None:
        """Atomically write the manifest JSON file using unpatched stdlib primitives."""
        out = Path(path)
        tmp = out.with_suffix(".json.tmp")
        payload = json.dumps(self.build_dict(), indent=2, sort_keys=True) + "\n"
        with _orig.suspend_blockbuster():
            _orig.orig_os_makedirs(out.parent, exist_ok=True)
            with _orig.orig_builtins_open(tmp, "w", encoding="utf-8", newline="\n") as fp:
                fp.write(payload)
            _orig.orig_os_replace(tmp, out)


class TempPathTracker:
    """Thread-safe cross-test tracker for collisions on shared temp paths."""

    def __init__(self) -> None:
        self._lock = _orig.orig_RLock()
        self._writers: dict[str, set[str]] = {}
        self._readers: dict[str, set[str]] = {}

    @staticmethod
    def normalize_temp_path(raw_path: Any, *, run_dir: Path | None = None) -> str | None:
        """Normalize a path inside system temp roots, excluding run_dir and pytest/rewindpy temp dirs."""
        if isinstance(raw_path, int):
            return None
        try:
            path_str = os.fspath(raw_path)
        except TypeError:
            return None

        real_path = _resolve_real_path(path_str)
        in_temp = False
        for root in _temp_roots():
            if real_path != root and _is_subpath(real_path, root):
                in_temp = True
                break
        if not in_temp:
            return None

        if run_dir is not None:
            real_run_dir = _resolve_real_path(run_dir)
            if _is_subpath(real_path, real_run_dir):
                return None

        parts = Path(real_path).parts
        if ".pytest_cache" in parts:
            return None
        if any(part.startswith("rewindpy-pytest-") for part in parts):
            return None

        return _normalize_macos_tmp_prefix(real_path.replace("\\", "/"))

    def record_access(
        self,
        test_id: str,
        raw_path: Any,
        op: str,
        *,
        run_dir: Path | None = None,
    ) -> str | None:
        """Record a read/write access and return a collision message on cross-test write conflict."""
        if op in _WRITE_OPS:
            norm_op = "write"
        elif op in _READ_OPS:
            norm_op = "read"
        else:
            return None

        norm_path = self.normalize_temp_path(raw_path, run_dir=run_dir)
        if norm_path is None:
            return None

        with self._lock:
            writers = self._writers.setdefault(norm_path, set())
            readers = self._readers.setdefault(norm_path, set())

            collision: str | None = None
            for other in sorted(writers):
                if other != test_id:
                    collision = f"Temp path collision on {norm_path}: {other} (write) vs {test_id} ({norm_op})"
                    break

            if collision is None and norm_op == "write":
                for other in sorted(readers):
                    if other != test_id:
                        collision = f"Temp path collision on {norm_path}: {other} (read) vs {test_id} (write)"
                        break

            if norm_op == "write":
                writers.add(test_id)
            else:
                readers.add(test_id)

            return collision


@dataclass(slots=True)
class StaticMutationSnapshot:
    """Single-pass snapshot of user-project module globals."""

    modules: frozenset[str]
    entries: dict[tuple[str, str], tuple[Any, ...]]


def _float_key(val: float) -> float | str:
    return "nan" if math.isnan(val) else val


def _is_int_not_bool(val: Any) -> bool:
    """Return True if val is an int and not a bool."""
    return isinstance(val, int) and not isinstance(val, bool)


def _has_static_lru_cache_attrs(val: Any) -> bool:
    """Check for cache_info/cache_clear statically without invoking __getattr__ proxies."""
    try:
        return (
            inspect.getattr_static(val, "cache_info", None) is not None
            and inspect.getattr_static(val, "cache_clear", None) is not None
        )
    except Exception:
        return False


def _snapshot_value(val: Any, seen: set[int], depth: int) -> tuple[Any, ...]:
    """Create an immutable, hashable structural snapshot of a Python value."""
    if val is None:
        return ("none", None)
    if isinstance(val, bool):
        return ("bool", val)
    if isinstance(val, int):
        return ("int", val)
    if isinstance(val, float):
        return ("float", _float_key(val))
    if isinstance(val, str):
        return ("str", val)
    if isinstance(val, bytes):
        return ("bytes", val)
    if isinstance(val, complex):
        return ("complex", _float_key(val.real), _float_key(val.imag))
    if isinstance(val, bytearray):
        return ("bytearray", bytes(val))

    if _has_static_lru_cache_attrs(val):
        try:
            info = val.cache_info()
            maxsize = getattr(info, "maxsize", None)
            currsize = getattr(info, "currsize", None)
            hits = getattr(info, "hits", None)
            misses = getattr(info, "misses", None)
            if (
                (maxsize is None or _is_int_not_bool(maxsize))
                and _is_int_not_bool(currsize)
                and _is_int_not_bool(hits)
                and _is_int_not_bool(misses)
            ):
                return ("lru_cache", maxsize, currsize, hits, misses)
        except Exception:
            pass
        return ("obj", id(val), type(val))

    if depth >= _MAX_SNAPSHOT_DEPTH:
        return ("obj", id(val), type(val))

    obj_id = id(val)
    if isinstance(val, (list, tuple, dict, set, frozenset, collections.deque)):
        if obj_id in seen:
            return ("cycle", obj_id, type(val))
        seen.add(obj_id)
        try:
            if isinstance(val, list):
                return ("list", tuple(_snapshot_value(x, seen, depth + 1) for x in val))
            if isinstance(val, tuple):
                return ("tuple", tuple(_snapshot_value(x, seen, depth + 1) for x in val))
            if isinstance(val, collections.deque):
                return ("deque", val.maxlen, tuple(_snapshot_value(x, seen, depth + 1) for x in val))
            if isinstance(val, set):
                return ("set", frozenset(_snapshot_value(x, seen, depth + 1) for x in val))
            if isinstance(val, frozenset):
                return ("frozenset", frozenset(_snapshot_value(x, seen, depth + 1) for x in val))
            if isinstance(val, dict):
                return (
                    "dict",
                    frozenset(
                        (_snapshot_value(k, seen, depth + 1), _snapshot_value(v, seen, depth + 1))
                        for k, v in list(val.items())
                    ),
                )
        finally:
            seen.discard(obj_id)

    return ("obj", obj_id, type(val))


def _should_skip_static_value(val: Any) -> bool:
    """Return True if val is a non-state definition (function/type/module/lock/event/thread)."""
    if _has_static_lru_cache_attrs(val):
        return False
    if isinstance(val, _IGNORED_STATIC_TYPES):
        return True
    mod_name = getattr(type(val), "__module__", "")
    return mod_name == "rewindpy" or mod_name.startswith("rewindpy.")


def capture_static_mutation_snapshot(
    project_root: str | Path | None,
    extra_roots: tuple[str, ...] = (),
) -> StaticMutationSnapshot:
    """Capture a single-pass snapshot of user-project module globals."""
    modules: set[str] = set()
    entries: dict[tuple[str, str], tuple[Any, ...]] = {}

    for mod_name, mod in list(sys.modules.items()):
        if mod is None or not isinstance(mod, types.ModuleType):
            continue
        if _is_excluded_module_name(mod_name):
            continue
        mod_file = getattr(mod, "__file__", None)
        if not _is_user_project_file(mod_file, project_root, extra_roots):
            continue
        mod_dict = getattr(mod, "__dict__", None)
        if not isinstance(mod_dict, dict):
            continue

        modules.add(mod_name)
        for var_name, val in list(mod_dict.items()):
            if not isinstance(var_name, str) or var_name.startswith(("__", "@")):
                continue
            if _should_skip_static_value(val):
                continue
            entries[(mod_name, var_name)] = _snapshot_value(val, set(), 0)

    return StaticMutationSnapshot(modules=frozenset(modules), entries=entries)


def _format_mutation_detail(before_snap: tuple[Any, ...], after_snap: tuple[Any, ...]) -> str:
    kind_b = before_snap[0]
    kind_a = after_snap[0]
    if kind_b == "lru_cache" and kind_a == "lru_cache":
        return f"lru_cache currsize {before_snap[2]} -> {after_snap[2]}"
    if kind_b != kind_a:
        return f"{kind_b} -> {kind_a}"
    if kind_b in ("none", "bool", "int", "float", "str", "bytes"):
        return f"{before_snap[1]!r} -> {after_snap[1]!r}"
    if kind_b == "complex":
        return f"({before_snap[1]}, {before_snap[2]}) -> ({after_snap[1]}, {after_snap[2]})"
    if kind_b in ("list", "tuple", "set", "frozenset", "dict", "bytearray"):
        len_b = len(before_snap[1])
        len_a = len(after_snap[1])
        return f"{kind_b} len {len_b} -> {len_a}" if len_b != len_a else f"{kind_b} mutated"
    if kind_b == "deque":
        len_b = len(before_snap[2])
        len_a = len(after_snap[2])
        return f"deque len {len_b} -> {len_a}" if len_b != len_a else "deque mutated"
    return "rebound"


def diff_static_mutation_snapshots(
    before: StaticMutationSnapshot,
    after: StaticMutationSnapshot,
    polluter_name: str,
) -> list[str]:
    """Compare before/after snapshots and return formatted static mutation strings."""
    mutations: list[str] = []

    for (mod_name, var_name), before_snap in before.entries.items():
        if (mod_name, var_name) not in after.entries:
            if mod_name in after.modules:
                mutations.append(f"{polluter_name} -> {mod_name}.{var_name} (deleted)")
            continue

        after_snap = after.entries[(mod_name, var_name)]
        if before_snap[0] == "lru_cache" and after_snap[0] == "lru_cache":
            _, _, prev_currsize, prev_hits, prev_misses = before_snap
            _, maxsize, currsize, hits, misses = after_snap
            if (
                _is_int_not_bool(currsize)
                and _is_int_not_bool(prev_currsize)
                and maxsize != 0
                and (
                    currsize != prev_currsize
                    or (currsize > 0 and (hits, misses) != (prev_hits, prev_misses))
                )
            ):
                detail = _format_mutation_detail(before_snap, after_snap)
                mutations.append(f"{polluter_name} -> {mod_name}.{var_name} ({detail})")
            continue

        if before_snap != after_snap:
            detail = _format_mutation_detail(before_snap, after_snap)
            mutations.append(f"{polluter_name} -> {mod_name}.{var_name} ({detail})")

    for mod_name, var_name in after.entries:
        if (mod_name, var_name) not in before.entries and mod_name in before.modules:
            mutations.append(f"{polluter_name} -> {mod_name}.{var_name} (added)")

    mutations.sort()
    return mutations
