"""pytest11 plugin for rewindpy (--rewind, --rewind-seed, --rewind-seeds, --rewind-strategy, --rewind-depth).

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

import builtins
import contextvars
import hashlib
import os
import random
import re
import struct
import sys
import tempfile
import threading
import time
import traceback
import weakref
from pathlib import Path
from typing import Any, Callable, cast

import pytest

from . import _orig
from .capsule_v2 import (
    CapsuleV2Recorder,
    ClockRngKind,
    SyncOpKind,
    _relativize_frame,
    get_active_capsule_recorder,
    set_active_capsule_recorder,
)
from .detectors_sota import (
    SotaRuntimeConfig,
    get_active_async_detectors,
    reset_sota_detectors,
    set_sota_config,
)
from .manifest import (
    TempPathTracker,
    capture_static_mutation_snapshot,
    diff_static_mutation_snapshots,
)
from .patch import (
    install_patches,
    install_sota_async_hooks,
    is_patched,
    uninstall_patches,
    uninstall_sota_async_hooks,
)
from .prng import TEST_ORDER_SEED_MASK, SplitMix64
from .protocol import VALID_PREEMPT_ON, VALID_STRATEGIES, normalize_preempt_on
from .runtime import (
    RewindSession,
    capture_state_snapshot,
    diff_state_snapshots,
    mark_active_target_reached,
)
from .scheduler import (
    VALID_FAULT_INJECT,
    RewindAbortError,
    get_active_scheduler,
    resolve_clock_epoch_preset,
)

try:
    from .scheduler import is_multiprocessing_child
except ImportError:
    def is_multiprocessing_child() -> bool:
        return False


def _parse_fault_inject(raw: Any) -> list[str]:
    if not raw:
        return []
    items: list[str] = []
    entries = [raw] if isinstance(raw, str) else list(raw)
    for entry in entries:
        for part in str(entry).split(","):
            tok = part.strip()
            if tok and tok not in items:
                if tok not in VALID_FAULT_INJECT:
                    raise pytest.UsageError(
                        f"Invalid --rewind-fault-inject value {tok!r}; "
                        f"expected one of {', '.join(sorted(VALID_FAULT_INJECT))}"
                    )
                items.append(tok)
    return items


def _parse_conflict_sites(raw: Any) -> list[str]:
    if not raw:
        return []
    items: list[str] = []
    entries = [raw] if isinstance(raw, str) else list(raw)
    for entry in entries:
        for part in str(entry).split(","):
            tok = part.strip()
            if tok and tok not in items:
                items.append(tok)
    return items


def pytest_addoption(parser: pytest.Parser) -> None:
    group = parser.getgroup("rewind", "Deterministic concurrency testing (rewindpy)")
    group.addoption(
        "--rewind",
        action="store_true",
        default=False,
        help="Run tests under rewindpy deterministic scheduler",
    )
    group.addoption(
        "--rewind-seed",
        type=int,
        default=None,
        help="Base seed for rewindpy exploration",
    )
    group.addoption(
        "--rewind-seeds",
        type=int,
        default=None,
        help="Number of seeds to run per test (default: 20, or 1 if --rewind-seed is set)",
    )
    group.addoption(
        "--rewind-strategy",
        choices=VALID_STRATEGIES,
        default="pct",
        help="Scheduling strategy: pct, pct-sync, wakeup, random, conflict, or starve (default: pct)",
    )
    group.addoption(
        "--rewind-depth",
        type=int,
        default=3,
        help="PCT bug-depth bound (default: 3)",
    )
    group.addoption(
        "--rewind-max-steps",
        type=int,
        default=100_000,
        help="Max scheduling steps per seed (default: 100000)",
    )
    group.addoption(
        "--rewind-preempt-on",
        choices=VALID_PREEMPT_ON,
        default="shared-op",
        help="Preemption granularity (default: shared-op)",
    )
    group.addoption(
        "--rewind-step-cost-ns",
        type=int,
        default=None,
        help="Virtual nanoseconds charged per executed step",
    )
    group.addoption(
        "--rewind-sleep-jitter-pct",
        type=int,
        default=None,
        help="Sleep jitter percentage (default: 0)",
    )
    group.addoption(
        "--rewind-fail-on-unmanaged",
        action="store_true",
        default=False,
        help="Abort immediately with unmanaged_error whenever the real-time watchdog intervenes",
    )
    group.addoption(
        "--rewind-store",
        type=str,
        default=None,
        help="Optional directory to persist run artifacts (schedule.bin, events.jsonl)",
    )
    group.addoption(
        "--rewind-detect-external-io",
        action="store_true",
        default=False,
        help="Audit and record external network/subprocess I/O as EXTERNAL_IO events",
    )
    group.addoption(
        "--rewind-fail-on-external-io",
        action="store_true",
        default=False,
        help="Fail tests if external network or subprocess I/O is attempted",
    )
    group.addoption(
        "--rewind-fault-inject",
        action="append",
        default=None,
        help="Deterministic external fault/latency injection (net-latency, net-error, proc-latency, proc-error, tcp-partial-read, subprocess-slow, subprocess-fail, all; plus opt-in asyncio-order-chaos, not covered by all, which explores asyncio callback orders CPython never produces)",
    )
    group.addoption(
        "--rewind-clock-chaos",
        action="store_true",
        default=False,
        help="Deterministically inject forward/backward wall-clock jumps on time.time() reads",
    )
    group.addoption(
        "--rewind-clock-epoch-preset",
        type=str,
        default=None,
        help="Wall-clock epoch preset (midnight, leap_day, y2038, dst)",
    )
    group.addoption(
        "--rewind-listdir-shuffle",
        action="store_true",
        default=False,
        help="Deterministically shuffle os.listdir(), os.scandir(), and Path.iterdir() ordering",
    )
    group.addoption(
        "--rewind-hermetic-fs",
        action="store_true",
        default=False,
        help="Audit filesystem reads/writes outside workspace and temp directories as EXTERNAL_IO",
    )
    group.addoption(
        "--rewind-fail-on-unhermetic-fs",
        action="store_true",
        default=False,
        help="Fail tests on filesystem access outside workspace and temp directories",
    )
    group.addoption(
        "--rewind-gc-chaos",
        action="store_true",
        default=False,
        help="Deterministically trigger sparse gc.collect() at yield points and single-thread steps",
    )
    group.addoption(
        "--rewind-test-order-seed",
        type=int,
        default=None,
        help="Seed for deterministic Fisher-Yates shuffling of collected pytest items",
    )
    group.addoption(
        "--rewind-check-state-leak",
        action="store_true",
        default=False,
        help="Detect global state leaks (environ, cwd, sys.path, locale, warnings, threads) across tests",
    )
    group.addoption(
        "--rewind-detect-subprocess",
        action="store_true",
        default=False,
        help="Isolate spawned subprocesses in process groups and fail if orphan descendants survive",
    )
    group.addoption(
        "--rewind-detect-lock-cycles",
        action="store_true",
        default=False,
        help="Detect lock-order inversions and report lock-order cycles",
    )
    group.addoption(
        "--rewind-detect-races",
        action="store_true",
        default=False,
        help="Enable passive happens-before data-race detector",
    )
    group.addoption(
        "--rewind-check-resource-leaks",
        action="store_true",
        default=False,
        help="Detect leaked ThreadPoolExecutors, sockets, and file descriptors at session end",
    )
    group.addoption(
        "--rewind-cancel-chaos",
        action="store_true",
        default=False,
        help="Inject deterministic asyncio task cancellations at await points and report orphan tasks",
    )
    group.addoption(
        "--rewind-seed-entropy",
        action="store_true",
        default=False,
        help="Seed os.urandom, uuid4, and secrets deterministically from session entropy PRNG",
    )
    group.addoption(
        "--rewind-pct-horizon",
        type=int,
        default=None,
        help="PCT priority-inversion step horizon (>= 1)",
    )
    group.addoption(
        "--rewind-conflict-site",
        action="append",
        default=None,
        help="Conflict site location (file:line) for conflict scheduling strategy (repeatable or comma-separated)",
    )
    group.addoption(
        "--rewind-spurious-wakeups",
        action="store_true",
        default=False,
        help="Deterministically inject spurious wakeups on Condition.wait()",
    )
    group.addoption(
        "--rewind-timeout-chaos",
        action="store_true",
        default=False,
        help="Deterministically inject early timeouts on timed blocking waits",
    )
    group.addoption(
        "--rewind-stale-reads",
        action="store_true",
        default=False,
        help="Accepted for cross-runtime compatibility (no-op in Python)",
    )
    group.addoption(
        "--rewind-interrupt-chaos",
        action="store_true",
        default=False,
        help="Accepted for cross-runtime compatibility (no-op in Python)",
    )
    group.addoption(
        "--rewind-collection-shuffle",
        action="store_true",
        default=False,
        help="Deterministically shuffle unordered set/dict iteration and iter_shuffled() ordering",
    )
    group.addoption(
        "--rewind-check-static-mutation",
        action="store_true",
        default=False,
        help="Detect user-module global/static state mutations across tests",
    )
    group.addoption(
        "--rewind-detect-port-leaks",
        action="store_true",
        default=False,
        help="Detect fixed-port binds, TOCTOU port probes, and leaked bound sockets",
    )
    group.addoption(
        "--rewind-detect-check-then-act",
        action="store_true",
        default=False,
        help="Detect cross-thread check-then-act races across separate lock acquisitions",
    )
    group.addoption(
        "--rewind-detect-fragile-asserts",
        action="store_true",
        default=False,
        help="Detect narrow timing margins and native mtime vs virtual clock comparisons",
    )
    group.addoption(
        "--rewind-check-temp-collisions",
        action="store_true",
        default=False,
        help="Detect cross-test collisions on shared temporary file paths",
    )
    group.addoption(
        "--rewind-no-manifest",
        action="store_true",
        default=False,
        help="Disable recording deterministic rewind-manifest/v1 run manifests",
    )
    group.addoption(
        "--rewind-always-on",
        action="store_true",
        default=False,
        help="Enable failure-only capsule-v2.bin recording (also enabled via REWIND_ALWAYS_ON=1)",
    )
    group.addoption(
        "--rewind-capsule-dir",
        type=str,
        default=None,
        help="Directory for failure-only capsule-v2.bin files (default: <rootpath>/.rewind/capsules or REWIND_CAPSULE_DIR)",
    )
    group.addoption(
        "--rewind-sql-row-shuffle",
        action="store_true",
        default=False,
        help="Deterministically shuffle SQL SELECT rows lacking top-level ORDER BY",
    )
    group.addoption(
        "--rewind-detect-fs-case-mismatch",
        action="store_true",
        default=False,
        help="Detect filesystem path component casing mismatches against on-disk entries",
    )
    group.addoption(
        "--rewind-tz-chaos",
        action="store_true",
        default=False,
        help="Enable deterministic timezone chaos configuration",
    )
    group.addoption(
        "--rewind-locale-chaos",
        action="store_true",
        default=False,
        help="Enable deterministic locale chaos configuration",
    )
    group.addoption(
        "--rewind-fs-chaos",
        action="store_true",
        default=False,
        help="Inject deterministic short reads and short writes on file I/O",
    )
    group.addoption(
        "--rewind-dns-chaos",
        action="store_true",
        default=False,
        help="Deterministically perturb socket.getaddrinfo() result ordering",
    )
    group.addoption(
        "--rewind-net-record",
        action="store_true",
        default=False,
        help="Record TCP socket send/recv WireFrames during test execution",
    )
    group.addoption(
        "--rewind-net-replay",
        action="store_true",
        default=False,
        help="Replay recorded TCP socket WireFrames on recv()",
    )
    group.addoption(
        "--rewind-detect-async-leaks",
        action="store_true",
        default=False,
        help="Install async generator and coroutine leak detection hooks",
    )


_PATCH_TRIGGER_PREFIXES = (
    "--rewind-detect-external-io",
    "--rewind-fail-on-external-io",
    "--rewind-fault-inject",
    "--rewind-clock-chaos",
    "--rewind-clock-epoch-preset",
    "--rewind-listdir-shuffle",
    "--rewind-hermetic-fs",
    "--rewind-fail-on-unhermetic-fs",
    "--rewind-gc-chaos",
    "--rewind-detect-subprocess",
    "--rewind-detect-lock-cycles",
    "--rewind-detect-races",
    "--rewind-check-resource-leaks",
    "--rewind-cancel-chaos",
    "--rewind-seed-entropy",
    "--rewind-spurious-wakeups",
    "--rewind-timeout-chaos",
    "--rewind-collection-shuffle",
    "--rewind-detect-port-leaks",
    "--rewind-detect-check-then-act",
    "--rewind-detect-fragile-asserts",
    "--rewind-check-temp-collisions",
)

_SOTA_CLI_OPTIONS = (
    "--rewind-sql-row-shuffle",
    "--rewind-detect-fs-case-mismatch",
    "--rewind-tz-chaos",
    "--rewind-locale-chaos",
    "--rewind-fs-chaos",
    "--rewind-dns-chaos",
    "--rewind-net-record",
    "--rewind-net-replay",
    "--rewind-detect-async-leaks",
)


def _is_always_on_enabled(config: pytest.Config) -> bool:
    if config.getoption("--rewind-always-on"):
        return True
    env_flag = os.environ.get("REWIND_ALWAYS_ON", "").strip().lower()
    return env_flag in ("1", "true", "yes")


def _capsule_path_for_item(item: pytest.Item) -> Path:
    raw_dir = item.config.getoption("--rewind-capsule-dir")
    if not raw_dir:
        raw_dir = os.environ.get("REWIND_CAPSULE_DIR", "").strip() or None
    if raw_dir:
        base_dir = Path(str(raw_dir))
    else:
        base_dir = Path(str(item.config.rootpath)) / ".rewind" / "capsules"
    return base_dir / _sanitize_run_dir_component(item.nodeid) / "capsule-v2.bin"


def _is_pytest_framework_frame(filename: str) -> bool:
    norm = filename.replace("\\", "/")
    return (
        "/_pytest/" in norm
        or "/pluggy/" in norm
        or norm.startswith("_pytest/")
        or norm.startswith("pluggy/")
    )


def _extract_exc_info(
    call: pytest.CallInfo[Any],
    rootpath: str | Path | None = None,
) -> tuple[str, str, list[str]]:
    excinfo = getattr(call, "excinfo", None)
    if excinfo is None:
        return "AssertionError", "", []
    exc_class = str(getattr(excinfo, "typename", "") or type(excinfo.value).__name__)
    try:
        exc_msg = str(excinfo.value)
    except Exception:
        exc_msg = ""
    stack_frames: list[str] = []
    tb = getattr(excinfo, "tb", None)
    if tb is not None:
        try:
            raw_summary = traceback.extract_tb(tb)
            first_user_idx = 0
            while first_user_idx < len(raw_summary) and _is_pytest_framework_frame(
                raw_summary[first_user_idx].filename
            ):
                first_user_idx += 1
            if first_user_idx < len(raw_summary):
                raw_summary = raw_summary[first_user_idx:]
            root_str = _orig.safe_realpath(rootpath) if rootpath is not None else None
            stack_frames = [
                _relativize_frame(f"{fs.filename}:{fs.lineno}:{fs.name}", root_str)
                for fs in raw_summary
            ]
        except Exception:
            stack_frames = []
    return exc_class, exc_msg, stack_frames


_ALWAYS_ON_HOOKS_LOCK = _orig.orig_Lock()
_ALWAYS_ON_HOOKS_REFCOUNT: int = 0
_ALWAYS_ON_HOOKS_INSTALLED: bool = False
_ALWAYS_ON_SAVED: dict[str, Any] = {}
_ORIG_RANDOM_FN = cast(Callable[[], float], _orig.orig_random_funcs["random"])


def record_always_on_sync(op_kind: SyncOpKind, resource_id: int, site_id: int = 0) -> None:
    """Record a sync operation on the active always-on CapsuleV2Recorder, if any."""
    rec = get_active_capsule_recorder()
    if rec is not None:
        rec.record_sync(op_kind, resource_id, site_id=site_id)


def _always_on_time() -> float:
    val = _orig.orig_time()
    rec = get_active_capsule_recorder()
    if rec is not None:
        rec.record_clock_rng(
            ClockRngKind.SYSTEM_CLOCK,
            value_u64=int(val * 1_000_000_000),
        )
    return val


def _always_on_monotonic() -> float:
    val = _orig.orig_monotonic()
    rec = get_active_capsule_recorder()
    if rec is not None:
        rec.record_clock_rng(
            ClockRngKind.NANO_TIME,
            value_u64=int(val * 1_000_000_000),
        )
    return val


def _always_on_random() -> float:
    val = _ORIG_RANDOM_FN()
    rec = get_active_capsule_recorder()
    if rec is not None:
        bits = struct.unpack("<Q", struct.pack("<d", float(val)))[0]
        rec.record_clock_rng(ClockRngKind.UNSEEDED_RNG, value_u64=bits)
    return val


def _always_on_getenv(key: str, default: Any = None) -> Any:
    val = _orig.orig_os_getenv(key, default)
    rec = get_active_capsule_recorder()
    if rec is not None and val is not None:
        rec.record_env_var(str(key), str(val))
    return val


def _always_on_open(file: Any, mode: str = "r", *args: Any, **kwargs: Any) -> Any:
    fh = _orig.orig_builtins_open(file, mode, *args, **kwargs)
    rec = get_active_capsule_recorder()
    if (
        rec is not None
        and isinstance(file, (str, os.PathLike))
        and isinstance(mode, str)
        and "w" not in mode
        and "a" not in mode
        and "x" not in mode
    ):
        try:
            rec.record_file_read(os.fspath(file))
        except Exception:
            pass
    return fh


class _AlwaysOnLock:
    """Lightweight Lock wrapper recording acquire/release on active CapsuleV2Recorder."""

    __slots__ = ("_lock",)

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()

    def acquire(self, blocking: bool = True, timeout: float = -1) -> bool:
        acquired = (
            self._lock.acquire(blocking)
            if timeout == -1
            else self._lock.acquire(blocking, timeout)
        )
        if acquired:
            record_always_on_sync(SyncOpKind.LOCK, id(self))
        return acquired

    def release(self) -> None:
        record_always_on_sync(SyncOpKind.UNLOCK, id(self))
        self._lock.release()

    def locked(self) -> bool:
        return self._lock.locked()

    def __enter__(self) -> bool:
        return self.acquire()

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self.release()


def _install_always_on_hooks() -> None:
    """Idempotently/refcountedly install lightweight always-on recording hooks."""
    global _ALWAYS_ON_HOOKS_REFCOUNT, _ALWAYS_ON_HOOKS_INSTALLED
    with _ALWAYS_ON_HOOKS_LOCK:
        if is_patched():
            return
        _ALWAYS_ON_HOOKS_REFCOUNT += 1
        if _ALWAYS_ON_HOOKS_INSTALLED:
            return
        _ALWAYS_ON_SAVED["time.time"] = time.time
        _ALWAYS_ON_SAVED["time.monotonic"] = time.monotonic
        _ALWAYS_ON_SAVED["random.random"] = random.random
        _ALWAYS_ON_SAVED["os.getenv"] = os.getenv
        _ALWAYS_ON_SAVED["builtins.open"] = builtins.open
        _ALWAYS_ON_SAVED["threading.Lock"] = threading.Lock

        time.time = _always_on_time
        time.monotonic = _always_on_monotonic
        random.random = _always_on_random
        os.getenv = _always_on_getenv
        builtins.open = _always_on_open
        threading.Lock = _AlwaysOnLock  # type: ignore[misc, assignment]
        _ALWAYS_ON_HOOKS_INSTALLED = True


def _uninstall_always_on_hooks() -> None:
    """Decrement refcount and restore exact pre-hook functions when not patched."""
    global _ALWAYS_ON_HOOKS_REFCOUNT, _ALWAYS_ON_HOOKS_INSTALLED
    with _ALWAYS_ON_HOOKS_LOCK:
        if _ALWAYS_ON_HOOKS_REFCOUNT > 0:
            _ALWAYS_ON_HOOKS_REFCOUNT -= 1
        if _ALWAYS_ON_HOOKS_REFCOUNT > 0:
            return
        if not _ALWAYS_ON_HOOKS_INSTALLED:
            return
        if not is_patched():
            time.time = _ALWAYS_ON_SAVED.get("time.time", _orig.orig_time)
            time.monotonic = _ALWAYS_ON_SAVED.get("time.monotonic", _orig.orig_monotonic)
            random.random = _ALWAYS_ON_SAVED.get("random.random", _ORIG_RANDOM_FN)
            os.getenv = _ALWAYS_ON_SAVED.get("os.getenv", _orig.orig_os_getenv)
            builtins.open = _ALWAYS_ON_SAVED.get("builtins.open", _orig.orig_builtins_open)
            threading.Lock = _ALWAYS_ON_SAVED.get("threading.Lock", _orig.orig_Lock)  # type: ignore[misc, assignment]
        _ALWAYS_ON_SAVED.clear()
        _ALWAYS_ON_HOOKS_INSTALLED = False


def _reapply_always_on_hooks_if_active() -> None:
    with _ALWAYS_ON_HOOKS_LOCK:
        if not _ALWAYS_ON_HOOKS_INSTALLED or is_patched():
            return
        time.time = _always_on_time
        time.monotonic = _always_on_monotonic
        random.random = _always_on_random
        os.getenv = _always_on_getenv
        builtins.open = _always_on_open
        threading.Lock = _AlwaysOnLock  # type: ignore[misc, assignment]


_PLUGIN_PATCHES_LOCK = _orig.orig_Lock()
_PLUGIN_EARLY_PENDING_OWNERSHIP: bool = False
_PLUGIN_EARLY_OWNER_CONFIG_REF: weakref.ref[Any] | None = None


def _set_early_owner_ref(config: pytest.Config | None) -> None:
    global _PLUGIN_EARLY_OWNER_CONFIG_REF
    if config is None:
        _PLUGIN_EARLY_OWNER_CONFIG_REF = None
        return
    try:
        _PLUGIN_EARLY_OWNER_CONFIG_REF = weakref.ref(config)
    except TypeError:
        _PLUGIN_EARLY_OWNER_CONFIG_REF = None


def _register_plugin_patch_cleanup(config: pytest.Config | None) -> None:
    if config is None or getattr(config, "_rewind_patch_cleanup_registered", False):
        return
    add_cleanup = getattr(config, "add_cleanup", None)
    if callable(add_cleanup):
        setattr(config, "_rewind_patch_cleanup_registered", True)
        add_cleanup(lambda cfg=config: _release_plugin_owned_patches(cfg))


def _release_plugin_owned_patches(config: pytest.Config | None) -> None:
    global _PLUGIN_EARLY_PENDING_OWNERSHIP, _PLUGIN_EARLY_OWNER_CONFIG_REF
    with _PLUGIN_PATCHES_LOCK:
        owns_patches = False
        if config is not None:
            owns_patches = bool(getattr(config, "_rewind_plugin_owns_patches", False))
            try:
                delattr(config, "_rewind_plugin_owns_patches")
            except AttributeError:
                pass
        early_owner = (
            _PLUGIN_EARLY_OWNER_CONFIG_REF()
            if _PLUGIN_EARLY_OWNER_CONFIG_REF is not None
            else None
        )
        if _PLUGIN_EARLY_PENDING_OWNERSHIP and (
            config is None or early_owner is None or early_owner is config
        ):
            _PLUGIN_EARLY_PENDING_OWNERSHIP = False
            _PLUGIN_EARLY_OWNER_CONFIG_REF = None
            owns_patches = True
        if owns_patches and is_patched() and get_active_scheduler() is None:
            uninstall_patches()


def _clear_pending_early_owner_locked(new_config: pytest.Config | None) -> None:
    global _PLUGIN_EARLY_PENDING_OWNERSHIP, _PLUGIN_EARLY_OWNER_CONFIG_REF
    early_owner = (
        _PLUGIN_EARLY_OWNER_CONFIG_REF()
        if _PLUGIN_EARLY_OWNER_CONFIG_REF is not None
        else None
    )
    if early_owner is not None and early_owner is not new_config:
        try:
            delattr(early_owner, "_rewind_plugin_owns_patches")
        except AttributeError:
            pass
    _PLUGIN_EARLY_PENDING_OWNERSHIP = False
    _PLUGIN_EARLY_OWNER_CONFIG_REF = None
    if new_config is not None:
        setattr(new_config, "_rewind_plugin_owns_patches", True)


def _claim_early_plugin_patch_ownership(config: pytest.Config | None) -> None:
    with _PLUGIN_PATCHES_LOCK:
        if _PLUGIN_EARLY_PENDING_OWNERSHIP:
            _clear_pending_early_owner_locked(config)
            _register_plugin_patch_cleanup(config)


def _install_plugin_global_patches(
    config: pytest.Config | None, *, from_early_hook: bool = False
) -> None:
    global _PLUGIN_EARLY_PENDING_OWNERSHIP
    with _PLUGIN_PATCHES_LOCK:
        if _PLUGIN_EARLY_PENDING_OWNERSHIP:
            _clear_pending_early_owner_locked(config)
            if not is_patched():
                install_patches()
            if from_early_hook:
                _PLUGIN_EARLY_PENDING_OWNERSHIP = True
                _set_early_owner_ref(config)
            _register_plugin_patch_cleanup(config)
            return
        if config is not None and getattr(config, "_rewind_plugin_owns_patches", False):
            if not is_patched():
                install_patches()
            _register_plugin_patch_cleanup(config)
            return
        if is_patched():
            return
        install_patches()
        if config is not None:
            setattr(config, "_rewind_plugin_owns_patches", True)
        if from_early_hook:
            _PLUGIN_EARLY_PENDING_OWNERSHIP = True
            _set_early_owner_ref(config)
        _register_plugin_patch_cleanup(config)


@pytest.hookimpl(tryfirst=True)
def pytest_load_initial_conftests(
    early_config: pytest.Config, parser: pytest.Parser, args: list[str]
) -> None:
    if is_multiprocessing_child():
        return
    if any(
        a == "--rewind"
        or any(a.startswith(p) for p in _PATCH_TRIGGER_PREFIXES)
        or any(a.startswith(p) for p in _SOTA_CLI_OPTIONS)
        for a in args
    ):
        _install_plugin_global_patches(early_config, from_early_hook=True)


def pytest_configure(config: pytest.Config) -> None:
    if is_multiprocessing_child():
        return
    _claim_early_plugin_patch_ownership(config)
    config.addinivalue_line(
        "markers",
        "rewind(seeds=20, seed=0, strategy='pct', depth=3, max_steps=100000): run test under rewindpy scheduler",
    )
    preset = config.getoption("--rewind-clock-epoch-preset")
    if preset is not None and str(preset).strip():
        try:
            resolve_clock_epoch_preset(preset)
        except ValueError as exc:
            raise pytest.UsageError(str(exc)) from exc
    horizon = config.getoption("--rewind-pct-horizon")
    if horizon is not None and int(horizon) < 1:
        raise pytest.UsageError(f"--rewind-pct-horizon must be >= 1, got {horizon}")
    for nonneg_opt in ("--rewind-step-cost-ns", "--rewind-sleep-jitter-pct"):
        nonneg_val = config.getoption(nonneg_opt)
        if nonneg_val is not None and int(nonneg_val) < 0:
            raise pytest.UsageError(f"{nonneg_opt} must be >= 0, got {nonneg_val}")
    if config.getoption("--rewind") or any(config.getoption(opt) for opt in _PATCH_TRIGGER_PREFIXES):
        _install_plugin_global_patches(config)

    always_on_enabled = _is_always_on_enabled(config)
    if always_on_enabled:
        setattr(config, "_rewind_always_on_recorder", CapsuleV2Recorder())

    if any(bool(config.getoption(opt)) for opt in _SOTA_CLI_OPTIONS):
        detect_async_leaks = bool(config.getoption("--rewind-detect-async-leaks"))
        sota_kwargs: dict[str, Any] = {
            "sql_row_shuffle": bool(config.getoption("--rewind-sql-row-shuffle")),
            "detect_fs_case_mismatch": bool(config.getoption("--rewind-detect-fs-case-mismatch")),
            "tz_chaos": bool(config.getoption("--rewind-tz-chaos")),
            "locale_chaos": bool(config.getoption("--rewind-locale-chaos")),
            "fs_chaos": bool(config.getoption("--rewind-fs-chaos")),
            "dns_chaos": bool(config.getoption("--rewind-dns-chaos")),
            "net_record": bool(config.getoption("--rewind-net-record")),
            "net_replay": bool(config.getoption("--rewind-net-replay")),
            "detect_async_leaks": detect_async_leaks,
        }
        cli_seed = config.getoption("--rewind-seed")
        if cli_seed is not None:
            sota_kwargs["seed"] = int(cli_seed)
        cfg = SotaRuntimeConfig(**sota_kwargs)
        set_sota_config(cfg)
        setattr(config, "_rewind_sota_configured", True)
        _install_plugin_global_patches(config)
        if detect_async_leaks:
            install_sota_async_hooks()
            setattr(config, "_rewind_sota_async_hooks", True)

    if always_on_enabled:
        _install_always_on_hooks()


def pytest_unconfigure(config: pytest.Config) -> None:
    if is_multiprocessing_child():
        return
    if getattr(config, "_rewind_always_on_recorder", None) is not None:
        _uninstall_always_on_hooks()
        set_active_capsule_recorder(None)
        try:
            delattr(config, "_rewind_always_on_recorder")
        except AttributeError:
            pass
    if getattr(config, "_rewind_sota_async_hooks", False):
        uninstall_sota_async_hooks()
        try:
            delattr(config, "_rewind_sota_async_hooks")
        except AttributeError:
            pass
    if getattr(config, "_rewind_sota_configured", False):
        reset_sota_detectors()
        set_sota_config(None)
        try:
            delattr(config, "_rewind_sota_configured")
        except AttributeError:
            pass
    _release_plugin_owned_patches(config)


def pytest_collection_modifyitems(
    session: pytest.Session, config: pytest.Config, items: list[pytest.Item]
) -> None:
    if is_multiprocessing_child():
        return
    seed_val = config.getoption("--rewind-test-order-seed")
    if seed_val is None:
        env_seed = os.environ.get("REWIND_TEST_ORDER_SEED")
        if env_seed is not None and env_seed.strip():
            seed_val = int(env_seed)
    if seed_val is None:
        sched = get_active_scheduler()
        if sched is not None and sched.test_order_seed is not None:
            seed_val = sched.test_order_seed
    if seed_val is None:
        return
    items.sort(key=lambda it: it.nodeid)
    if len(items) > 1:
        rng = SplitMix64(int(seed_val) ^ TEST_ORDER_SEED_MASK)
        for i in range(len(items) - 1, 0, -1):
            j = rng.next_bound(i + 1)
            items[i], items[j] = items[j], items[i]


def _extract_rewind_options(item: pytest.Item) -> dict[str, Any] | None:
    config = item.config
    cli_detect = bool(config.getoption("--rewind-detect-external-io"))
    cli_fail = bool(config.getoption("--rewind-fail-on-external-io"))
    cli_faults = _parse_fault_inject(config.getoption("--rewind-fault-inject"))
    cli_clock_chaos = bool(config.getoption("--rewind-clock-chaos"))
    cli_epoch_preset = config.getoption("--rewind-clock-epoch-preset")
    cli_listdir_shuffle = bool(config.getoption("--rewind-listdir-shuffle"))
    cli_hermetic_fs = bool(config.getoption("--rewind-hermetic-fs"))
    cli_fail_unhermetic_fs = bool(config.getoption("--rewind-fail-on-unhermetic-fs"))
    cli_gc_chaos = bool(config.getoption("--rewind-gc-chaos"))
    cli_test_order_seed = config.getoption("--rewind-test-order-seed")
    cli_check_state_leak = bool(config.getoption("--rewind-check-state-leak"))
    cli_detect_subprocess = bool(config.getoption("--rewind-detect-subprocess"))
    cli_detect_lock_cycles = bool(config.getoption("--rewind-detect-lock-cycles"))
    cli_detect_races = bool(config.getoption("--rewind-detect-races"))
    cli_check_resource_leaks = bool(config.getoption("--rewind-check-resource-leaks"))
    cli_cancel_chaos = bool(config.getoption("--rewind-cancel-chaos"))
    cli_seed_entropy = bool(config.getoption("--rewind-seed-entropy"))
    cli_pct_horizon = config.getoption("--rewind-pct-horizon")
    cli_conflict_sites = _parse_conflict_sites(config.getoption("--rewind-conflict-site"))
    cli_spurious_wakeups = bool(config.getoption("--rewind-spurious-wakeups"))
    cli_timeout_chaos = bool(config.getoption("--rewind-timeout-chaos"))
    cli_stale_reads = bool(config.getoption("--rewind-stale-reads"))
    cli_interrupt_chaos = bool(config.getoption("--rewind-interrupt-chaos"))
    cli_collection_shuffle = bool(config.getoption("--rewind-collection-shuffle"))
    cli_check_static_mutation = bool(config.getoption("--rewind-check-static-mutation"))
    cli_detect_port_leaks = bool(config.getoption("--rewind-detect-port-leaks"))
    cli_detect_check_then_act = bool(config.getoption("--rewind-detect-check-then-act"))
    cli_detect_fragile_asserts = bool(config.getoption("--rewind-detect-fragile-asserts"))
    cli_check_temp_collisions = bool(config.getoption("--rewind-check-temp-collisions"))
    cli_no_manifest = bool(config.getoption("--rewind-no-manifest"))
    cli_step_cost_ns = config.getoption("--rewind-step-cost-ns")
    cli_sleep_jitter_pct = config.getoption("--rewind-sleep-jitter-pct")
    cli_fail_on_unmanaged = bool(config.getoption("--rewind-fail-on-unmanaged"))
    cli_sql_row_shuffle = bool(config.getoption("--rewind-sql-row-shuffle"))
    cli_detect_fs_case_mismatch = bool(config.getoption("--rewind-detect-fs-case-mismatch"))
    cli_tz_chaos = bool(config.getoption("--rewind-tz-chaos"))
    cli_locale_chaos = bool(config.getoption("--rewind-locale-chaos"))
    cli_fs_chaos = bool(config.getoption("--rewind-fs-chaos"))
    cli_dns_chaos = bool(config.getoption("--rewind-dns-chaos"))
    cli_net_record = bool(config.getoption("--rewind-net-record"))
    cli_net_replay = bool(config.getoption("--rewind-net-replay"))
    cli_detect_async_leaks = bool(config.getoption("--rewind-detect-async-leaks"))
    cli_enabled = bool(
        config.getoption("--rewind")
        or cli_detect
        or cli_fail
        or cli_faults
        or cli_clock_chaos
        or (cli_epoch_preset is not None and str(cli_epoch_preset).strip())
        or cli_listdir_shuffle
        or cli_hermetic_fs
        or cli_fail_unhermetic_fs
        or cli_gc_chaos
        or cli_detect_subprocess
        or cli_detect_lock_cycles
        or cli_detect_races
        or cli_check_resource_leaks
        or cli_cancel_chaos
        or cli_seed_entropy
        or cli_spurious_wakeups
        or cli_timeout_chaos
        or cli_collection_shuffle
        or cli_detect_port_leaks
        or cli_detect_check_then_act
        or cli_detect_fragile_asserts
        or cli_check_temp_collisions
        or cli_sql_row_shuffle
        or cli_detect_fs_case_mismatch
        or cli_tz_chaos
        or cli_locale_chaos
        or cli_fs_chaos
        or cli_dns_chaos
        or cli_net_record
        or cli_net_replay
        or cli_detect_async_leaks
    )
    marker = item.get_closest_marker("rewind")
    dec_cfg = getattr(item.obj, "_rewind_config", None) if hasattr(item, "obj") else None

    if not cli_enabled and marker is None and dec_cfg is None:
        return None

    opts: dict[str, Any] = {
        "seed": 0,
        "seeds": 20,
        "strategy": config.getoption("--rewind-strategy") or "pct",
        "depth": int(config.getoption("--rewind-depth") or 3),
        "max_steps": int(config.getoption("--rewind-max-steps") or 100_000),
        "preempt_on": config.getoption("--rewind-preempt-on") or "shared-op",
        "timeout_virtual_ns": 30_000_000_000,
        "detect_external_io": False,
        "fail_on_external_io": False,
        "fault_inject": [],
        "clock_chaos": False,
        "clock_epoch_preset": None,
        "listdir_shuffle": False,
        "hermetic_fs": False,
        "fail_on_unhermetic_fs": False,
        "gc_chaos": False,
        "test_order_seed": None,
        "check_state_leak": False,
        "detect_subprocess": False,
        "detect_lock_cycles": False,
        "detect_races": False,
        "check_resource_leaks": False,
        "cancel_chaos": False,
        "seed_entropy": False,
        "pct_horizon": None,
        "conflict_sites": [],
        "spurious_wakeups": False,
        "stale_reads": False,
        "timeout_chaos": False,
        "interrupt_chaos": False,
        "collection_shuffle": False,
        "check_static_mutation": False,
        "detect_port_leaks": False,
        "detect_check_then_act": False,
        "detect_fragile_asserts": False,
        "detect_temp_collisions": False,
        "first_concurrent_step": None,
        "last_concurrent_step": None,
        "record_manifest": True,
        "step_cost_ns": None,
        "sleep_jitter_pct": None,
        "fail_on_unmanaged": False,
        "sql_row_shuffle": False,
        "detect_fs_case_mismatch": False,
        "tz_chaos": False,
        "locale_chaos": False,
        "fs_chaos": False,
        "dns_chaos": False,
        "net_record": False,
        "net_replay": False,
        "detect_async_leaks": False,
    }

    opt_keys = (
        "seed",
        "seeds",
        "strategy",
        "depth",
        "max_steps",
        "preempt_on",
        "timeout_virtual_ns",
        "detect_external_io",
        "fail_on_external_io",
        "fault_inject",
        "clock_chaos",
        "clock_epoch_preset",
        "listdir_shuffle",
        "hermetic_fs",
        "fail_on_unhermetic_fs",
        "gc_chaos",
        "test_order_seed",
        "check_state_leak",
        "detect_subprocess",
        "detect_lock_cycles",
        "detect_races",
        "check_resource_leaks",
        "cancel_chaos",
        "seed_entropy",
        "pct_horizon",
        "conflict_sites",
        "spurious_wakeups",
        "stale_reads",
        "timeout_chaos",
        "interrupt_chaos",
        "collection_shuffle",
        "check_static_mutation",
        "detect_port_leaks",
        "detect_check_then_act",
        "detect_fragile_asserts",
        "detect_temp_collisions",
        "first_concurrent_step",
        "last_concurrent_step",
        "record_manifest",
        "step_cost_ns",
        "sleep_jitter_pct",
        "fail_on_unmanaged",
        "sql_row_shuffle",
        "detect_fs_case_mismatch",
        "tz_chaos",
        "locale_chaos",
        "fs_chaos",
        "dns_chaos",
        "net_record",
        "net_replay",
        "detect_async_leaks",
    )

    obj = getattr(item, "obj", None)
    has_explicit_dec_seeds = bool(
        isinstance(dec_cfg, dict)
        and "seeds" in dec_cfg
        and dec_cfg["seeds"] is not None
        and getattr(obj, "_rewind_explicit_seeds", True)
    )
    has_explicit_marker_seeds = bool(
        marker is not None
        and "seeds" in marker.kwargs
        and marker.kwargs["seeds"] is not None
    )

    if isinstance(dec_cfg, dict):
        for k in opt_keys:
            if k in dec_cfg and dec_cfg[k] is not None:
                opts[k] = dec_cfg[k]

    if marker is not None:
        for k in opt_keys:
            if k in marker.kwargs and marker.kwargs[k] is not None:
                opts[k] = marker.kwargs[k]

    if cli_detect:
        opts["detect_external_io"] = True
    if cli_fail:
        opts["fail_on_external_io"] = True
    if cli_faults:
        opts["fault_inject"] = cli_faults
    else:
        opts["fault_inject"] = _parse_fault_inject(opts["fault_inject"])

    if cli_clock_chaos:
        opts["clock_chaos"] = True
    if cli_epoch_preset is not None and str(cli_epoch_preset).strip():
        opts["clock_epoch_preset"] = str(cli_epoch_preset).strip()
    if cli_listdir_shuffle:
        opts["listdir_shuffle"] = True
    if cli_hermetic_fs:
        opts["hermetic_fs"] = True
    if cli_fail_unhermetic_fs:
        opts["fail_on_unhermetic_fs"] = True
    if cli_gc_chaos:
        opts["gc_chaos"] = True
    if cli_test_order_seed is not None:
        opts["test_order_seed"] = int(cli_test_order_seed)
    if cli_check_state_leak:
        opts["check_state_leak"] = True
    if cli_detect_subprocess:
        opts["detect_subprocess"] = True
    if cli_detect_lock_cycles:
        opts["detect_lock_cycles"] = True
    if cli_detect_races:
        opts["detect_races"] = True
    if cli_check_resource_leaks:
        opts["check_resource_leaks"] = True
    if cli_cancel_chaos:
        opts["cancel_chaos"] = True
    if cli_seed_entropy:
        opts["seed_entropy"] = True
    if cli_pct_horizon is not None:
        opts["pct_horizon"] = int(cli_pct_horizon)
    if opts["pct_horizon"] is not None:
        opts["pct_horizon"] = int(opts["pct_horizon"])
        if opts["pct_horizon"] < 1:
            raise pytest.UsageError(f"--rewind-pct-horizon must be >= 1, got {opts['pct_horizon']}")
    if cli_conflict_sites:
        opts["conflict_sites"] = cli_conflict_sites
    else:
        opts["conflict_sites"] = _parse_conflict_sites(opts["conflict_sites"])
    if cli_spurious_wakeups:
        opts["spurious_wakeups"] = True
    if cli_timeout_chaos:
        opts["timeout_chaos"] = True
    if cli_stale_reads:
        opts["stale_reads"] = True
    if cli_interrupt_chaos:
        opts["interrupt_chaos"] = True
    if cli_collection_shuffle:
        opts["collection_shuffle"] = True
    if cli_check_static_mutation:
        opts["check_static_mutation"] = True
    if cli_detect_port_leaks:
        opts["detect_port_leaks"] = True
    if cli_detect_check_then_act:
        opts["detect_check_then_act"] = True
    if cli_detect_fragile_asserts:
        opts["detect_fragile_asserts"] = True
    if cli_check_temp_collisions:
        opts["detect_temp_collisions"] = True
    if cli_no_manifest:
        opts["record_manifest"] = False
    opts["record_manifest"] = bool(opts["record_manifest"])
    if cli_step_cost_ns is not None:
        opts["step_cost_ns"] = int(cli_step_cost_ns)
    if cli_sleep_jitter_pct is not None:
        opts["sleep_jitter_pct"] = int(cli_sleep_jitter_pct)
    if cli_fail_on_unmanaged:
        opts["fail_on_unmanaged"] = True
    opts["fail_on_unmanaged"] = bool(opts["fail_on_unmanaged"])
    if cli_sql_row_shuffle:
        opts["sql_row_shuffle"] = True
    if cli_detect_fs_case_mismatch:
        opts["detect_fs_case_mismatch"] = True
    if cli_tz_chaos:
        opts["tz_chaos"] = True
    if cli_locale_chaos:
        opts["locale_chaos"] = True
    if cli_fs_chaos:
        opts["fs_chaos"] = True
    if cli_dns_chaos:
        opts["dns_chaos"] = True
    if cli_net_record:
        opts["net_record"] = True
    if cli_net_replay:
        opts["net_replay"] = True
    if cli_detect_async_leaks:
        opts["detect_async_leaks"] = True
    for nonneg_key, cli_flag in (
        ("step_cost_ns", "--rewind-step-cost-ns"),
        ("sleep_jitter_pct", "--rewind-sleep-jitter-pct"),
    ):
        if opts[nonneg_key] is not None:
            opts[nonneg_key] = int(opts[nonneg_key])
            if opts[nonneg_key] < 0:
                raise pytest.UsageError(f"{cli_flag} must be >= 0, got {opts[nonneg_key]}")
    for step_key in ("first_concurrent_step", "last_concurrent_step"):
        if opts[step_key] is not None:
            opts[step_key] = int(opts[step_key])
            if opts[step_key] < 0:
                raise pytest.UsageError(f"{step_key} must be >= 0, got {opts[step_key]}")

    cli_seed = config.getoption("--rewind-seed")
    cli_seeds = config.getoption("--rewind-seeds")
    if cli_seed is not None:
        opts["seed"] = int(cli_seed)
        if (
            cli_seeds is None
            and not has_explicit_marker_seeds
            and not has_explicit_dec_seeds
        ):
            opts["seeds"] = 1
    if cli_seeds is not None:
        opts["seeds"] = int(cli_seeds)

    norm_strategy = str(opts["strategy"] or "pct").strip().lower() or "pct"
    if norm_strategy not in VALID_STRATEGIES:
        raise pytest.UsageError(
            f"Invalid strategy {norm_strategy!r}; expected one of {', '.join(VALID_STRATEGIES)}"
        )
    opts["strategy"] = norm_strategy

    try:
        opts["preempt_on"] = normalize_preempt_on(opts["preempt_on"])
    except ValueError as exc:
        raise pytest.UsageError(str(exc)) from exc

    return opts


def _is_check_flag_enabled(
    item: pytest.Item,
    cli_option: str,
    env_var: str,
    sched_attr: str,
    opt_key: str,
) -> bool:
    if item.config.getoption(cli_option):
        return True
    env_flag = os.environ.get(env_var, "").strip().lower()
    if env_flag in ("1", "true", "yes"):
        return True
    sched = get_active_scheduler()
    if sched is not None and getattr(sched, sched_attr, False):
        return True
    opts = _extract_rewind_options(item)
    return bool(opts is not None and opts.get(opt_key))


def _is_state_leak_check_enabled(item: pytest.Item) -> bool:
    return _is_check_flag_enabled(
        item,
        "--rewind-check-state-leak",
        "REWIND_CHECK_STATE_LEAK",
        "check_state_leak",
        "check_state_leak",
    )


def _is_static_mutation_check_enabled(item: pytest.Item) -> bool:
    return _is_check_flag_enabled(
        item,
        "--rewind-check-static-mutation",
        "REWIND_CHECK_STATIC_MUTATION",
        "check_static_mutation",
        "check_static_mutation",
    )


def _static_snapshot_roots(item: pytest.Item) -> tuple[str | None, tuple[str, ...]]:
    rootpath = getattr(item.config, "rootpath", None)
    project_root = str(rootpath) if rootpath is not None else None
    extra_roots: list[str] = []
    sched = get_active_scheduler()
    if sched is not None and sched.project_root:
        if project_root is None:
            project_root = str(sched.project_root)
        else:
            extra_roots.append(str(sched.project_root))
    item_path = getattr(item, "path", None)
    if item_path is not None:
        extra_roots.append(str(item_path.parent))
    return project_root, tuple(dict.fromkeys(extra_roots))


def _emit_static_mutation(sched: Any, res: str, detail: str) -> None:
    emit_fn = getattr(sched, "emit_static_mutation", None)
    if callable(emit_fn):
        emit_fn(res=res, detail=detail)
        return
    with sched._sched_lock:
        if getattr(sched, "_abort_requested", False) or getattr(sched, "_finished", False):
            return
        caller = sched.get_managed_thread()
        tid_name = caller.name if caller is not None else "T0"
        eff_loc = caller.loc if caller is not None else ""
        sched.event_writer.emit(
            step=sched.current_step,
            t=sched.virtual_time_ns,
            tid=tid_name,
            kind="STEP",
            op="diag.static_mutation",
            loc=eff_loc,
            res=res,
            detail=detail,
        )


@pytest.hookimpl(tryfirst=True)
def pytest_runtest_setup(item: pytest.Item) -> None:
    if is_multiprocessing_child():
        return
    if get_active_scheduler() is None and _extract_rewind_options(item) is not None:
        was_patched = is_patched()
        setattr(item, "_rewind_setup_was_patched", was_patched)
        if not was_patched:
            install_patches()
    if _is_state_leak_check_enabled(item):
        snap = capture_state_snapshot(exclude_tz=(get_active_scheduler() is not None))
        setattr(item, "_rewind_state_snapshot", snap)
    if _is_static_mutation_check_enabled(item):
        proj_root, extra_roots = _static_snapshot_roots(item)
        static_snap = capture_static_mutation_snapshot(proj_root, extra_roots=extra_roots)
        setattr(item, "_rewind_static_snapshot", static_snap)
    recorder = getattr(item.config, "_rewind_always_on_recorder", None)
    if recorder is not None:
        cap_path = _capsule_path_for_item(item)
        recorder.begin_test(
            item.nodeid,
            output_path=cap_path,
            rootpath=getattr(item.config, "rootpath", None),
        )
        set_active_capsule_recorder(recorder)
        setattr(item, "_rewind_always_on_failed", False)


@pytest.hookimpl(hookwrapper=True, tryfirst=True)
def pytest_runtest_makereport(item: pytest.Item, call: pytest.CallInfo[Any]) -> Any:
    outcome = yield
    rep = outcome.get_result()
    if is_multiprocessing_child():
        return
    recorder = getattr(item.config, "_rewind_always_on_recorder", None)
    if recorder is None:
        return
    rootpath = getattr(item.config, "rootpath", None)
    if rep.when in ("setup", "call") and rep.failed:
        exc_class, exc_msg, stack_frames = _extract_exc_info(call, rootpath=rootpath)
        recorder.freeze_on_failure(
            target_id=item.nodeid,
            exception_class=exc_class,
            message=exc_msg,
            stack_frames=stack_frames,
            frozen_before_teardown=True,
            sample_threads=True,
        )
        recorder.flush_frozen()
        setattr(item, "_rewind_always_on_failed", True)
    elif rep.when == "teardown":
        if rep.failed and not getattr(item, "_rewind_always_on_failed", False):
            exc_class, exc_msg, stack_frames = _extract_exc_info(call, rootpath=rootpath)
            recorder.freeze_on_failure(
                target_id=item.nodeid,
                exception_class=exc_class,
                message=exc_msg,
                stack_frames=stack_frames,
                frozen_before_teardown=False,
                sample_threads=True,
            )
            recorder.flush_frozen()
        elif not getattr(item, "_rewind_always_on_failed", False):
            recorder.reset_on_pass(
                target_id=item.nodeid,
                stale_capsule_path=_capsule_path_for_item(item),
            )
        set_active_capsule_recorder(None)


@pytest.hookimpl(wrapper=True, trylast=True)
def pytest_runtest_teardown(item: pytest.Item) -> Any:
    if is_multiprocessing_child():
        res = yield
        return res
    snap = getattr(item, "_rewind_state_snapshot", None)
    static_snap = getattr(item, "_rewind_static_snapshot", None)
    setup_was_patched = getattr(item, "_rewind_setup_was_patched", None)
    try:
        try:
            res = yield
        except BaseException as yield_exc:
            teardown_exc = getattr(item, "_rewind_teardown_exc", None)
            if teardown_exc is not None:
                base_exc_group = getattr(builtins, "BaseExceptionGroup", None)
                if base_exc_group is not None:
                    raise base_exc_group(
                        "errors during test teardown",
                        [teardown_exc, yield_exc],
                    ) from None
                raise teardown_exc from yield_exc
            raise
        teardown_exc = getattr(item, "_rewind_teardown_exc", None)
        if teardown_exc is not None:
            raise teardown_exc
        sched = get_active_scheduler()
        if snap is not None:
            if sched is not None and not getattr(sched, "_abort_requested", False):
                # Give exiting pool workers (e.g. asyncio's default ThreadPoolExecutor after
                # loop.close() -> executor.shutdown(wait=False)) a few cooperative turns to exit
                # before diffing leaked_threads.
                for _ in range(16):
                    if sched.live_thread_count <= len(snap.live_managed_tids):
                        break
                    try:
                        sched.yield_point(op="teardown.drain", loc="", res="")
                    except Exception:
                        break
            after = capture_state_snapshot(exclude_tz=(sched is not None))
            ignore_roots: list[str] = []
            rootpath = getattr(item.config, "rootpath", None)
            if rootpath is not None:
                ignore_roots.append(str(rootpath))
            item_path = getattr(item, "path", None)
            if item_path is not None:
                ignore_roots.append(str(item_path.parent))
            diff_str = diff_state_snapshots(snap, after, ignore_sys_path_roots=tuple(ignore_roots))
            if diff_str:
                if sched is not None:
                    sched.emit_state_leak(res=item.nodeid, detail=diff_str)
                raise AssertionError(f"[rewindpy] State leak detected after {item.nodeid}: {diff_str}")
        if static_snap is not None:
            proj_root, extra_roots = _static_snapshot_roots(item)
            after_static = capture_static_mutation_snapshot(proj_root, extra_roots=extra_roots)
            mutations = diff_static_mutation_snapshots(
                static_snap,
                after_static,
                polluter_name=item.nodeid,
            )
            if mutations:
                detail = "; ".join(mutations)
                if sched is not None:
                    _emit_static_mutation(sched, res=item.nodeid, detail=detail)
                raise AssertionError(f"[rewindpy] Static mutation detected: {detail}")
        return res
    finally:
        for attr in (
            "_rewind_state_snapshot",
            "_rewind_static_snapshot",
            "_rewind_setup_was_patched",
            "_rewind_teardown_exc",
        ):
            try:
                delattr(item, attr)
            except AttributeError:
                pass
        if setup_was_patched is False and get_active_scheduler() is None:
            uninstall_patches()
            _reapply_always_on_hooks_if_active()


def _sanitize_run_dir_component(name: str) -> str:
    safe = re.sub(r"[\/\\:\s]|\.{2,}", "_", name).strip(".")
    safe = safe.encode("utf-8")[:180].decode("utf-8", "ignore")
    if safe != name or not safe:
        return f"{safe or 'test'}-{hashlib.sha256(name.encode()).hexdigest()[:12]}"
    return safe


def _reset_function_fixtures(item: pytest.Item) -> bool:
    try:
        from _pytest.tmpdir import tmppath_result_key
    except Exception:
        tmppath_result_key = None  # type: ignore[assignment]
    saved_tmppath = (
        dict(item.stash[tmppath_result_key])
        if tmppath_result_key is not None and tmppath_result_key in item.stash
        else None
    )
    state = getattr(item.session, "_setupstate", None)
    managed = hasattr(state, "teardown_exact") and hasattr(state, "setup")
    try:
        if managed:
            # Keep shared class/module/session fixtures alive.
            state.teardown_exact(item.parent)
        else:
            item.teardown()
    except BaseException as exc:
        if isinstance(exc, (KeyboardInterrupt, SystemExit, pytest.exit.Exception)):
            raise
        # Defer intermediate fixture teardown failure to pytest's teardown phase
        # so call-phase xfail matching cannot swallow it and mask strict XPASS.
        setattr(item, "_rewind_teardown_exc", exc)
        return False
    if (
        isinstance(item, pytest.Function)
        and isinstance(item.parent, pytest.Class)
        and not getattr(item, "_ALLOW_MARKERS", True)
        and hasattr(item.parent.obj, item.originalname)
    ):
        # Construct a fresh class instance per seed so self.* state cannot leak across seeds.
        item.__dict__.pop("_instance", None)
        item._obj = None
    init_request = getattr(item, "_initrequest", None)
    if init_request:
        init_request()
    elif hasattr(item, "funcargs"):
        item.funcargs.clear()
    try:
        if managed:
            state.setup(item)
        else:
            item.setup()
    except BaseException as exc:
        if isinstance(exc, (KeyboardInterrupt, SystemExit, pytest.exit.Exception)):
            raise
        setattr(item, "_rewind_teardown_exc", exc)
        return False
    if tmppath_result_key is not None and saved_tmppath is not None:
        item.stash.setdefault(tmppath_result_key, dict(saved_tmppath))
    return True


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_call(item: pytest.Item) -> Any:
    if not is_multiprocessing_child():
        mark_active_target_reached(item.nodeid)
    # Do not nest if already running inside a RewindSession (e.g. worker.py delegation)
    if is_multiprocessing_child() or get_active_scheduler() is not None:
        yield
        return

    opts = _extract_rewind_options(item)
    if opts is None:
        yield
        return

    # Replace item.runtest with multi-seed RewindSession execution
    orig_runtest = item.runtest
    root_path = Path(str(item.config.rootpath))
    store_opt = item.config.getoption("--rewind-store")

    def _rewind_runtest() -> None:
        was_patched = is_patched()
        install_patches()
        try:
            try:
                delattr(item, "_rewind_teardown_exc")
            except AttributeError:
                pass
            base_seed = int(opts["seed"])
            num_seeds = max(1, int(opts["seeds"]))
            for offset in range(num_seeds):
                seed = base_seed + offset
                if offset:
                    if not _reset_function_fixtures(item):
                        break
                run = contextvars.copy_context().run
                if store_opt:
                    run_key = getattr(item, "nodeid", None) or item.name
                    run_dir = Path(store_opt) / f"{_sanitize_run_dir_component(run_key)}-seed-{seed}"
                    run(_run_single_seed, item, orig_runtest, run_dir, root_path, opts, seed)
                else:
                    with tempfile.TemporaryDirectory(prefix="rewindpy-pytest-") as tmp:
                        run(_run_single_seed, item, orig_runtest, Path(tmp), root_path, opts, seed)
        finally:
            if not was_patched:
                uninstall_patches()
                _reapply_always_on_hooks_if_active()

    item.runtest = _rewind_runtest  # type: ignore[method-assign]
    try:
        yield
    finally:
        item.runtest = orig_runtest  # type: ignore[method-assign]


def _run_single_seed(
    item: pytest.Item,
    orig_runtest: Any,
    run_dir: Path,
    root_path: Path,
    opts: dict[str, Any],
    seed: int,
) -> None:
    outcome_exc: list[BaseException] = []
    body_exc: list[BaseException] = []

    def _wrapped_runtest() -> None:
        mark_active_target_reached(item.nodeid)
        try:
            orig_runtest()
        except (pytest.skip.Exception, pytest.xfail.Exception, pytest.exit.Exception) as exc:
            outcome_exc.append(exc)
            raise
        except RewindAbortError:
            raise
        except BaseException as exc:
            body_exc.append(exc)
            raise

    tracker = getattr(item.session, "_rewind_temp_tracker", None)
    if tracker is None:
        tracker = TempPathTracker()
        setattr(item.session, "_rewind_temp_tracker", tracker)
    detect_temp_collisions = bool(
        opts["detect_temp_collisions"]
        or item.config.getoption("--rewind")
        or item.config.getoption("--rewind-hermetic-fs")
        or item.config.getoption("--rewind-check-state-leak")
    )

    detect_async_leaks = bool(opts.get("detect_async_leaks", False))
    session = RewindSession(
        run_dir=run_dir,
        mode="run",
        strategy=str(opts["strategy"]),
        seed=seed,
        depth=int(opts["depth"]),
        max_steps=int(opts["max_steps"]),
        timeout_virtual_ns=int(opts["timeout_virtual_ns"]),
        preempt_on=str(opts["preempt_on"]),
        include_paths=[root_path],
        project_root=root_path,
        exit_on_hang=False,
        suppress_exceptions=True,
        detect_external_io=bool(opts["detect_external_io"]),
        fail_on_external_io=bool(opts["fail_on_external_io"]),
        fault_inject=list(opts["fault_inject"]),
        clock_chaos=bool(opts["clock_chaos"]),
        clock_epoch_preset=opts["clock_epoch_preset"],
        listdir_shuffle=bool(opts["listdir_shuffle"]),
        hermetic_fs=bool(opts["hermetic_fs"]),
        fail_on_unhermetic_fs=bool(opts["fail_on_unhermetic_fs"]),
        gc_chaos=bool(opts["gc_chaos"]),
        test_order_seed=opts["test_order_seed"],
        check_state_leak=bool(opts["check_state_leak"]),
        detect_subprocess=bool(opts["detect_subprocess"]),
        detect_lock_cycles=bool(opts["detect_lock_cycles"]),
        detect_races=bool(opts["detect_races"]),
        check_resource_leaks=bool(opts["check_resource_leaks"]),
        cancel_chaos=bool(opts["cancel_chaos"]),
        seed_entropy=bool(opts["seed_entropy"]),
        pct_horizon=opts["pct_horizon"],
        conflict_sites=list(opts["conflict_sites"]),
        spurious_wakeups=bool(opts["spurious_wakeups"]),
        stale_reads=bool(opts["stale_reads"]),
        timeout_chaos=bool(opts["timeout_chaos"]),
        interrupt_chaos=bool(opts["interrupt_chaos"]),
        collection_shuffle=bool(opts["collection_shuffle"]),
        check_static_mutation=bool(opts["check_static_mutation"]),
        detect_port_leaks=bool(opts["detect_port_leaks"]),
        detect_check_then_act=bool(opts["detect_check_then_act"]),
        detect_fragile_asserts=bool(opts["detect_fragile_asserts"]),
        detect_temp_collisions=detect_temp_collisions,
        first_concurrent_step=opts["first_concurrent_step"],
        last_concurrent_step=opts["last_concurrent_step"],
        record_manifest=bool(opts["record_manifest"]),
        temp_tracker=tracker,
        test_id=item.nodeid,
        target_name=item.nodeid,
        track_target_reached=True,
        step_cost_ns=opts["step_cost_ns"],
        sleep_jitter_pct=opts["sleep_jitter_pct"],
        fail_on_unmanaged=bool(opts["fail_on_unmanaged"]),
        sql_row_shuffle=bool(opts["sql_row_shuffle"]),
        detect_fs_case_mismatch=bool(opts["detect_fs_case_mismatch"]),
        detect_async_leaks=detect_async_leaks,
        tz_chaos=bool(opts["tz_chaos"]),
        locale_chaos=bool(opts["locale_chaos"]),
        fs_chaos=bool(opts["fs_chaos"]),
        dns_chaos=bool(opts["dns_chaos"]),
        net_record=bool(opts["net_record"]),
        net_replay=bool(opts["net_replay"]),
        _state_leak_threads_only=True,
        _skip_static_mutation_hook=(getattr(item, "_rewind_static_snapshot", None) is not None),
    )
    global_async_hooks = bool(getattr(item.config, "_rewind_sota_async_hooks", False))
    async_det = get_active_async_detectors() if detect_async_leaks else None
    owns_asyncgen_hooks = False
    owns_coro_tracking = False
    if async_det is not None:
        with async_det._lock:
            already_asyncgen = bool(async_det._asyncgen_installed)
            already_coro = async_det._prev_coro_depth is not None
        try:
            if not already_asyncgen:
                async_det.install_asyncgen_hooks()
                owns_asyncgen_hooks = not global_async_hooks
            if not already_coro:
                async_det.install_coroutine_tracking()
                owns_coro_tracking = not global_async_hooks
            elif sys.get_coroutine_origin_tracking_depth() <= 0:
                async_det.install_coroutine_tracking()
            res = session.run(_wrapped_runtest)
        finally:
            if owns_coro_tracking:
                async_det.uninstall_coroutine_tracking()
            if owns_asyncgen_hooks:
                async_det.uninstall_asyncgen_hooks()
    else:
        res = session.run(_wrapped_runtest)
    if outcome_exc:
        raise outcome_exc[0]
    if res.status != "pass":
        if (
            body_exc
            and res.status == "fail"
            and (res.failure is None or res.failure.kind in ("exception", "assertion"))
        ):
            raise body_exc[0]
        detail = res.failure.message if res.failure is not None else f"status={res.status}"
        extra = ""
        if res.failure is not None and res.failure.deadlock is not None:
            cycle_str = " -> ".join(
                f"{e.thread}(holds={e.holds}, waitsFor={e.waits_for})"
                for e in res.failure.deadlock.cycle
            )
            extra = f"\nDeadlock cycle: {cycle_str}"
        pytest.fail(
            f"[rewindpy] {item.nodeid} failed on seed={seed} (strategy={opts['strategy']}, "
            f"status={res.status}, steps={res.steps}): {detail}{extra}",
            pytrace=False,
        )
