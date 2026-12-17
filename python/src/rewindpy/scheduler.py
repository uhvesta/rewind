"""Single-token cooperative deterministic scheduler with PCT, Random, Replay, Fork, virtual clock, deadlock detection, and unmanaged watchdog."""

from __future__ import annotations

import atexit
import ctypes
import fcntl
import functools
import gc
import hashlib
import inspect
import io
import json
import math
import os
import signal
import socket
import stat
import subprocess
import sys
import sysconfig
import tempfile
import threading
import traceback
import types
import warnings
import weakref
from collections import deque
from collections.abc import Iterable, Mapping, Sequence, Set as AbstractSet
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable

from . import _orig
from .manifest import ManifestRecorder, TempPathTracker, _is_loopback_host
from .prng import (
    ASYNC_SYNC_SEED_MASK,
    CANCEL_CHAOS_SEED_MASK,
    CLOCK_SEED_MASK,
    COLLECTION_SEED_MASK,
    ENTROPY_SEED_MASK,
    FS_SEED_MASK,
    FUTURES_SEED_MASK,
    GC_SEED_MASK,
    SCHED_SEED_MASK,
    SPURIOUS_SEED_MASK,
    TIMEOUT_CHAOS_SEED_MASK,
    USER_SEED_MASK,
    WALL_CHAOS_SEED_MASK,
    SplitMix64,
)
from .protocol import (
    DECISION_CLOCK_JUMP,
    DECISION_THREAD_EXIT,
    DECISION_UNBLOCK,
    DECISION_YIELD,
    VALID_STRATEGIES,
    DeadlockEdge,
    DeadlockInfo,
    DivergenceInfo,
    EventWriter,
    FailureInfo,
    HarnessConfigError,
    LocationInfo,
    ParentEventsData,
    ScheduleDecision,
    ScheduleWriter,
    load_parent_events,
    load_parent_schedule_meta,
    normalize_fs_path,
    normalize_loc,
    parse_reseed_event,
    read_schedule_bin,
)
from .stacklet import (
    StackletPool,
    can_fork_mid_execution as _stacklet_can_fork_mid_execution,
    list_open_fds as _list_open_fds,
)


class RewindAbortError(BaseException):
    """Internal control-flow abort raised when a run terminates early (deadlock/timeout/unmanaged/divergence)."""


VALID_FAULT_INJECT = frozenset(
    {
        "net-latency",
        "net-error",
        "proc-latency",
        "proc-error",
        "subprocess-slow",
        "subprocess_slow",
        "subprocess-fail",
        "subprocess_fail",
        "tcp-partial-read",
        "tcp_partial_read",
        # Opt-in legacy asyncio exploration: picks one ready callback at a random
        # index per loop turn and shuffles coalesced timers. It explores callback
        # orders CPython never produces, so it is NOT implied by "all".
        "asyncio-order-chaos",
        "all",
    }
)

DEFAULT_WALL_EPOCH_NS = 1_770_000_000_000_000_000
BRANCH_POINTS_SCHEMA = "rewind-branch-points/v1"
_MAX_BRANCH_POINTS = 5000
CLOCK_EPOCH_PRESETS: dict[str, int] = {
    "midnight": 1_781_567_999_500_000_000,
    "leap_day": 1_709_251_199_500_000_000,
    "leap-day": 1_709_251_199_500_000_000,
    "y2038": 2_147_483_646_500_000_000,
    "dst": 1_762_063_199_500_000_000,
}


def resolve_clock_epoch_preset(preset: str | None) -> int:
    """Resolve optional clockEpochPreset string to base wall-clock epoch in nanoseconds."""
    if preset is None:
        return DEFAULT_WALL_EPOCH_NS
    key = str(preset).strip().lower()
    if not key:
        return DEFAULT_WALL_EPOCH_NS
    if key not in CLOCK_EPOCH_PRESETS:
        raise ValueError(
            f"Unknown clock_epoch_preset {preset!r}; expected one of {sorted(CLOCK_EPOCH_PRESETS)}"
        )
    return CLOCK_EPOCH_PRESETS[key]


def resolve_base_wall_epoch_ns(preset: str | None) -> int:
    """Resolve base wall-clock epoch in ns from preset or REWIND_CLOCK_EPOCH_* env vars."""
    has_preset = preset is not None and bool(str(preset).strip())
    if has_preset:
        resolve_clock_epoch_preset(preset)

    for env_key, mult in (
        ("REWIND_CLOCK_EPOCH_NS", 1),
        ("REWIND_CLOCK_EPOCH_MS", 1_000_000),
        ("REWIND_VIRTUAL_EPOCH_MS", 1_000_000),
    ):
        raw = _orig.orig_environ_get(os.environ, env_key)
        if raw is not None and raw.strip():
            try:
                return int(raw.strip()) * mult
            except ValueError:
                pass

    preset_or_env = preset if has_preset else _orig.orig_environ_get(os.environ, "REWIND_CLOCK_EPOCH_PRESET")
    return resolve_clock_epoch_preset(preset_or_env)


def _is_within_root(real_path: str, real_root: str) -> bool:
    if real_root == "/":
        return True
    return real_path == real_root or real_path.startswith(real_root + os.sep)


_INT_DIRECT_REPR_MAX_BITS = 512
_UNSET_SLOT_SENTINEL = object()
_UNREADABLE_ATTR_SENTINEL = object()
_INTERNAL_CF_WAITER_SENTINEL = object()


class _InternalCfWaiterCallback:
    """Dedicated callable wrapper for internal concurrent.futures done callbacks."""

    __slots__ = ("_fn", "_marker")

    def __init__(self, fn: Callable[[Any], None]) -> None:
        self._fn = fn
        self._marker = _INTERNAL_CF_WAITER_SENTINEL

    def __call__(self, fut: Any) -> None:
        self._fn(fut)


def is_internal_cf_waiter(cb: Any) -> bool:
    """Return True iff cb is an internal Rewind cf waiter callback wrapper."""
    return type(cb) is _InternalCfWaiterCallback and cb._marker is _INTERNAL_CF_WAITER_SENTINEL
_NON_ORDINARY_INSTANCE_ATTR_TYPES = (
    type,
    types.ModuleType,
    types.FunctionType,
    types.BuiltinFunctionType,
    types.CodeType,
    types.FrameType,
)


def _encode_deterministic_int(val: int) -> str:
    """Encode an int deterministically without triggering Python's str-digit limit."""
    if isinstance(val, bool):
        return repr(val)
    iv = int(val)
    bl = iv.bit_length()
    if bl <= _INT_DIRECT_REPR_MAX_BITS:
        if type(val) is int:
            return repr(iv)
        try:
            return repr(val)
        except Exception:
            pass
    nbytes = max(1, (bl + 7) // 8)
    payload = abs(iv).to_bytes(nbytes, "big")
    digest = hashlib.sha256(payload).hexdigest()[:16]
    sign = "-" if iv < 0 else ""
    prefix = "" if type(val) is int else f"{type(val).__qualname__}:"
    return f"{prefix}{sign}int({bl}b:{digest})"


def _safe_repr(obj: Any) -> str:
    """Return repr(obj) with a deterministic fallback if __repr__ fails."""
    if isinstance(obj, int) and not isinstance(obj, bool):
        return _encode_deterministic_int(obj)
    try:
        return repr(obj)
    except Exception:
        return f"<{type(obj).__qualname__}>"


def _safe_attr_key_str(key: Any) -> str:
    if isinstance(key, str):
        return key
    if isinstance(key, int) and not isinstance(key, bool):
        return _encode_deterministic_int(key)
    return _safe_repr(key)


def _is_non_fingerprinted_runtime_obj(obj: Any) -> bool:
    """Return True for Rewind internal runtime/scheduler objects whose dicts vary per run."""
    if isinstance(
        obj,
        (
            RewindScheduler,
            ProcessWatchdog,
            EventWriter,
            ScheduleWriter,
            ManifestRecorder,
            TempPathTracker,
        ),
    ):
        return True
    mod_name = getattr(type(obj), "__module__", "") or ""
    if mod_name in (
        "rewindpy.runtime",
        "rewindpy.protocol",
        "rewindpy.manifest",
        "rewindpy.monitor",
        "rewindpy.capsule_v2",
        "rewindpy.detectors_sota",
        "rewindpy.stacklet",
        "rewindpy.bytecode_engine",
        "rewindpy.crash_slicer",
        "rewindpy.native_bridge",
    ):
        return True
    return False


def _extract_instance_attrs(obj: Any) -> list[tuple[str, Any]] | None:
    """Extract sorted (attr_name, value) pairs from __slots__ and __dict__ on ordinary instances."""
    if isinstance(obj, _NON_ORDINARY_INSTANCE_ATTR_TYPES):
        return None
    if _is_non_fingerprinted_runtime_obj(obj):
        return None
    asyncio_mod = sys.modules.get("asyncio")
    loop_cls = getattr(asyncio_mod, "AbstractEventLoop", None) if asyncio_mod is not None else None
    if loop_cls is not None and isinstance(obj, loop_cls):
        return None
    if inspect.iscoroutine(obj) or inspect.isgenerator(obj) or inspect.isasyncgen(obj):
        return None
    cls = type(obj)
    attrs: dict[str, Any] = {}
    found_storage = False
    for base in cls.__mro__:
        base_dict = base.__dict__
        if "__slots__" not in base_dict:
            continue
        found_storage = True
        slots_spec = base_dict["__slots__"]
        if isinstance(slots_spec, str):
            slot_names: Iterable[Any] = (slots_spec,)
        elif isinstance(slots_spec, Iterable):
            slot_names = slots_spec
        else:
            continue
        for slot_name in slot_names:
            if not isinstance(slot_name, str) or slot_name in ("__dict__", "__weakref__"):
                continue
            if slot_name.startswith("__") and not slot_name.endswith("__"):
                stripped = base.__name__.lstrip("_")
                attr_name = f"_{stripped}{slot_name}" if stripped else slot_name
            else:
                attr_name = slot_name
            if attr_name in attrs:
                continue
            descr = base_dict.get(attr_name)
            if isinstance(descr, types.MemberDescriptorType):
                try:
                    attrs[attr_name] = descr.__get__(obj, cls)
                except AttributeError:
                    attrs[attr_name] = _UNSET_SLOT_SENTINEL
                except Exception:
                    attrs[attr_name] = _UNREADABLE_ATTR_SENTINEL
    try:
        obj_dict = object.__getattribute__(obj, "__dict__")
    except Exception:
        obj_dict = None
    if isinstance(obj_dict, Mapping):
        found_storage = True
        for k, v in obj_dict.items():
            sk = _safe_attr_key_str(k)
            if sk not in attrs:
                attrs[sk] = v
    if not found_storage:
        return None
    return sorted(attrs.items(), key=lambda kv: kv[0])


_active_scheduler: RewindScheduler | None = None
_active_process_watchdog: ProcessWatchdog | None = None
_INTERNAL_OS_IDENTS: set[int] = set()


def get_active_scheduler() -> RewindScheduler | None:
    sched = _active_scheduler
    if sched is not None and getattr(sched, "_owner_pid", None) != os.getpid():
        return None
    if sched is not None and getattr(sched, "_cleanup_only_ident", None) is not None:
        # Cleanup-only after an abort (F-PY-03): the cleanup thread and threads that are not
        # managed (e.g. started natively during teardown) use native primitives; other managed
        # threads still see the aborted scheduler and stay parked/terminated.
        ident = _orig.orig_get_ident()
        if ident == sched._cleanup_only_ident or not sched.is_managed_os_thread(ident):
            return None
    return sched


def _set_active_scheduler(sched: RewindScheduler | None) -> None:
    global _active_scheduler
    _active_scheduler = sched


def get_active_process_watchdog() -> ProcessWatchdog | None:
    return _active_process_watchdog


def set_active_process_watchdog(watchdog: ProcessWatchdog | None) -> None:
    global _active_process_watchdog
    _active_process_watchdog = watchdog


def register_internal_os_thread(ident: int) -> None:
    """Register an internal runtime OS thread ident to exclude from unmanaged detection."""
    _INTERNAL_OS_IDENTS.add(ident)


def unregister_internal_os_thread(ident: int) -> None:
    """Unregister an internal runtime OS thread ident."""
    _INTERNAL_OS_IDENTS.discard(ident)


def is_internal_os_thread(os_ident: int) -> bool:
    """Return True if os_ident belongs to a registered internal runtime OS thread."""
    return os_ident in _INTERNAL_OS_IDENTS


def is_multiprocessing_child() -> bool:
    """Return True when running inside a spawned or forked multiprocessing child process."""
    mp_proc = sys.modules.get("multiprocessing.process")
    if mp_proc is None:
        return False
    try:
        cur_fn = getattr(mp_proc, "current_process", None)
        if callable(cur_fn):
            cur = cur_fn()
            if getattr(cur, "name", "MainProcess") != "MainProcess":
                return True
        parent_fn = getattr(mp_proc, "parent_process", None)
        if callable(parent_fn) and parent_fn() is not None:
            return True
    except Exception:
        pass
    return False


_TRACKED_CHILDREN_LOCK = _orig.orig_Lock()
_TRACKED_CHILD_PIDS: dict[int, int | None] = {}


def _reset_state_after_fork() -> None:
    global _active_scheduler, _active_process_watchdog, _TRACKED_CHILDREN_LOCK
    _active_scheduler = None
    _active_process_watchdog = None
    _INTERNAL_OS_IDENTS.clear()
    _TRACKED_CHILD_PIDS.clear()
    _TRACKED_CHILDREN_LOCK = _orig.orig_Lock()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_state_after_fork)



def register_tracked_child_pid(pid: int, pgid: int | None = None) -> None:
    """Register a child PID (and optional process group ID) for teardown/hang cleanup."""
    if not isinstance(pid, int) or pid <= 0:
        return
    norm_pgid = pgid if isinstance(pgid, int) and pgid > 0 else None
    with _TRACKED_CHILDREN_LOCK:
        existing = _TRACKED_CHILD_PIDS.get(pid)
        _TRACKED_CHILD_PIDS[pid] = norm_pgid if norm_pgid is not None else existing


def unregister_tracked_child_pid(pid: int) -> None:
    """Unregister a child PID after it has exited and been reaped."""
    if not isinstance(pid, int) or pid <= 0:
        return
    with _TRACKED_CHILDREN_LOCK:
        _TRACKED_CHILD_PIDS.pop(pid, None)


def _is_pid_alive_and_reap(pid: int) -> bool:
    """Return True if pid is still alive; reap with WNOHANG if already exited."""
    if os.name == "posix":
        try:
            wpid, _ = os.waitpid(pid, os.WNOHANG)
            if wpid == pid:
                return False
        except ChildProcessError:
            # Not a direct child or already reaped; fall back to signal 0 probe.
            pass
        except OSError:
            pass
    try:
        _orig.orig_os_kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False


def _send_signal_to_target(pid: int, pgid: int | None, sig: int, my_pgid: int | None) -> None:
    if os.name == "posix" and pgid is not None and pgid > 0 and my_pgid is not None and pgid != my_pgid:
        try:
            _orig.orig_os_kill(-pgid, sig)
        except (ProcessLookupError, PermissionError, OSError):
            pass
    try:
        _orig.orig_os_kill(pid, sig)
    except (ProcessLookupError, PermissionError, OSError):
        pass


def terminate_tracked_child_processes(pids: list[tuple[int, int | None]] | None = None) -> None:
    """Terminate and reap tracked child PIDs / process groups (SIGTERM, 0.3s poll, SIGKILL)."""
    with _TRACKED_CHILDREN_LOCK:
        if pids is None:
            targets = list(_TRACKED_CHILD_PIDS.items())
            _TRACKED_CHILD_PIDS.clear()
        else:
            targets = list(pids)
            for pid, _ in targets:
                _TRACKED_CHILD_PIDS.pop(pid, None)

    if not targets:
        return

    my_pid = os.getpid()
    my_pgid = os.getpgrp() if os.name == "posix" else None
    alive: list[tuple[int, int | None]] = []
    for pid, pgid in targets:
        if not isinstance(pid, int) or pid <= 0 or pid == my_pid:
            continue
        if _is_pid_alive_and_reap(pid):
            _send_signal_to_target(pid, pgid, signal.SIGTERM, my_pgid)
            alive.append((pid, pgid))

    if not alive:
        return

    sigkill = getattr(signal, "SIGKILL", signal.SIGTERM)
    deadline = _orig.orig_monotonic() + 0.3
    while alive and _orig.orig_monotonic() < deadline:
        _orig.orig_sleep(0.01)
        alive = [(pid, pgid) for pid, pgid in alive if _is_pid_alive_and_reap(pid)]

    for pid, pgid in alive:
        _send_signal_to_target(pid, pgid, sigkill, my_pgid)
    if alive and os.name == "posix":
        _orig.orig_sleep(0.01)
        for pid, _ in alive:
            try:
                os.waitpid(pid, os.WNOHANG)
            except (ChildProcessError, OSError):
                pass


def _get_active_resource_tracker() -> tuple[Any, int | None]:
    rt_mod = sys.modules.get("multiprocessing.resource_tracker")
    rt = getattr(rt_mod, "_resource_tracker", None) if rt_mod is not None else None
    rt_pid = getattr(rt, "_pid", None) if rt is not None else None
    if isinstance(rt_pid, int) and rt_pid > 0:
        return rt, rt_pid
    return rt, None


def _atexit_cleanup_tracked_children() -> None:
    if not is_multiprocessing_child():
        _, rt_pid = _get_active_resource_tracker()
        if rt_pid is not None:
            unregister_tracked_child_pid(rt_pid)
        terminate_tracked_child_processes()


atexit.register(_atexit_cleanup_tracked_children)


def resolve_wall_timeout_ms(*, default_ms: int = 0) -> int:
    """Resolve wall-clock timeout in milliseconds from REWIND_WALL_TIMEOUT_MS."""
    raw = _orig.orig_environ_get(os.environ, "REWIND_WALL_TIMEOUT_MS")
    if raw is None or not raw.strip():
        return max(0, int(default_ms))
    s = raw.strip()
    if s == "0":
        return 0
    try:
        return max(0, int(s))
    except ValueError:
        return max(0, int(default_ms))


def resolve_parent_pid(*, fallback_ppid: int | None = None) -> int | None:
    """Resolve parent PID to watch from REWIND_PARENT_PID or fallback_ppid."""
    raw = _orig.orig_environ_get(os.environ, "REWIND_PARENT_PID")
    if raw is not None:
        s = raw.strip()
        if s == "0":
            return None
        if s:
            try:
                pid = int(s)
                if pid > 0:
                    return pid
            except ValueError:
                pass
    if fallback_ppid is not None and fallback_ppid > 1:
        return int(fallback_ppid)
    return None


def _is_stdin_fifo() -> bool:
    """Return True if sys.stdin is an open non-tty FIFO pipe (never /dev/null or regular files)."""
    try:
        if sys.stdin is None or sys.stdin.isatty():
            return False
        fd = sys.stdin.fileno()
        if fd < 0:
            return False
        if os.name == "posix":
            return stat.S_ISFIFO(_orig.orig_os_fstat(fd).st_mode)
        return True
    except Exception:
        return False


def should_watch_stdin_eof(*, default_piped: bool = False) -> bool:
    """Determine whether stdin EOF should be monitored via REWIND_STDIN_SENTINEL or piped FIFO detection."""
    raw = _orig.orig_environ_get(os.environ, "REWIND_STDIN_SENTINEL")
    if raw is not None and raw.strip():
        s = raw.strip().lower()
        if s in ("1", "true", "yes"):
            return _is_stdin_fifo()
        if s in ("0", "false", "no"):
            return False
    if default_piped:
        if resolve_parent_pid() is None:
            return False
        if not _is_stdin_fifo():
            return False
        try:
            fd = sys.stdin.fileno()
            readable, _, _ = _orig.orig_select_select([fd], [], [], 0)
            if readable:
                return False
        except Exception:
            return False
        return True
    return False


def detach_stdin_sentinel() -> int | None:
    """Move the parent's stdin liveness pipe off fd 0 and give the process EOF on stdin instead.

    Returns a private close-on-exec descriptor (>= 3) for the pipe, to be handed to
    ``ProcessWatchdog(control_fd=...)``, after pointing fd 0 at /dev/null. ``sys.stdin`` and
    ``sys.__stdin__`` keep wrapping fd 0 (nothing was ever read into their buffers), so target code
    sees immediate EOF and can neither block on nor consume sentinel traffic. Returns None and leaves
    fd 0 untouched when this cannot be done (non-POSIX, fd 0 closed).
    """
    if os.name != "posix":
        return None
    try:
        ctl = fcntl.fcntl(0, fcntl.F_DUPFD_CLOEXEC, 3)
    except (OSError, AttributeError, ValueError):
        return None
    try:
        null = os.open(os.devnull, os.O_RDONLY | getattr(os, "O_CLOEXEC", 0))
        try:
            os.dup2(null, 0)
        finally:
            if null != 0:
                os.close(null)
    except OSError:
        os.close(ctl)
        return None
    return ctl


class ProcessWatchdog:
    """Daemon-free internal OS watchdog that enforces parent liveness, stdin EOF, and wall-clock ceiling."""

    __slots__ = (
        "_parent_pids",
        "wall_timeout_s",
        "_explicit_stdin_sentinel",
        "_is_control_fd",
        "_stdin_fd",
        "_owns_stdin_fd",
        "_initial_ppid",
        "_stop",
        "_done",
        "_started",
    )

    def __init__(
        self,
        *,
        parent_pids: tuple[int, ...] = (),
        wall_timeout_ms: int = 0,
        watch_stdin: bool = False,
        wall_grace_ms: int = 2000,
        control_fd: int | None = None,
    ) -> None:
        # control_fd: a private pipe read end (see detach_stdin_sentinel) whose writer is the parent;
        # the watchdog takes ownership and only polls it for hang-up, it never reads from it.
        self._parent_pids: tuple[int, ...] = tuple(
            dict.fromkeys(int(p) for p in parent_pids if p and int(p) > 0)
        )
        self.wall_timeout_s: float = (
            (wall_timeout_ms + max(0, int(wall_grace_ms))) / 1000.0 if wall_timeout_ms > 0 else 0.0
        )
        raw_sentinel = _orig.orig_environ_get(os.environ, "REWIND_STDIN_SENTINEL")
        self._explicit_stdin_sentinel: bool = bool(
            raw_sentinel is not None and raw_sentinel.strip().lower() in ("1", "true", "yes")
        )
        stdin_fd: int | None = None
        self._owns_stdin_fd = False
        self._is_control_fd: bool = bool(control_fd is not None and control_fd >= 0)
        if control_fd is not None and control_fd >= 0:
            stdin_fd = control_fd
            self._owns_stdin_fd = True
        elif watch_stdin:
            try:
                fd = sys.stdin.fileno()
                if fd >= 0 and (os.name != "posix" or stat.S_ISFIFO(_orig.orig_os_fstat(fd).st_mode)):
                    stdin_fd = os.dup(fd)
                    try:
                        os.set_inheritable(stdin_fd, False)
                    except OSError:
                        os.close(stdin_fd)
                        raise
                    self._owns_stdin_fd = True
            except (OSError, ValueError, AttributeError):
                stdin_fd = None
        self._stdin_fd: int | None = stdin_fd
        self._initial_ppid: int = _orig.orig_os_getppid()
        self._stop = _orig.orig_Event()
        self._done = _orig.orig_Event()
        self._started: bool = False
        if self._parent_pids or self.wall_timeout_s > 0 or self._stdin_fd is not None:
            self._started = True
            try:
                _orig.orig_start_new_thread(self._run, ())
            except BaseException:
                self._started = False
                self._done.set()
                self._close_stdin_fd()
                raise
        else:
            self._done.set()

    def _is_parent_dead(self) -> bool:
        if not self._parent_pids:
            return False
        if _orig.orig_os_getppid() != self._initial_ppid:
            return True
        for ppid in self._parent_pids:
            try:
                _orig.orig_os_kill(ppid, 0)
            except ProcessLookupError:
                return True
            except PermissionError:
                pass
            except OSError:
                pass
        return False

    def _is_stdin_eof(self) -> bool:
        """True once every writer of the watched pipe has closed. Never reads: unread bytes stay put.

        poll() reports POLLHUP on a pipe read end whose writers are all gone (Linux and macOS, with or
        without buffered data) without consuming anything. Without poll() only parent-pid polling applies.
        """
        fd = self._stdin_fd
        if fd is None:
            return False
        poll_factory = getattr(_orig._select, "poll", None)
        if poll_factory is None:
            return False
        try:
            poller = poll_factory()
            poller.register(fd, _orig._select.POLLIN)
            events = poller.poll(0)
        except (OSError, ValueError):
            return False
        for _, mask in events:
            if mask & _orig._select.POLLNVAL:
                # The descriptor was closed behind our back; its number may be reused, so never touch it again.
                self._stdin_fd = None
                self._owns_stdin_fd = False
                return False
            if (
                not self._explicit_stdin_sentinel
                and not self._is_control_fd
                and (mask & _orig._select.POLLIN)
            ):
                # Non-sentinel shell/input pipe with real bytes: stop watching stdin instead of killing on EOF.
                self._close_stdin_fd()
                return False
            if mask & _orig._select.POLLHUP:
                return True
        return False

    def _trigger_exit_if_active(self) -> None:
        if not self._stop.is_set():
            try:
                terminate_tracked_child_processes()
            except Exception:
                pass
            os._exit(137)

    def _run(self) -> None:
        ident = _orig.orig_get_ident()
        register_internal_os_thread(ident)
        try:
            start_mono = _orig.orig_monotonic()
            last_parent_check = start_mono
            poll_sec = 0.5
            if 0 < self.wall_timeout_s < 2.0:
                poll_sec = min(poll_sec, max(0.02, self.wall_timeout_s / 4.0))
            if self._stdin_fd is not None:
                poll_sec = min(poll_sec, 0.1)

            if self._is_parent_dead() or self._is_stdin_eof():
                self._trigger_exit_if_active()
                return
            if self.wall_timeout_s > 0 and (_orig.orig_monotonic() - start_mono) > self.wall_timeout_s:
                self._trigger_exit_if_active()
                return

            while not self._stop.wait(poll_sec):
                now_mono = _orig.orig_monotonic()
                if self.wall_timeout_s > 0 and (now_mono - start_mono) > self.wall_timeout_s:
                    self._trigger_exit_if_active()
                    return
                if self._is_stdin_eof():
                    self._trigger_exit_if_active()
                    return
                if (now_mono - last_parent_check) >= 0.5:
                    last_parent_check = now_mono
                    if self._is_parent_dead():
                        self._trigger_exit_if_active()
                        return
        finally:
            unregister_internal_os_thread(ident)
            self._done.set()

    def stop(self) -> None:
        """Signal watchdog thread to stop and wait briefly for cleanup."""
        self._stop.set()
        if self._started:
            self._done.wait(timeout=0.5)
        self._close_stdin_fd()

    def _close_stdin_fd(self) -> None:
        fd, self._stdin_fd = self._stdin_fd, None
        if self._owns_stdin_fd and fd is not None:
            self._owns_stdin_fd = False
            try:
                os.close(fd)
            except OSError:
                pass


@dataclass(slots=True)
class ManagedThread:
    tid: int
    name: str
    cond: Any  # _orig.orig_Condition
    prio: tuple[int, int] = (0, 0)
    os_thread_ident: int | None = None
    os_native_id: int | None = None
    state: str = "runnable"  # "runnable" | "blocked" | "sleeping" | "finished"
    blocked_res: str = ""
    wake_time_ns: int | None = None
    deadline_ns: int | None = None
    timed_out: bool = False
    loc: str = ""
    holds: list[str] = field(default_factory=list)
    join_waiters: list[int] = field(default_factory=list)
    started_emitted: bool = False
    os_done_event: Any = None
    consecutive_steps: int = 0
    consecutive_sync_steps: int = 0
    in_selector_yield: bool = False
    yielded_by_watchdog: bool = False
    daemon: bool = False
    vc: list[int] = field(default_factory=list)
    exit_vc: list[int] = field(default_factory=list)
    lock_release_epoch: int = 0
    join_epoch: int = 0
    joined_epochs: dict[int, int] = field(default_factory=dict)
    external_wait_depth: int = 0
    session_gen: int = 0
    in_bootstrap: bool = False
    bootstrap_error: BaseException | None = None


_SCHEDULER_GEN_LOCK = _orig.orig_Lock()
_SCHEDULER_GEN_COUNTER = 0


def _alloc_scheduler_gen() -> int:
    global _SCHEDULER_GEN_COUNTER
    with _SCHEDULER_GEN_LOCK:
        _SCHEDULER_GEN_COUNTER += 1
        return _SCHEDULER_GEN_COUNTER


SAFE_RACE_KEY_TYPES = (str, int, bytes, bool, float, complex)


def is_safe_race_key_primitive(val: Any, *, _depth: int = 0) -> bool:
    """Return True iff val is a safe built-in key whose __hash__/__eq__ cannot run user code."""
    if type(val) in SAFE_RACE_KEY_TYPES:
        return True
    if type(val) is tuple and len(val) <= 8 and _depth < 8:
        return all(is_safe_race_key_primitive(item, _depth=_depth + 1) for item in val)
    return False


_UNHASHABLE_BUILTIN_TYPES = (slice, list, dict, set, bytearray)
_CANONICAL_MISSING = object()


def canonicalize_safe_race_key(val: Any, *, _depth: int = 0) -> Any:
    """Canonicalize immutable built-in keys by value without invoking user __hash__/__eq__."""
    val_type = type(val)
    if val_type in SAFE_RACE_KEY_TYPES or val is None:
        return val
    if val_type is range:
        n = len(val)
        if n == 0:
            return range(0, 0, 1)
        if n == 1:
            return range(val.start, val.start + 1, 1)
        return range(val.start, val.start + n * val.step, val.step)
    if val_type is tuple:
        if _depth >= 8 or len(val) > 64:
            return _CANONICAL_MISSING
        out_items: list[Any] = []
        for item in val:
            canon_item = canonicalize_safe_race_key(item, _depth=_depth + 1)
            if canon_item is _CANONICAL_MISSING:
                return _CANONICAL_MISSING
            out_items.append(canon_item)
        return tuple(out_items)
    if (
        val_type is _orig.orig_builtins_frozenset
        or (val_type.__module__ == "rewindpy.patch" and val_type.__name__ == "_RewindFrozenSet")
    ):
        if _depth >= 8 or _orig.orig_builtins_frozenset.__len__(val) > 64:
            return _CANONICAL_MISSING
        fs_items: list[Any] = []
        for item in _orig.orig_builtins_frozenset.__iter__(val):
            canon_item = canonicalize_safe_race_key(item, _depth=_depth + 1)
            if canon_item is _CANONICAL_MISSING:
                return _CANONICAL_MISSING
            fs_items.append(canon_item)
        return _orig.orig_builtins_frozenset(fs_items)
    return _CANONICAL_MISSING


def is_safe_dict_for_lookup(mapping: dict[Any, Any], *, max_keys: int = 256) -> bool:
    """Return True iff mapping is small and every resident key is a known-safe built-in."""
    try:
        if dict.__len__(mapping) > max_keys:
            return False
        for rk in dict.keys(mapping):
            rk_type = type(rk)
            if rk_type in SAFE_RACE_KEY_TYPES or rk is None:
                continue
            if canonicalize_safe_race_key(rk) is _CANONICAL_MISSING:
                return False
        return True
    except Exception:
        return False


def is_statically_hashable_nonprimitive(val: Any, *, _depth: int = 0) -> bool:
    """Determine hashability via static type inspection without invoking user __hash__."""
    if is_safe_race_key_primitive(val, _depth=_depth):
        return True
    if isinstance(val, _UNHASHABLE_BUILTIN_TYPES):
        return False
    val_type = type(val)
    if val_type is tuple or val_type is frozenset:
        if _depth >= 8:
            return True
        for item in val:
            if not is_statically_hashable_nonprimitive(item, _depth=_depth + 1):
                return False
        return True
    return inspect.getattr_static(val_type, "__hash__", None) is not None


def resolve_nonprimitive_race_key(
    raw_key: Any,
    alloc_id_fn: Callable[[Any, str], str] | None = None,
) -> Any:
    """Canonicalize safe immutable built-ins by value; map other non-primitive keys to '*'."""
    canon = canonicalize_safe_race_key(raw_key)
    if canon is not _CANONICAL_MISSING:
        return canon
    return "*"


def normalize_subscript_key(base_obj: Any, raw_key: Any) -> Any:
    """Normalize valid negative integer indices against built-in list/deque length."""
    if (
        (type(base_obj) is list or type(base_obj) is deque)
        and type(raw_key) is int
        and raw_key < 0
    ):
        seq_len = len(base_obj)
        if -seq_len <= raw_key < 0:
            return seq_len + raw_key
    return raw_key


class _TrackedLock:
    """Non-reentrant OS lock wrapper tracking the owning OS thread ident."""

    __slots__ = ("_lock", "_acquire", "_release", "owner_tid")

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._acquire = self._lock.acquire
        self._release = self._lock.release
        self.owner_tid: int | None = None

    def acquire(self, blocking: bool = True, timeout: float = -1) -> bool:
        tid = _orig.orig_get_ident()
        token = _orig._bb_suspend()
        try:
            acquired = self._acquire(blocking, timeout) if timeout != -1 else self._acquire(blocking)
        finally:
            _orig._bb_restore(token)
        if acquired:
            self.owner_tid = tid
        return acquired

    def release(self) -> None:
        self.owner_tid = None
        self._release()

    def locked(self) -> bool:
        return self._lock.locked()

    def __enter__(self) -> bool:
        return self.acquire()

    def __exit__(self, *args: Any) -> None:
        self.release()


@dataclass(slots=True)
class LockState:
    res_id: str
    is_reentrant: bool = False
    owner: int | None = None
    count: int = 0
    waiters: deque[int] = field(default_factory=deque)
    preactivated_fallback: bool = False
    preactivated_fallback_count: int = 0
    synced_to_fallback: bool = False
    release_vc: list[int] = field(default_factory=list)


_NON_VALIDATED_PREFIX_OPS = frozenset(
    {
        "pytest.item",
        "step_cost.timing_margin",
        "replay.reseed",
        "subprocess.leaked",
        "subprocess.orphan",
    }
)

_VALIDATED_DETAIL_OPS = frozenset(
    {
        "futures.as_completed",
    }
)


def _is_canonical_prefix_event(kind: str, op: str) -> bool:
    if kind in ("RUN_START", "RUN_END"):
        return False
    if op.startswith("diag.") or op in _NON_VALIDATED_PREFIX_OPS:
        return False
    return True


class _ReplayPrefixValidator:
    """Validate that replay/fork prefix events match canonical parent events."""

    __slots__ = ("end_step", "_expected", "_idx", "mismatch")

    def __init__(
        self,
        parent_events: list[tuple[int, int, str, str, str, str, str, str]],
        *,
        end_step: int,
        stop_after_end_decision: bool = False,
    ) -> None:
        self.end_step = end_step
        expected: list[tuple[int, str, str, str, str, str, str]] = []
        for ev_step, _t, tid, kind, op, loc, res, detail in parent_events:
            if 0 <= ev_step <= end_step and _is_canonical_prefix_event(kind, op):
                expected.append((ev_step, tid, kind, op, loc, res, detail))
                if (
                    stop_after_end_decision
                    and ev_step == end_step
                    and kind in ("STEP", "CLOCK_JUMP", "THREAD_START")
                ):
                    break
        self._expected = expected
        self._idx = 0
        self.mismatch: tuple[int, str, str] | None = None

    def peek_next_is(self, step: int, kind: str, op: str, tid: str | None = None) -> bool:
        if self.mismatch is not None or self._idx >= len(self._expected):
            return False
        e_step, e_tid, e_kind, e_op, _e_loc, _e_res, _e_detail = self._expected[self._idx]
        if tid is not None and e_tid != tid:
            return False
        return e_step == step and e_kind == kind and e_op == op

    def check(
        self,
        step: int,
        tid: str,
        kind: str,
        op: str,
        loc: str,
        res: str,
        detail: str = "",
    ) -> None:
        if not _is_canonical_prefix_event(kind, op):
            return
        if step < 0 or step > self.end_step or self.mismatch is not None:
            return
        if self._idx >= len(self._expected):
            actual_str = f"{tid} {kind} {op} {loc} {res}".strip()
            self.mismatch = (step, "<end of prefix>", actual_str)
            return
        e_step, e_tid, e_kind, e_op, e_loc, e_res, e_detail = self._expected[self._idx]
        self._idx += 1
        loc_matches = not e_loc or not loc or e_loc == loc
        detail_matches = True if op not in _VALIDATED_DETAIL_OPS else (e_detail == detail)
        if (
            (e_step, e_tid, e_kind, e_op, e_res) != (step, tid, kind, op, res)
            or not loc_matches
            or not detail_matches
        ):
            expected_detail = e_detail if op in _VALIDATED_DETAIL_OPS else ""
            actual_detail = detail if op in _VALIDATED_DETAIL_OPS else ""
            expected_str = f"step={e_step} {e_tid} {e_kind} {e_op} {e_loc} {e_res} {expected_detail}".strip()
            actual_str = f"step={step} {tid} {kind} {op} {loc} {res} {actual_detail}".strip()
            self.mismatch = (step, expected_str, actual_str)

    def check_complete(self) -> tuple[int, str, str] | None:
        if self.mismatch is not None:
            return self.mismatch
        if self._idx < len(self._expected):
            e_step, e_tid, e_kind, e_op, e_loc, e_res, e_detail = self._expected[self._idx]
            expected_detail = e_detail if e_op in _VALIDATED_DETAIL_OPS else ""
            expected_str = f"step={e_step} {e_tid} {e_kind} {e_op} {e_loc} {e_res} {expected_detail}".strip()
            return (e_step, expected_str, "<end of run>")
        return None


def _validate_lock_acquire_args(blocking: bool, timeout: float) -> None:
    if not blocking and timeout is not None and timeout != -1:
        raise ValueError("can't specify a timeout for a non-blocking call")
    if timeout is not None and timeout < 0 and timeout != -1:
        raise ValueError("timeout value must be a non-negative number")


@dataclass(slots=True)
class _CondWaitTicket:
    tid: int
    active: bool = True
    blocked: bool = False
    notified: bool = False
    wakeup_vc: list[int] | None = None


@dataclass(slots=True)
class _NativeCfWaitTicket:
    tid: int
    fut_id: int
    done_ev: Any
    require_done_ev: bool = False
    active: bool = True
    blocked: bool = False
    notified: bool = False
    fallback_external: bool = False
    wakeup_vc: list[int] | None = None


@dataclass(slots=True)
class ConditionState:
    res_id: str
    waiters: deque[_CondWaitTicket] = field(default_factory=deque)
    notify_vc: list[int] = field(default_factory=list)
    wakeup_vcs: dict[int, list[int]] = field(default_factory=dict)


@dataclass(slots=True)
class EventState:
    res_id: str
    flag: bool = False
    generation: int = 0
    waiters: deque[int] = field(default_factory=deque)
    set_vc: list[int] = field(default_factory=list)
    notified_generations: dict[int, int] = field(default_factory=dict)
    wakeup_vcs: dict[int, list[int]] = field(default_factory=dict)


@dataclass(slots=True)
class SemaphoreState:
    res_id: str
    value: int
    initial_value: int
    bounded: bool = False
    waiters: deque[int] = field(default_factory=deque)
    release_vc: list[int] = field(default_factory=list)


@dataclass(slots=True)
class BarrierState:
    res_id: str
    parties: int
    action: Callable[[], Any] | None = None
    timeout: float | None = None
    broken: bool = False
    releasing: bool = False
    generation: int = 0
    count: int = 0
    waiters: deque[int] = field(default_factory=deque)
    releasing_waiters: deque[int] = field(default_factory=deque)
    broken_gens: set[int] = field(default_factory=set)
    draining_gen: int | None = None
    draining_waiters: set[int] = field(default_factory=set)
    gen_vc: list[int] = field(default_factory=list)
    last_vc: list[int] = field(default_factory=list)
    gen_last_vc: dict[int, list[int]] = field(default_factory=dict)


def _safe_val_eq(a: Any, b: Any) -> bool:
    if a is b:
        return True
    try:
        return bool(a == b)
    except Exception:
        return False


def _diff_context_dicts(before: dict[Any, Any], after: dict[Any, Any]) -> list[str]:
    diffs: list[str] = []
    all_vars = list(dict.fromkeys([*before.keys(), *after.keys()]))
    all_vars.sort(key=lambda v: str(getattr(v, "name", repr(v))))
    for var in all_vars:
        if var not in before or var not in after or not _safe_val_eq(before[var], after[var]):
            diffs.append(f"ContextVar({getattr(var, 'name', repr(var))})")
    return diffs


def _diff_tls_snapshots(
    before: dict[int, tuple[Any, str, dict[str, Any]]],
    after: dict[int, tuple[Any, str, dict[str, Any]]],
) -> list[str]:
    diffs: list[str] = []
    for oid in sorted(set(before.keys()) | set(after.keys())):
        b_entry = before.get(oid)
        a_entry = after.get(oid)
        if b_entry is None:
            assert a_entry is not None
            _, cls_name, a_dict = a_entry
            for k in sorted(a_dict.keys()):
                diffs.append(f"threading.local({cls_name}).{k}")
        elif a_entry is None:
            _, cls_name, b_dict = b_entry
            for k in sorted(b_dict.keys()):
                diffs.append(f"threading.local({cls_name}).{k}")
        else:
            _, cls_name, b_dict = b_entry
            _, _, a_dict = a_entry
            for k in sorted(set(b_dict.keys()) | set(a_dict.keys())):
                if k not in b_dict or k not in a_dict or not _safe_val_eq(b_dict[k], a_dict[k]):
                    diffs.append(f"threading.local({cls_name}).{k}")
    return diffs


def _is_pytest_excepthook(hook: Any) -> bool:
    """Return True if hook (or any partial/__wrapped__/__func__ target) belongs to _pytest."""
    seen: set[int] = set()
    cur = hook
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        hook_mod = getattr(cur, "__module__", "") or getattr(
            getattr(cur, "__func__", None), "__module__", ""
        )
        if isinstance(hook_mod, str) and (hook_mod == "_pytest" or hook_mod.startswith("_pytest.")):
            return True
        if not isinstance(cur, functools.partial):
            type_mod = getattr(type(cur), "__module__", "")
            if isinstance(type_mod, str) and (type_mod == "_pytest" or type_mod.startswith("_pytest.")):
                return True
        if isinstance(cur, functools.partial):
            cur = cur.func
        elif getattr(cur, "__wrapped__", None) is not None:
            cur = getattr(cur, "__wrapped__", None)
        elif getattr(cur, "__func__", None) is not None:
            cur = getattr(cur, "__func__", None)
        else:
            break
    return False


def _close_writer_quietly(writer: Any, *, discard: bool = False) -> None:
    if writer is None:
        return
    close_fn = getattr(writer, "close", None)
    if not callable(close_fn):
        return
    try:
        if discard:
            try:
                close_fn(discard=True)
                return
            except TypeError:
                pass
        close_fn()
    except Exception:
        pass


class RewindScheduler:
    """Single-token cooperative scheduler coordinating threads, virtual time, and synchronization."""

    def __init__(
        self,
        *,
        mode: str,
        strategy: str,
        seed: int,
        depth: int,
        max_steps: int,
        timeout_virtual_ns: int,
        schedule_writer: ScheduleWriter,
        event_writer: EventWriter,
        project_root: str | None = None,
        fork_from_step: int | None = None,
        parent_schedule_path: str | None = None,
        unmanaged_block_ms: int = 2000,
        exit_on_hang: bool = False,
        detect_external_io: bool = False,
        fail_on_external_io: bool = False,
        fault_inject: list[str] | tuple[str, ...] | set[str] | None = None,
        virtual_cpus: int = 4,
        timezone: str = "UTC",
        locale: str = "ROOT",
        granularity: str = "full",
        clock_chaos: bool = False,
        clock_epoch_preset: str | None = None,
        listdir_shuffle: bool = False,
        hermetic_fs: bool = False,
        fail_on_unhermetic_fs: bool = False,
        gc_chaos: bool = False,
        test_order_seed: int | None = None,
        check_state_leak: bool = False,
        detect_subprocess: bool = False,
        detect_lock_cycles: bool = False,
        detect_races: bool = False,
        check_resource_leaks: bool = False,
        cancel_chaos: bool = False,
        seed_entropy: bool = False,
        pct_horizon: int | None = None,
        conflict_sites: list[str] | tuple[str, ...] | None = None,
        spurious_wakeups: bool = False,
        stale_reads: bool = False,
        timeout_chaos: bool = False,
        interrupt_chaos: bool = False,
        collection_shuffle: bool = False,
        check_static_mutation: bool = False,
        detect_port_leaks: bool = False,
        detect_check_then_act: bool = False,
        detect_fragile_asserts: bool = False,
        detect_temp_collisions: bool = False,
        first_concurrent_step: int | None = None,
        last_concurrent_step: int | None = None,
        record_manifest: bool = True,
        temp_tracker: TempPathTracker | None = None,
        test_id: str | None = None,
        step_cost_ns: int | None = None,
        sleep_jitter_pct: int | None = None,
        fail_on_unmanaged: bool = False,
        unmanaged_policy: str | None = None,
        forced_step: int | None = None,
        forced_tid: int | None = None,
        record_branch_points: bool = False,
        parent_events_path: str | Path | None = None,
        pass_fast: bool = False,
        debug: bool = False,
        turbo_prefix_until_step: int = 0,
        snapshot_keypoint_step: int | None = None,
        snapshot_control_pipe: str | None = None,
        target_bci_set: list[str] | tuple[str, ...] | None = None,
        use_stacklets: bool = False,
        checkpoint_step: int | None = None,
        checkpoint_callback: Callable[[int, Any], None] | None = None,
        parent_schedule: tuple[Any, list[ScheduleDecision]] | None = None,
        parent_events_text: str | None = None,
        parent_events_data: ParentEventsData | None = None,
        parent_meta_points: dict[int, int] | None = None,
        replay_reseed_after_step: int | None = None,
        replay_reseed_seed: int | None = None,
    ) -> None:
        self.schedule_writer = schedule_writer
        self.event_writer = event_writer
        try:
            self._init_body(
                mode=mode,
                strategy=strategy,
                seed=seed,
                depth=depth,
                max_steps=max_steps,
                timeout_virtual_ns=timeout_virtual_ns,
                project_root=project_root,
                fork_from_step=fork_from_step,
                parent_schedule_path=parent_schedule_path,
                unmanaged_block_ms=unmanaged_block_ms,
                exit_on_hang=exit_on_hang,
                detect_external_io=detect_external_io,
                fail_on_external_io=fail_on_external_io,
                fault_inject=fault_inject,
                virtual_cpus=virtual_cpus,
                timezone=timezone,
                locale=locale,
                granularity=granularity,
                clock_chaos=clock_chaos,
                clock_epoch_preset=clock_epoch_preset,
                listdir_shuffle=listdir_shuffle,
                hermetic_fs=hermetic_fs,
                fail_on_unhermetic_fs=fail_on_unhermetic_fs,
                gc_chaos=gc_chaos,
                test_order_seed=test_order_seed,
                check_state_leak=check_state_leak,
                detect_subprocess=detect_subprocess,
                detect_lock_cycles=detect_lock_cycles,
                detect_races=detect_races,
                check_resource_leaks=check_resource_leaks,
                cancel_chaos=cancel_chaos,
                seed_entropy=seed_entropy,
                pct_horizon=pct_horizon,
                conflict_sites=conflict_sites,
                spurious_wakeups=spurious_wakeups,
                stale_reads=stale_reads,
                timeout_chaos=timeout_chaos,
                interrupt_chaos=interrupt_chaos,
                collection_shuffle=collection_shuffle,
                check_static_mutation=check_static_mutation,
                detect_port_leaks=detect_port_leaks,
                detect_check_then_act=detect_check_then_act,
                detect_fragile_asserts=detect_fragile_asserts,
                detect_temp_collisions=detect_temp_collisions,
                first_concurrent_step=first_concurrent_step,
                last_concurrent_step=last_concurrent_step,
                record_manifest=record_manifest,
                temp_tracker=temp_tracker,
                test_id=test_id,
                step_cost_ns=step_cost_ns,
                sleep_jitter_pct=sleep_jitter_pct,
                fail_on_unmanaged=fail_on_unmanaged,
                unmanaged_policy=unmanaged_policy,
                forced_step=forced_step,
                forced_tid=forced_tid,
                record_branch_points=record_branch_points,
                parent_events_path=parent_events_path,
                pass_fast=pass_fast,
                debug=debug,
                turbo_prefix_until_step=turbo_prefix_until_step,
                snapshot_keypoint_step=snapshot_keypoint_step,
                snapshot_control_pipe=snapshot_control_pipe,
                target_bci_set=target_bci_set,
                use_stacklets=use_stacklets,
                checkpoint_step=checkpoint_step,
                checkpoint_callback=checkpoint_callback,
                parent_schedule=parent_schedule,
                parent_events_text=parent_events_text,
                parent_events_data=parent_events_data,
                parent_meta_points=parent_meta_points,
                replay_reseed_after_step=replay_reseed_after_step,
                replay_reseed_seed=replay_reseed_seed,
            )
        except BaseException:
            _close_writer_quietly(event_writer, discard=True)
            _close_writer_quietly(schedule_writer)
            raise

    def _init_body(
        self,
        *,
        mode: str,
        strategy: str,
        seed: int,
        depth: int,
        max_steps: int,
        timeout_virtual_ns: int,
        project_root: str | None,
        fork_from_step: int | None,
        parent_schedule_path: str | None,
        unmanaged_block_ms: int,
        exit_on_hang: bool,
        detect_external_io: bool,
        fail_on_external_io: bool,
        fault_inject: list[str] | tuple[str, ...] | set[str] | None,
        virtual_cpus: int,
        timezone: str,
        locale: str,
        granularity: str,
        clock_chaos: bool,
        clock_epoch_preset: str | None,
        listdir_shuffle: bool,
        hermetic_fs: bool,
        fail_on_unhermetic_fs: bool,
        gc_chaos: bool,
        test_order_seed: int | None,
        check_state_leak: bool,
        detect_subprocess: bool,
        detect_lock_cycles: bool,
        detect_races: bool,
        check_resource_leaks: bool,
        cancel_chaos: bool,
        seed_entropy: bool,
        pct_horizon: int | None,
        conflict_sites: list[str] | tuple[str, ...] | None,
        spurious_wakeups: bool,
        stale_reads: bool,
        timeout_chaos: bool,
        interrupt_chaos: bool,
        collection_shuffle: bool,
        check_static_mutation: bool,
        detect_port_leaks: bool,
        detect_check_then_act: bool,
        detect_fragile_asserts: bool,
        detect_temp_collisions: bool,
        first_concurrent_step: int | None,
        last_concurrent_step: int | None,
        record_manifest: bool,
        temp_tracker: TempPathTracker | None,
        test_id: str | None,
        step_cost_ns: int | None,
        sleep_jitter_pct: int | None,
        fail_on_unmanaged: bool,
        unmanaged_policy: str | None,
        forced_step: int | None,
        forced_tid: int | None,
        record_branch_points: bool,
        parent_events_path: str | Path | None,
        pass_fast: bool,
        debug: bool,
        turbo_prefix_until_step: int,
        snapshot_keypoint_step: int | None,
        snapshot_control_pipe: str | None,
        target_bci_set: list[str] | tuple[str, ...] | None,
        use_stacklets: bool,
        checkpoint_step: int | None,
        checkpoint_callback: Callable[[int, Any], None] | None,
        parent_schedule: tuple[Any, list[ScheduleDecision]] | None,
        parent_events_text: str | None,
        parent_events_data: ParentEventsData | None,
        parent_meta_points: dict[int, int] | None,
        replay_reseed_after_step: int | None,
        replay_reseed_seed: int | None,
    ) -> None:
        self.mode = "run" if mode == "check" else mode
        norm_strategy = str(strategy or "pct").strip().lower() or "pct"
        if norm_strategy == "pct_sync":
            norm_strategy = "pct-sync"
        if norm_strategy not in VALID_STRATEGIES and norm_strategy != "replay":
            raise ValueError(
                f"Unsupported strategy {norm_strategy!r}; expected one of {', '.join(VALID_STRATEGIES)}"
            )
        self.strategy = norm_strategy
        self._target_seed = seed
        self.seed = seed
        self.depth = max(1, depth)
        self.max_steps = max_steps
        self.timeout_virtual_ns = timeout_virtual_ns
        schedule_writer = self.schedule_writer
        event_writer = self.event_writer
        self.project_root = project_root
        self.fork_from_step = fork_from_step
        self.unmanaged_block_ms = unmanaged_block_ms
        self.exit_on_hang = exit_on_hang
        self.virtual_cpus: int = max(1, int(virtual_cpus))
        self.timezone: str = str(timezone or "UTC")
        self.locale: str = str(locale or "ROOT")
        self.granularity: str = str(granularity or "full").strip().lower() or "full"

        self.detect_external_io = bool(detect_external_io)
        self.fail_on_external_io = bool(fail_on_external_io)
        normalized_faults = tuple(
            dict.fromkeys(str(item).strip() for item in (fault_inject or ()) if str(item).strip())
        )
        for item in normalized_faults:
            if item not in VALID_FAULT_INJECT:
                raise ValueError(
                    f"Unsupported fault_inject mode {item!r}; expected one of {sorted(VALID_FAULT_INJECT)}"
                )
        self.fault_inject: tuple[str, ...] = normalized_faults
        # Explicit only (never via "all"): legacy random ready-index dispatch and
        # timer shuffling, which produce asyncio orders CPython cannot.
        self.asyncio_order_chaos: bool = "asyncio-order-chaos" in self.fault_inject
        # Asyncio liveness (note_asyncio_loop_turn): session-wide loop-turn budget and
        # per-loop zero-progress spin state ([spin_turns, last_virtual_ns]).
        self._asyncio_loop_turns: int = 0
        self._asyncio_spin_state: weakref.WeakKeyDictionary[Any, list[Any]] = weakref.WeakKeyDictionary()
        self.external_io_enabled: bool = bool(
            self.detect_external_io
            or self.fail_on_external_io
            or any(item != "asyncio-order-chaos" for item in self.fault_inject)
        )
        self._inject_net_latency: bool = "all" in self.fault_inject or "net-latency" in self.fault_inject
        self._inject_net_error: bool = "all" in self.fault_inject or "net-error" in self.fault_inject
        self._inject_proc_latency: bool = (
            "all" in self.fault_inject
            or "proc-latency" in self.fault_inject
            or "subprocess-slow" in self.fault_inject
            or "subprocess_slow" in self.fault_inject
        )
        self._inject_proc_error: bool = (
            "all" in self.fault_inject
            or "proc-error" in self.fault_inject
            or "subprocess-fail" in self.fault_inject
            or "subprocess_fail" in self.fault_inject
        )
        self.inject_tcp_partial_read: bool = (
            "all" in self.fault_inject
            or "tcp-partial-read" in self.fault_inject
            or "tcp_partial_read" in self.fault_inject
        )
        self._spawned_procs: list[tuple[Any, str, str]] = []
        self._session_child_pids: dict[int, int | None] = {}
        self._global_external_wait_depth: int = 0
        self._unmanaged_os_threads: dict[int, str] = {}
        self._baseline_os_idents: set[int] = set()

        self.clock_chaos: bool = bool(clock_chaos)
        self.clock_epoch_preset: str | None = (
            str(clock_epoch_preset).strip() if clock_epoch_preset and str(clock_epoch_preset).strip() else None
        )
        self.listdir_shuffle: bool = bool(listdir_shuffle)
        self.hermetic_fs: bool = bool(hermetic_fs)
        self.fail_on_unhermetic_fs: bool = bool(fail_on_unhermetic_fs)
        self.hermetic_fs_active: bool = bool(self.hermetic_fs or self.fail_on_unhermetic_fs)
        self.gc_chaos: bool = bool(gc_chaos)
        self._gc_count: int = 0
        self._gc_max_count: int = 16
        self._in_gc_chaos: set[int] = set()
        self.test_order_seed: int | None = int(test_order_seed) if test_order_seed is not None else None
        self.check_state_leak: bool = bool(check_state_leak)
        self.detect_subprocess: bool = bool(detect_subprocess)
        self.detect_lock_cycles: bool = bool(detect_lock_cycles)
        self.detect_races: bool = bool(detect_races)
        self.check_resource_leaks: bool = bool(check_resource_leaks)
        self.cancel_chaos: bool = bool(cancel_chaos)
        self.seed_entropy: bool = bool(seed_entropy)
        if pct_horizon is not None:
            pct_horizon_val = int(pct_horizon)
            if pct_horizon_val < 1:
                raise ValueError("pct_horizon must be >= 1")
            self.pct_horizon: int | None = pct_horizon_val
        else:
            self.pct_horizon = None
        self.conflict_sites: tuple[str, ...] = tuple(
            dict.fromkeys(str(s).strip() for s in (conflict_sites or ()) if str(s).strip())
        )
        self.spurious_wakeups: bool = bool(spurious_wakeups)
        self.stale_reads: bool = bool(stale_reads)
        self.timeout_chaos: bool = bool(timeout_chaos)
        self.interrupt_chaos: bool = bool(interrupt_chaos)
        self.collection_shuffle: bool = bool(collection_shuffle)
        self.check_static_mutation: bool = bool(check_static_mutation)
        self.detect_port_leaks: bool = bool(detect_port_leaks)
        self.detect_check_then_act: bool = bool(detect_check_then_act)
        self.detect_fragile_asserts: bool = bool(detect_fragile_asserts)
        self.detect_temp_collisions: bool = bool(detect_temp_collisions)
        self._cal_first_concurrent_step: int | None = (
            int(first_concurrent_step) if first_concurrent_step is not None else None
        )
        self._cal_last_concurrent_step: int | None = (
            int(last_concurrent_step) if last_concurrent_step is not None else None
        )
        self.first_concurrent_step: int | None = None
        self.last_concurrent_step: int | None = None
        self.record_manifest: bool = bool(record_manifest)
        self.temp_tracker: TempPathTracker | None = temp_tracker
        self.test_id: str | None = test_id
        if step_cost_ns is not None and int(step_cost_ns) < 0:
            raise ValueError("step_cost_ns must be >= 0")
        self.step_cost_ns: int = int(step_cost_ns) if step_cost_ns is not None else 0
        if sleep_jitter_pct is not None and int(sleep_jitter_pct) < 0:
            raise ValueError("sleep_jitter_pct must be >= 0")
        self.sleep_jitter_pct: int = int(sleep_jitter_pct) if sleep_jitter_pct is not None else 0
        self.fail_on_unmanaged: bool = bool(fail_on_unmanaged)
        self.unmanaged_policy: str | None = (
            str(unmanaged_policy).strip().lower()
            if unmanaged_policy is not None and str(unmanaged_policy).strip()
            else None
        )
        if forced_step is not None and int(forced_step) < 0:
            raise ValueError("forced_step must be >= 0")
        if forced_tid is not None and int(forced_tid) < 0:
            raise ValueError("forced_tid must be >= 0")
        self.forced_step: int | None = int(forced_step) if forced_step is not None else None
        self.forced_tid: int | None = int(forced_tid) if forced_tid is not None else None
        if replay_reseed_after_step is not None and int(replay_reseed_after_step) < 0:
            raise ValueError("replay_reseed_after_step must be >= 0")
        self.replay_reseed_after_step: int | None = (
            int(replay_reseed_after_step) if replay_reseed_after_step is not None else None
        )
        self.replay_reseed_seed: int | None = (
            int(replay_reseed_seed) if replay_reseed_seed is not None else None
        )
        self.record_branch_points: bool = bool(record_branch_points)
        self.pass_fast: bool = bool(pass_fast)
        self.debug: bool = bool(debug)
        turbo_val = int(turbo_prefix_until_step or 0)
        if turbo_val < 0:
            raise ValueError("turbo_prefix_until_step must be >= 0")
        self.turbo_prefix_until_step: int = turbo_val

        if snapshot_control_pipe is not None:
            pipe_str = str(snapshot_control_pipe).strip()
            self.snapshot_control_pipe: str | None = pipe_str if pipe_str else None
        else:
            env_pipe = _orig.orig_environ_get(os.environ, "REWIND_SNAPSHOT_CONTROL_PIPE")
            self.snapshot_control_pipe = env_pipe.strip() if env_pipe and env_pipe.strip() else None

        if snapshot_keypoint_step is not None:
            kp_val = int(snapshot_keypoint_step)
            if kp_val < 0:
                raise ValueError("snapshot_keypoint_step must be >= 0")
            self.snapshot_keypoint_step: int | None = kp_val
        else:
            env_kp = _orig.orig_environ_get(os.environ, "REWIND_SNAPSHOT_KEYPOINT_STEP")
            if env_kp is not None and env_kp.strip():
                kp_val = int(env_kp.strip())
                if kp_val < 0:
                    raise ValueError("REWIND_SNAPSHOT_KEYPOINT_STEP must be >= 0")
                self.snapshot_keypoint_step = kp_val
            elif self.snapshot_control_pipe is not None and self.mode == "fork" and fork_from_step is not None:
                self.snapshot_keypoint_step = int(fork_from_step)
            else:
                self.snapshot_keypoint_step = None
        self._snapshot_keypoint_done: bool = False
        self.target_bci_set: tuple[str, ...] = tuple(
            dict.fromkeys(str(s).strip() for s in (target_bci_set or ()) if str(s).strip())
        )
        self.use_stacklets: bool = bool(use_stacklets)
        self.stacklet_pool: StackletPool | None = StackletPool() if self.use_stacklets else None
        if checkpoint_step is not None and int(checkpoint_step) < 0:
            raise ValueError("checkpoint_step must be >= 0")
        self.checkpoint_step: int | None = int(checkpoint_step) if checkpoint_step is not None else None
        self._checkpoint_callback = checkpoint_callback
        self._checkpoint_fired: bool = False
        self._crash_slice: dict[str, Any] | None = None
        self._caller_loc_cache: dict[tuple[Any, int, bool], str] = {}
        self._forced_applied: bool = False
        self._forced_unreached_detail: str | None = None
        self._counterfactual_diverged: bool = False
        self._replay_tiebreak: bool = False
        self._branch_points: deque[tuple[int, int, tuple[int, ...], str, str]] = deque(maxlen=_MAX_BRANCH_POINTS)
        self._total_branch_points: int = 0
        self.had_unmanaged: bool = False
        self.replayable: bool = True
        self._timing_margin_woke: bool = False
        self._timing_margin_threads: list[str] = []
        self._owned_process_watchdog: ProcessWatchdog | None = None
        self.manifest: ManifestRecorder | None = (
            ManifestRecorder(project_root=self.project_root, run_dir=self.schedule_writer.path.parent)
            if self.record_manifest
            else None
        )

        rw_candidates: list[str] = [
            tempfile.gettempdir(),
            "/tmp",
            "/private/tmp",
            str(self.schedule_writer.path.parent),
        ]
        if self.project_root:
            rw_candidates.append(self.project_root)
        self._hermetic_rw_roots: tuple[str, ...] = tuple(
            dict.fromkeys(os.path.realpath(p) for p in rw_candidates if p)
        )
        ro_candidates: list[str] = [
            sys.prefix,
            sys.base_prefix,
            sys.exec_prefix,
            sys.base_exec_prefix,
            os.path.dirname(os.__file__),
            os.path.dirname(os.path.realpath(os.__file__)),
        ]
        for key in ("stdlib", "platstdlib"):
            p = sysconfig.get_path(key)
            if p:
                ro_candidates.append(p)
        self._hermetic_ro_roots: tuple[str, ...] = tuple(
            dict.fromkeys(os.path.realpath(p) for p in ro_candidates if p)
        )

        self._owner_pid: int = os.getpid()
        self._session_gen: int = _alloc_scheduler_gen()
        self._monitor: Any = None
        self._active_asyncio_tasks = 0
        self._last_concurrent_epoch = False
        self._sched_lock = _TrackedLock()
        self._threads: dict[int, ManagedThread] = {}
        self._threads_ordered: list[ManagedThread] = []
        self._os_to_managed: dict[int, ManagedThread] = {}
        self._worker_done_events: list[Any] = []
        self._next_tid: int = 1
        self.live_thread_count: int = 1
        self._next_thread_hash: int = 1

        self.current_step: int = 0
        self.sync_step: int = 0
        self.virtual_time_ns: int = 0
        self._clock_read_offset_ns: int = 0
        self._consecutive_time_polls: int = 0
        self._time_poll_advances: int = 0
        self._time_poll_quantum_ns: int = self._TIME_POLL_BASE_QUANTUM_NS
        self.base_wall_epoch_ns: int = resolve_base_wall_epoch_ns(self.clock_epoch_preset)
        self._wall_clock_skew_ns: int = 0
        self._wall_clock_reads: int = 0
        self._clock_jumped: bool = bool(self.clock_epoch_preset)
        self._has_unjoined_finished_threads: bool = False
        self._unjoined_finished_tids: set[int] = set()
        self._joined_tids: set[int] = set()
        self._active_tid: int | None = 0
        self._abort_requested: bool = False
        self._finished: bool = False
        self._last_step_wall_ns: int = _orig.orig_monotonic_ns()
        self._progress_counter: int = 0

        # Outcome tracking
        self.result_status: str | None = None
        self.failure_info: FailureInfo | None = None
        self._uncaught_thread_error: FailureInfo | None = None

        # Replay / Fork prefix state
        self._parent_decisions: list[ScheduleDecision] = []
        self._parent_seed: int = seed
        self._in_prefix: bool = False
        if self.mode in ("replay", "fork"):
            if parent_schedule is not None:
                # Pre-decoded by RewindSession before the output schedule.bin was opened (it may alias).
                header, self._parent_decisions = parent_schedule[0], list(parent_schedule[1])
            elif parent_schedule_path is None:
                raise ValueError(f"mode={self.mode} requires parent_schedule_path")
            else:
                header, self._parent_decisions = read_schedule_bin(parent_schedule_path)
            self._parent_seed = header.seed
            if self.mode == "replay":
                self._in_prefix = True
            elif self.mode == "fork":
                k = 0 if fork_from_step is None else fork_from_step
                self.fork_from_step = k
                self._in_prefix = k > 0

        # PRNGs & active execution seed: during replay or fork prefix (1..=K), use parent_seed
        # so sleep jitter, user RNG calls, asyncio timer ordering, and SOTA match the parent run.
        init_seed = self._parent_seed if self._in_prefix else self._target_seed
        self.seed = init_seed
        self._init_seed = init_seed
        self._reset_rngs_locked(init_seed)

        self._in_turbo_prefix: bool = self._is_in_turbo_prefix_locked()
        self._turbo_parent_events: list[tuple[int, int, str, str, str, str, str, str]] = []
        self._turbo_parent_raw: list[bytes | None] = []
        self._turbo_parent_idx: int = 0
        self._has_turbo_parent_events: bool = False
        self._turbo_diverge_step: int | None = None
        self._turbo_emitted_diag: set[tuple[int, str, str, str]] = set()
        self._turbo_replayed_diag_res: set[tuple[str, str]] = set()
        self._prefix_validator: _ReplayPrefixValidator | None = None
        self._parent_selector_yield_steps: set[int] = set()
        self._parent_thread_starts: dict[int, str] = {}
        self._replay_reseed_points: dict[int, int] = {}
        self._applied_reseed_steps: set[int] = set()
        self._recorded_reseed_points: list[tuple[int, int]] = []
        self._recorded_reseed_steps_set: set[int] = set()

        if self.mode in ("replay", "fork"):
            ev_data = parent_events_data
            if ev_data is None:
                ev_data = load_parent_events(
                    parent_events_path=parent_events_path,
                    parent_schedule_path=parent_schedule_path,
                    parent_events_text=parent_events_text,
                    collect_turbo_raw=self._in_turbo_prefix,
                    turbo_until=self.turbo_prefix_until_step,
                )
            parsed_parent_events: list[tuple[int, int, str, str, str, str, str, str]] = (
                list(ev_data.events) if ev_data is not None else []
            )
            parsed_parent_raw: list[bytes | None] = (
                list(ev_data.turbo_raw) if ev_data is not None else []
            )
            loaded_parent_events = ev_data is not None
            turbo_until = self.turbo_prefix_until_step

            for ev_step, _t, _tid, _kind, op, _loc, res, detail in parsed_parent_events:
                if op == "replay.reseed":
                    parsed_reseed = self._parse_reseed_event(ev_step, res, detail)
                    if parsed_reseed is not None:
                        self._replay_reseed_points[parsed_reseed[0]] = parsed_reseed[1]

            meta_points = (
                parent_meta_points
                if parent_meta_points is not None
                else load_parent_schedule_meta(parent_schedule_path)
            )
            self._replay_reseed_points.update(meta_points)

            if self.replay_reseed_after_step is not None:
                reseed_seed = self._target_seed if self.replay_reseed_seed is None else self.replay_reseed_seed
                self._replay_reseed_points[self.replay_reseed_after_step] = reseed_seed

            if self._in_prefix and loaded_parent_events:
                self._parent_selector_yield_steps = {
                    ev_step
                    for ev_step, _t, _tid, kind, op, _loc, _res, _detail in parsed_parent_events
                    if kind == "STEP" and op == "selector.yield"
                }
                self._parent_thread_starts = {
                    ev_step: ev_tid
                    for ev_step, _t, ev_tid, kind, op, _loc, _res, _detail in parsed_parent_events
                    if kind == "THREAD_START" and op == "thread.begin"
                }
                end_step: int | None = None
                if self.mode == "replay":
                    end_step = (self.forced_step - 1) if self.forced_step is not None else 10**18
                elif self.mode == "fork" and self.fork_from_step is not None and self.fork_from_step > 0:
                    end_step = (
                        min(self.fork_from_step, self.forced_step - 1)
                        if self.forced_step is not None
                        else self.fork_from_step
                    )
                if end_step is not None:
                    self._prefix_validator = _ReplayPrefixValidator(
                        parsed_parent_events,
                        end_step=end_step,
                        stop_after_end_decision=(
                            self.mode == "fork" and end_step == self.fork_from_step
                        ),
                    )

            if self._in_turbo_prefix and parsed_parent_events:
                self._turbo_parent_events = [
                    rec for rec in parsed_parent_events if rec[0] <= turbo_until
                ]
                self._turbo_parent_raw = [
                    raw
                    for rec, raw in zip(parsed_parent_events, parsed_parent_raw)
                    if rec[0] <= turbo_until
                ]
                if self._turbo_parent_events:
                    self._has_turbo_parent_events = True

            if 0 in self._replay_reseed_points:
                reseed0 = self._replay_reseed_points[0]
                self._applied_reseed_steps.add(0)
                self.seed = reseed0
                self._reset_rngs_locked(reseed0)
                self._sync_sota_seed_locked(reseed0)
                self._record_reseed_event_locked(0, reseed0)

        # PCT, Wakeup, Conflict & Starve state
        self._pct_initialized: bool = False
        self._pct_change_points: list[int] = []
        self._pct_cursor: int = 0
        self._pct_lowest_band: int = 0
        self._preferred_wakeup_tid: int | None = None
        self._wakeup_skip_steps: int = 0
        self._res_touch_tids: dict[str, set[int]] = {}
        self._dynamic_conflict_resources: set[str] = set()
        self._conflict_step: int = 0
        self._spurious_streaks: dict[tuple[int, str], int] = {}
        self._starve_victim_tid: int | None = None
        self._starve_remaining: int = 0
        self._starve_epoch: int = 0

        # Lock-order cycle detector state
        self._lock_order_graph: dict[str, dict[str, list[tuple[str, str, frozenset[str]]]]] = {}
        self._reported_lock_cycles: set[tuple[str, ...]] = set()

        # Passive data-race & check-then-act detector state
        self._queue_hb_vcs: dict[
            int, deque[tuple[list[int], dict[tuple[int, int], int]] | list[int]]
        ] = {}
        self._race_obj_ids: dict[int, str] = {}
        self._race_obj_keepalive: list[Any] = []
        self._race_obj_counter: dict[str, int] = {}
        self._race_accesses: dict[Any, list[Any]] = {}
        self._container_keys: dict[str, set[Any]] = {}
        self._reported_races: set[Any] = set()
        self._dynamic_conflict_locs: set[str] = set()
        self._cta_state: dict[Any, list[Any]] = {}
        self._reported_check_then_act: set[tuple[Any, str, str]] = set()

        # Resource leak, port leak, finalizer/asyncgen, assert/mtime/temp state
        self._baseline_fds: set[int] = set()
        self._baseline_fds_captured: bool = False
        self._tracked_thread_pools: list[tuple[Any, str]] = []
        self._tracked_sockets: list[tuple[weakref.ref[Any], str]] = []
        self._tracked_sockets_meta: dict[int, list[Any]] = {}
        self._port_leak_issues: list[tuple[str, str, str]] = []
        self._ephemeral_bound_ports: set[int] = set()
        self._tracked_finalizers: list[tuple[weakref.ref[Any], Any, str]] = []
        self._in_finalizer_drain: set[int] = set()
        self._tracked_asyncgens: dict[int, tuple[int, weakref.ref[Any]]] = {}
        self._next_asyncgen_seq: int = 0
        self._fragile_asserts: dict[str, tuple[float, float, float]] = {}
        self._reported_mtime_drifts: set[str] = set()
        self._temp_collisions: list[tuple[str, str]] = []
        self._reported_temp_collisions: set[str] = set()
        self._asyncio_task_ids: dict[int, str] = {}
        self._next_asyncio_task_id: int = 0
        self._asyncio_timer_tags: dict[int, tuple[str, str, int, weakref.ref[Any]]] = {}
        self._next_asyncio_timer_id: int = 0
        self._saw_multiple_asyncio_tasks: bool = False
        self._asyncio_task_nums: dict[int, int] = {}
        self._next_asyncio_task_num: int = 0
        self._reserved_eager_task_nums: dict[str, tuple[int, int]] = {}
        self._asyncio_future_nums: dict[int, int] = {}
        self._next_asyncio_future_num: int = 0
        self._asyncio_waitable_seqs: dict[int, int] = {}
        self._next_asyncio_waitable_seq: int = 0
        self._cf_future_nums: dict[int, int] = {}
        self._native_cf_waiters: dict[int, list[_NativeCfWaitTicket]] = {}
        self._actor_vcs: dict[tuple[int, int], dict[tuple[int, int], int]] = {}
        self._actor_locks: dict[tuple[int, int], list[str]] = {}
        self._actor_lock_release_epoch: dict[tuple[int, int], int] = {}
        self._asyncio_sync_vcs: dict[str, dict[tuple[int, int], int]] = {}
        self._asyncio_lock_owner: dict[str, tuple[int, int]] = {}
        self._asyncio_hb_res_ids: dict[int, str] = {}
        self._next_asyncio_hb_id: int = 0
        self._asyncio_future_done_vcs: dict[
            int, tuple[list[int], dict[tuple[int, int], int]]
        ] = {}
        self._pending_task_creator_vcs: dict[
            int, list[tuple[list[int], dict[tuple[int, int], int]]]
        ] = {}
        self._asyncio_cond_waiter_tickets: dict[
            tuple[int, int], tuple[list[int], dict[tuple[int, int], int]]
        ] = {}
        self._asyncio_cond_fallback_tickets: dict[
            int, deque[tuple[list[int], dict[tuple[int, int], int]]]
        ] = {}
        self.had_external_io: bool = False
        self._chaos_cancelled_tasks: set[str] = set()
        self._reported_orphan_tasks: set[str] = set()
        self._tracked_asyncio_loops: dict[int, weakref.ref[Any]] = {}
        self._chaos_cancel_count: int = 0
        self._asyncio_sync_res_ids: dict[int, str] = {}
        self._context_leaks: list[tuple[str, str, str]] = []
        self._dirty_worker_contexts: dict[int, tuple[str, str]] = {}
        self._asyncio_task_contexts: dict[int, tuple[weakref.ref[Any], str, str]] = {}
        self._asyncio_task_entry_ctx: dict[int, dict[Any, Any]] = {}
        self._dirty_asyncio_contexts: dict[int, tuple[weakref.ref[Any], str, str, str]] = {}

        # Logical resource registries (deterministic first-touch order)
        self._res_counters: dict[str, int] = {}
        self._lock_states: dict[int, LockState] = {}
        self._cond_states: dict[int, ConditionState] = {}
        self._event_states: dict[int, EventState] = {}
        self._sem_states: dict[int, SemaphoreState] = {}
        self._barrier_states: dict[int, BarrierState] = {}
        self._lock_objects: list[Any] = []  # keep strong refs while session is active
        self._lock_objs_by_id: dict[int, Any] = {}

        # Watchdog state
        self._watchdog_stop = _orig.orig_Event()
        self._watchdog_done = _orig.orig_Event()
        self._watchdog_started = False
        self.watchdog_ident: int | None = None

        # Register T0 (the main caller thread)
        t0_prio = (
            (0, self._sched_rng.next_u64())
            if (
                self.strategy in ("pct", "pct-sync", "wakeup", "conflict", "starve", "guided", "exhaustive", "surgical")
                or self._in_prefix
            )
            else (0, 0)
        )
        t0 = ManagedThread(
            tid=0,
            name="T0",
            cond=_orig.RawCondition(self._sched_lock),
            prio=t0_prio,
            os_thread_ident=_orig.orig_get_ident(),
            state="runnable",
            started_emitted=True,
            vc=[1],
            session_gen=self._session_gen,
        )
        self._threads[0] = t0
        self._threads_ordered = [t0]
        self._os_to_managed[t0.os_thread_ident] = t0

    # ------------------------------------------------------------------
    # Lifecycle & Watchdog
    # ------------------------------------------------------------------

    @property
    def _sched_lock_owner_tid(self) -> int | None:
        return self._sched_lock.owner_tid

    @property
    def finished(self) -> bool:
        return self._finished

    @property
    def active(self) -> bool:
        return get_active_scheduler() is self and not self._finished

    def _should_bypass_sync(self) -> bool:
        ident = _orig.orig_get_ident()
        return (
            self._sched_lock_owner_tid == ident
            or ident == self.watchdog_ident
            or ident in _INTERNAL_OS_IDENTS
            or not self.active
            or self.finished
        )

    def _reset_rngs_locked(self, seed: int) -> None:
        self._sched_rng = SplitMix64(seed ^ SCHED_SEED_MASK)
        self._user_rng = SplitMix64(seed ^ USER_SEED_MASK)
        self._user_gauss_next: float | None = None
        self._clock_rng = SplitMix64(seed ^ CLOCK_SEED_MASK)
        self._wall_chaos_rng = SplitMix64(seed ^ WALL_CHAOS_SEED_MASK)
        self._fs_rng = SplitMix64(seed ^ FS_SEED_MASK)
        self._gc_rng = SplitMix64(seed ^ GC_SEED_MASK)
        self._cancel_rng = SplitMix64(seed ^ CANCEL_CHAOS_SEED_MASK)
        self._entropy_rng = SplitMix64(seed ^ ENTROPY_SEED_MASK)
        self._spurious_rng = SplitMix64(seed ^ SPURIOUS_SEED_MASK)
        self._timeout_rng = SplitMix64(seed ^ TIMEOUT_CHAOS_SEED_MASK)
        self._async_sync_rng = SplitMix64(seed ^ ASYNC_SYNC_SEED_MASK)
        self._futures_rng = SplitMix64(seed ^ FUTURES_SEED_MASK)
        self._collection_rng = SplitMix64(seed ^ COLLECTION_SEED_MASK)

    def _sync_sota_seed_locked(self, new_seed: int) -> None:
        """Keep active SOTA config and chaos controllers synced across reseed boundaries."""
        sota_mod = sys.modules.get("rewindpy.detectors_sota")
        if sota_mod is None or not sota_mod.is_sota_enabled():
            return
        import dataclasses

        with sota_mod._SOTA_LOCK:
            cur_cfg = sota_mod._SOTA_CONFIG
            if cur_cfg.seed != new_seed:
                sota_mod._SOTA_CONFIG = dataclasses.replace(cur_cfg, seed=new_seed)
            if cur_cfg.fs_chaos:
                sota_mod._ACTIVE_FS_CHAOS = sota_mod.FsChaosController(seed=new_seed)
            if cur_cfg.dns_chaos:
                sota_mod._ACTIVE_DNS_CHAOS = sota_mod.DnsChaosController(seed=new_seed)

    @staticmethod
    def _parse_reseed_event(ev_step: int, res: str, detail: str) -> tuple[int, int] | None:
        return parse_reseed_event(ev_step, res, detail)

    def _record_reseed_event_locked(self, step: int, new_seed: int) -> None:
        if step in self._recorded_reseed_steps_set:
            return
        self._recorded_reseed_steps_set.add(step)
        self._recorded_reseed_points.append((step, new_seed))
        mt = self.get_managed_thread()
        tid_name = mt.name if mt is not None else "T0"
        self._emit_event_locked(
            step=step,
            t=self.virtual_time_ns,
            tid=tid_name,
            kind="STEP",
            op="replay.reseed",
            loc="",
            res=f"seed={new_seed}",
            detail=f"after_step={step} seed={new_seed}",
        )

    def _maybe_apply_replay_reseed_locked(self, step: int) -> None:
        if step in self._replay_reseed_points and step not in self._applied_reseed_steps:
            new_seed = self._replay_reseed_points[step]
            self._applied_reseed_steps.add(step)
            self.seed = new_seed
            self._reset_rngs_locked(new_seed)
            self._sync_sota_seed_locked(new_seed)
            self._spurious_streaks.clear()
            self._record_reseed_event_locked(step, new_seed)

    def _is_in_turbo_prefix_locked(self) -> bool:
        if self.detect_races or self.detect_check_then_act or self.detect_lock_cycles:
            return False
        return bool(
            self.turbo_prefix_until_step > 0
            and self._in_prefix
            and self.current_step < self.turbo_prefix_until_step
            and (
                self.mode == "replay"
                or (
                    self.mode == "fork"
                    and self.fork_from_step is not None
                    and self.current_step <= self.fork_from_step
                )
            )
        )

    def is_in_turbo_prefix(self) -> bool:
        return self._in_turbo_prefix

    def _turbo_eff_loc_locked(self, loc: str, caller_loc: str) -> str:
        if not loc and self._in_turbo_prefix and self._has_turbo_parent_events:
            return ""
        return loc or caller_loc

    @staticmethod
    def _extract_diag_conflict_locs(p_op: str, p_loc: str, p_detail: str) -> tuple[str, ...]:
        if p_op not in ("diag.data_race", "diag.check_then_act"):
            return ()
        locs: list[str] = []
        if p_loc:
            locs.append(p_loc)
        if p_detail:
            for token in p_detail.split():
                if "@" in token:
                    _, _, cand = token.partition("@")
                    if cand and cand not in locs:
                        locs.append(cand)
        return tuple(locs)

    def _emit_turbo_diag_record_locked(
        self,
        rec: tuple[int, int, str, str, str, str, str, str],
    ) -> None:
        p_step, p_t, p_tid, p_kind, p_op, p_loc, p_res, p_detail = rec
        if not p_op.startswith("diag."):
            return
        if p_step > self.turbo_prefix_until_step:
            return
        if self._turbo_diverge_step is not None and p_step >= self._turbo_diverge_step:
            return
        key = (p_step, p_op, p_res, p_detail)
        if key in self._turbo_emitted_diag:
            return
        self._turbo_emitted_diag.add(key)
        self._turbo_replayed_diag_res.add((p_op, p_res))
        for conflict_loc in self._extract_diag_conflict_locs(p_op, p_loc, p_detail):
            self._add_dynamic_conflict_loc(conflict_loc)
        self.event_writer.emit(
            step=p_step,
            t=p_t,
            tid=p_tid,
            kind=p_kind,
            op=p_op,
            loc=p_loc,
            res=p_res,
            detail=p_detail,
        )

    def _flush_turbo_diag_before_locked(
        self,
        max_step: int,
        *,
        stop_at_step: int | None = None,
    ) -> None:
        if not self._has_turbo_parent_events:
            return
        events = self._turbo_parent_events
        n = len(events)
        idx = self._turbo_parent_idx
        eff_max = min(max_step, self.turbo_prefix_until_step)
        if self._turbo_diverge_step is not None:
            eff_max = min(eff_max, self._turbo_diverge_step - 1)
        while idx < n:
            p_step = events[idx][0]
            if stop_at_step is not None:
                if p_step >= stop_at_step:
                    break
            elif p_step > eff_max:
                break
            if p_step <= eff_max and events[idx][4].startswith("diag."):
                self._emit_turbo_diag_record_locked(events[idx])
            idx += 1
        self._turbo_parent_idx = idx

    def _emit_event_locked(
        self,
        *,
        step: int,
        t: int,
        tid: str,
        kind: str,
        op: str = "",
        loc: str = "",
        res: str = "",
        detail: str = "",
    ) -> str:
        if kind == "EXTERNAL_IO":
            self.had_external_io = True
        if op.startswith("diag."):
            if (op, res) in self._turbo_replayed_diag_res:
                return loc
            if self._in_prefix and self._has_turbo_parent_events and step <= self.turbo_prefix_until_step:
                self._turbo_emitted_diag.add((step, op, res, detail))
            self.event_writer.emit(
                step=step,
                t=t,
                tid=tid,
                kind=kind,
                op=op,
                loc=loc,
                res=res,
                detail=detail,
            )
            return loc

        matched_raw_bytes: bytes | None = None
        if self._has_turbo_parent_events and self._turbo_parent_idx < len(self._turbo_parent_events):
            events = self._turbo_parent_events
            idx = self._turbo_parent_idx
            fast_rec = events[idx]
            if fast_rec[0] == step and fast_rec[2] == tid and fast_rec[3] == kind and fast_rec[4] == op:
                if not loc:
                    loc = fast_rec[5]
                if (
                    fast_rec[1] == t
                    and fast_rec[5] == loc
                    and fast_rec[6] == res
                    and fast_rec[7] == detail
                    and idx < len(self._turbo_parent_raw)
                ):
                    matched_raw_bytes = self._turbo_parent_raw[idx]
                self._turbo_parent_idx = idx + 1
            else:
                self._flush_turbo_diag_before_locked(step - 1, stop_at_step=step)
                n = len(events)
                idx = self._turbo_parent_idx
                scan = idx
                leading_diags: list[tuple[int, int, str, str, str, str, str, str]] = []
                while scan < n and events[scan][0] == step:
                    rec = events[scan]
                    _p_step, _p_t, p_tid, p_kind, p_op, p_loc, _p_res, _p_detail = rec
                    if p_tid == tid and p_kind == kind and p_op == op:
                        for drec in leading_diags:
                            self._emit_turbo_diag_record_locked(drec)
                        if not loc:
                            loc = p_loc
                        if (
                            _p_t == t
                            and p_loc == loc
                            and _p_res == res
                            and _p_detail == detail
                            and scan < len(self._turbo_parent_raw)
                        ):
                            matched_raw_bytes = self._turbo_parent_raw[scan]
                        idx = scan + 1
                        break
                    if p_op.startswith("diag."):
                        leading_diags.append(rec)
                    scan += 1
                self._turbo_parent_idx = idx
        if (
            self._in_prefix
            and self._prefix_validator is not None
            and not self._counterfactual_diverged
        ):
            try:
                self._prefix_validator.check(step, tid, kind, op, loc, res, detail)
            except Exception:
                pass
        if matched_raw_bytes is not None:
            self.event_writer.emit_preformatted_line(matched_raw_bytes)
        else:
            self.event_writer.emit(
                step=step,
                t=t,
                tid=tid,
                kind=kind,
                op=op,
                loc=loc,
                res=res,
                detail=detail,
            )
        return loc

    @staticmethod
    def _write_all_fd(fd: int, data: bytes) -> None:
        mv = memoryview(data)
        total = 0
        while total < len(mv):
            try:
                written = os.write(fd, mv[total:])
            except InterruptedError:
                continue
            if written <= 0:
                raise OSError("short write on snapshot control pipe")
            total += written

    @staticmethod
    def _read_line_fd(fd: int) -> str:
        buf = bytearray()
        while True:
            try:
                ch = _orig.orig_os_read(fd, 1)
            except InterruptedError:
                continue
            if not ch:
                break
            buf.extend(ch)
            if ch == b"\n":
                break
        return buf.decode("utf-8", errors="replace")

    @staticmethod
    def _parse_fd_token(token: str) -> int | None:
        s = token.strip()
        if s.lower().startswith("fd:"):
            s = s[3:].strip()
        if s.isdigit():
            return int(s)
        return None

    def _classify_fd_pair(self, fd_a: int, fd_b: int) -> tuple[int, int]:
        try:
            mode_a = fcntl.fcntl(fd_a, fcntl.F_GETFL) & os.O_ACCMODE
        except OSError:
            mode_a = -1
        try:
            mode_b = fcntl.fcntl(fd_b, fcntl.F_GETFL) & os.O_ACCMODE
        except OSError:
            mode_b = -1
        if mode_a == os.O_WRONLY and mode_b == os.O_RDONLY:
            return fd_a, fd_b
        if mode_b == os.O_WRONLY and mode_a == os.O_RDONLY:
            return fd_b, fd_a
        if mode_a == os.O_RDONLY and mode_b in (os.O_WRONLY, os.O_RDWR):
            return fd_b, fd_a
        if mode_b == os.O_RDONLY and mode_a in (os.O_WRONLY, os.O_RDWR):
            return fd_a, fd_b
        return fd_a, fd_b

    def _exchange_control_paths(self, from_path: str, to_path: str, message: bytes) -> str:
        wfd = _orig.orig_os_open(from_path, os.O_WRONLY)
        try:
            self._write_all_fd(wfd, message)
        finally:
            os.close(wfd)
        rfd = _orig.orig_os_open(to_path, os.O_RDONLY)
        try:
            return self._read_line_fd(rfd)
        finally:
            os.close(rfd)

    def _exchange_control_pipe(self, spec: str, message: bytes) -> str:
        s = spec.strip()
        if not s:
            raise ValueError("empty snapshot control pipe spec")

        # 1. Explicit key=value pairs (from_worker=...,to_worker=... | out=...,in=... | write=...,read=...)
        if "=" in s:
            kv: dict[str, str] = {}
            for part in s.split(","):
                k, sep, v = part.partition("=")
                if not sep:
                    continue
                kv[k.strip().lower().replace("-", "_")] = v.strip()
            from_spec = (
                kv.get("from_worker")
                or kv.get("fromworker")
                or kv.get("out")
                or kv.get("write")
            )
            to_spec = (
                kv.get("to_worker")
                or kv.get("toworker")
                or kv.get("in")
                or kv.get("read")
            )
            if not from_spec or not to_spec:
                raise ValueError(f"Invalid key=value snapshot control pipe spec: {spec!r}")
            from_fd = self._parse_fd_token(from_spec)
            to_fd = self._parse_fd_token(to_spec)
            if from_fd is not None and to_fd is not None:
                self._write_all_fd(from_fd, message)
                return self._read_line_fd(to_fd)
            return self._exchange_control_paths(from_spec, to_spec, message)

        # 2. FD pair: fd:<a,b> or <int>,<int>
        if s.lower().startswith("fd:"):
            rest = s[3:].strip()
            parts = [p.strip() for p in rest.split(",") if p.strip()]
            if len(parts) != 2 or not (parts[0].isdigit() and parts[1].isdigit()):
                raise ValueError(f"Invalid fd snapshot control pipe spec: {spec!r}")
            write_fd, read_fd = self._classify_fd_pair(int(parts[0]), int(parts[1]))
            self._write_all_fd(write_fd, message)
            return self._read_line_fd(read_fd)

        if "," in s:
            parts = [p.strip() for p in s.split(",", 1)]
            if len(parts) == 2 and parts[0].isdigit() and parts[1].isdigit():
                write_fd, read_fd = self._classify_fd_pair(int(parts[0]), int(parts[1]))
                self._write_all_fd(write_fd, message)
                return self._read_line_fd(read_fd)
            # 5. Two comma-separated paths <from_worker_path>,<to_worker_path>
            return self._exchange_control_paths(parts[0], parts[1], message)

        # 3. Single Unix domain socket path
        try:
            st = _orig.orig_os_stat(s)
        except OSError:
            st = None
        if st is not None and stat.S_ISSOCK(st.st_mode):
            sock = socket.socket.__new__(socket.socket)
            _orig.orig_socket_init(sock, socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                _orig.orig_socket_connect(sock, s)
                sfd = sock.fileno()
                self._write_all_fd(sfd, message)
                return self._read_line_fd(sfd)
            finally:
                _orig.orig_socket_close(sock)

        # 4. Directory path containing from_worker/to_worker or out/in
        if st is not None and stat.S_ISDIR(st.st_mode):
            d = Path(s)
            if (d / "from_worker").exists() and (d / "to_worker").exists():
                return self._exchange_control_paths(str(d / "from_worker"), str(d / "to_worker"), message)
            if (d / "out").exists() and (d / "in").exists():
                return self._exchange_control_paths(str(d / "out"), str(d / "in"), message)
            return self._exchange_control_paths(str(d / "from_worker"), str(d / "to_worker"), message)

        # 6. Single FIFO/file fallback
        rw_fd = _orig.orig_os_open(s, os.O_RDWR)
        try:
            self._write_all_fd(rw_fd, message)
            return self._read_line_fd(rw_fd)
        finally:
            os.close(rw_fd)

    def _snapshot_handshake_locked(self, step: int) -> None:
        if self.snapshot_control_pipe is None or self._snapshot_keypoint_done:
            return
        self.event_writer.flush()
        self.schedule_writer.flush()
        msg = f"SNAPSHOT_READY {step}\n".encode("utf-8")
        raw_reply = self._exchange_control_pipe(self.snapshot_control_pipe, msg)
        reply = raw_reply.strip()
        if not reply:
            raise RuntimeError(f"Unexpected EOF on snapshot control pipe at step {step}")
        parts = reply.split()
        cmd = parts[0].upper()
        if cmd == "CONTINUE":
            pass
        elif cmd == "RESTORE":
            if len(parts) < 2:
                raise ValueError(f"Invalid RESTORE control message: {reply!r}")
            new_seed = int(parts[1])
            new_forced_tid: int | None = None
            if len(parts) >= 3:
                raw_tid = parts[2].strip().lower()
                if raw_tid not in ("none", "-", "null"):
                    new_forced_tid = int(parts[2])
                    if new_forced_tid < 0:
                        raise ValueError(f"Invalid forced_tid in RESTORE control message: {parts[2]!r}")
            self.seed = new_seed
            self._target_seed = new_seed
            self._reset_rngs_locked(new_seed)
            self._sync_sota_seed_locked(new_seed)
            self._spurious_streaks.clear()
            self._starve_victim_tid = None
            self._starve_remaining = 0
            self._starve_epoch = 0
            self._replay_tiebreak = False
            self._preferred_wakeup_tid = None
            self._wakeup_skip_steps = 0
            self._pct_initialized = False
            self._pct_change_points = []
            self._pct_cursor = 0
            self._pct_lowest_band = 0
            self._in_prefix = False
            self._in_turbo_prefix = False
            self._turbo_parent_events.clear()
            self._turbo_parent_raw.clear()
            self._has_turbo_parent_events = False
            self._turbo_parent_idx = 0
            self._counterfactual_diverged = False
            self._forced_applied = False
            self._forced_unreached_detail = None
            if new_forced_tid is not None:
                self.forced_step = step
                self.forced_tid = new_forced_tid
            else:
                self.forced_step = None
                self.forced_tid = None
            base_step = step if new_forced_tid is not None else max(0, step - 1)
            if self.strategy in ("pct", "pct-sync", "wakeup", "conflict", "starve", "guided", "exhaustive", "surgical"):
                for tid in sorted(self._threads.keys()):
                    t = self._threads[tid]
                    if t.state != "finished":
                        t.prio = (0, self._sched_rng.next_u64())
                if self.strategy in ("pct", "guided", "exhaustive", "surgical"):
                    self._init_pct_locked(base_step=base_step)
                elif self.strategy == "pct-sync":
                    self._init_pct_locked(base_step=self.sync_step)
                elif self.strategy == "conflict":
                    self._init_pct_locked(base_step=self._conflict_step)
                elif self.strategy == "wakeup" and self.seed > 0:
                    self._init_pct_locked(base_step=self.sync_step)
        else:
            raise ValueError(f"Unrecognized snapshot control command: {reply!r}")
        self._last_step_wall_ns = _orig.orig_monotonic_ns()
        self._snapshot_keypoint_done = True

    def start(self) -> None:
        self._baseline_os_idents = {
            t.ident for t in _orig.orig_enumerate() if t.ident is not None
        }
        cur_ident = _orig.orig_get_ident()
        if cur_ident is not None:
            self._baseline_os_idents.add(cur_ident)
        baseline_fds = _list_open_fds()
        self._baseline_fds = self._snapshot_open_fds()
        self._baseline_fds_captured = baseline_fds is not None
        try:
            _set_active_scheduler(self)
            if get_active_process_watchdog() is None:
                env_ppid = resolve_parent_pid()
                env_wall_ms = resolve_wall_timeout_ms(default_ms=0)
                env_watch_stdin = should_watch_stdin_eof(default_piped=False)
                if env_ppid is not None or env_wall_ms > 0 or env_watch_stdin:
                    pw = ProcessWatchdog(
                        parent_pids=(env_ppid,) if env_ppid is not None else (),
                        wall_timeout_ms=env_wall_ms,
                        watch_stdin=env_watch_stdin,
                        wall_grace_ms=2000 if env_wall_ms >= 5000 else 0,
                    )
                    self._owned_process_watchdog = pw
                    set_active_process_watchdog(pw)
            with self._sched_lock:
                self._emit_event_locked(
                    step=0,
                    t=0,
                    tid="T0",
                    kind="RUN_START",
                    op="start",
                    loc="",
                    res="",
                    detail=f"seed={self._init_seed}",
                )
                if self.test_order_seed is not None:
                    self._emit_event_locked(
                        step=0,
                        t=0,
                        tid="T0",
                        kind="RANDOM",
                        op="test.order_shuffle",
                        loc="",
                        res="",
                        detail=f"seed={self.test_order_seed}",
                    )
                if (
                    self.snapshot_keypoint_step == 0
                    and self.snapshot_control_pipe is not None
                    and not self._snapshot_keypoint_done
                ):
                    self._snapshot_handshake_locked(0)
                self._last_step_wall_ns = _orig.orig_monotonic_ns()
            if self.unmanaged_block_ms > 0:
                self._watchdog_started = True
                try:
                    _orig.orig_start_new_thread(self._watchdog_loop, ())
                except BaseException:
                    self._watchdog_started = False
                    raise
        except BaseException:
            self.rollback()
            raise

    def rollback(self) -> None:
        """Roll back scheduler, watchdogs, and active registration after startup failure."""
        self._watchdog_stop.set()
        if self._watchdog_started and _orig.orig_get_ident() != self.watchdog_ident:
            self._watchdog_done.wait(timeout=0.5)
        self._watchdog_started = False
        self._stop_owned_process_watchdog()
        with self._sched_lock:
            self._abort_requested = True
            self._finished = True
            self._in_turbo_prefix = False
            self._sync_outstanding_locks_to_fallback_locked()
            self._active_tid = None
            for t in self._threads.values():
                t.cond.notify_all()
        self._monitor = None
        if self.stacklet_pool is not None:
            try:
                self.stacklet_pool.close()
            except Exception:
                pass
        if get_active_scheduler() is self:
            _set_active_scheduler(None)
        self._clear_heavy_state_after_finish()

    def _watchdog_loop(self) -> None:
        ident = _orig.orig_get_ident()
        self.watchdog_ident = ident
        register_internal_os_thread(ident)
        try:
            poll_sec = min(0.05, max(0.01, self.unmanaged_block_ms / 4000.0))
            threshold_ns = self.unmanaged_block_ms * 1_000_000
            last_active_tid: int | None = None
            last_frame_sig: tuple[Any, int] | None = None
            last_progress: int = self._progress_counter
            probe_armed = False
            while not self._watchdog_stop.wait(poll_sec):
                just_armed_over_threshold = False
                with self._sched_lock:
                    if self._finished or self._abort_requested or self._active_tid is None:
                        return
                    now_ns = _orig.orig_monotonic_ns()
                    active_tid = self._active_tid
                    mt = self._threads.get(active_tid)
                    active_os_tid = mt.os_thread_ident if mt else None

                    frame_sig: tuple[Any, int] | None = None
                    if active_os_tid is not None:
                        frames = None
                        frame = None
                        try:
                            frames = sys._current_frames()
                            frame = frames.get(active_os_tid)
                            if frame is not None:
                                frame_sig = (frame.f_code, frame.f_lasti)
                        except Exception:
                            frame_sig = None
                        finally:
                            # Release frame references before wait(poll_sec) so GC can collect T0 locals.
                            frame = None
                            frames = None
                            del frame, frames

                    if active_tid != last_active_tid:
                        last_active_tid = active_tid
                        last_frame_sig = frame_sig
                        last_progress = self._progress_counter
                        self._last_step_wall_ns = now_ns
                        probe_armed = False
                        continue

                    cur_progress = self._progress_counter
                    if cur_progress != last_progress:
                        last_progress = cur_progress
                        last_frame_sig = frame_sig
                        self._last_step_wall_ns = now_ns
                        probe_armed = False
                        continue

                    if frame_sig is not None and frame_sig != last_frame_sig:
                        last_frame_sig = frame_sig
                        self._last_step_wall_ns = now_ns
                        probe_armed = False
                        continue

                    if (mt is not None and mt.external_wait_depth > 0) or self._global_external_wait_depth > 0:
                        self._last_step_wall_ns = now_ns
                        probe_armed = False
                        continue

                    if not probe_armed and frame_sig is not None and self._monitor is not None:
                        arm_probe = getattr(self._monitor, "arm_watchdog_probe", None)
                        if arm_probe is not None and arm_probe(frame_sig[0]):
                            probe_armed = True
                            if (now_ns - self._last_step_wall_ns) > threshold_ns:
                                just_armed_over_threshold = True

                    elapsed_ns = now_ns - self._last_step_wall_ns
                    if elapsed_ns <= threshold_ns:
                        continue
                if just_armed_over_threshold:
                    _orig.orig_sleep(0.005)
                with self._sched_lock:
                    if self._finished or self._abort_requested or self._active_tid is None:
                        return
                    if self._active_tid != last_active_tid or self._progress_counter != last_progress:
                        last_active_tid = self._active_tid
                        last_progress = self._progress_counter
                        last_frame_sig = None
                        self._last_step_wall_ns = _orig.orig_monotonic_ns()
                        probe_armed = False
                        continue
                    now_ns = _orig.orig_monotonic_ns()
                    active_tid = self._active_tid
                    mt = self._threads.get(active_tid)
                    active_os_tid = mt.os_thread_ident if mt else None
                    elapsed_ns = now_ns - self._last_step_wall_ns
                    if elapsed_ns <= threshold_ns:
                        continue
                    loc_str = mt.loc if mt else ""
                    loc_info = self._sample_frame_location(active_os_tid, loc_str)
                    others = [
                        t
                        for t in sorted(self._threads.values(), key=lambda x: x.tid)
                        if t.state == "runnable" and t.tid != active_tid and not t.yielded_by_watchdog
                    ]
                    if not self.fail_on_unmanaged and others:
                        self.had_unmanaged = True
                        self.replayable = False
                        chosen = max(others, key=lambda t: (t.prio, -t.tid))
                        ev_loc = f"{loc_info.file}:{loc_info.line}" if loc_info else loc_str
                        self._emit_event_locked(
                            step=self.current_step,
                            t=self.virtual_time_ns,
                            tid=f"T{active_tid}",
                            kind="UNMANAGED",
                            op="blocking",
                            loc=ev_loc,
                            res=chosen.name,
                            detail="watchdog_handoff",
                        )
                        if mt is not None:
                            mt.yielded_by_watchdog = True
                            self._demote_pct_priority_locked(mt)
                        self._active_tid = chosen.tid
                        self._last_step_wall_ns = now_ns
                        last_active_tid = chosen.tid
                        last_frame_sig = None
                        last_progress = self._progress_counter
                        probe_armed = False
                        chosen.cond.notify()
                        continue

                    elapsed_ms = elapsed_ns // 1_000_000
                    self._trigger_unmanaged_locked(
                        kind="unmanaged_blocking",
                        tid_name=f"T{active_tid}",
                        loc_info=loc_info,
                        message=f"Thread T{active_tid} blocked in unmanaged native/C call for {elapsed_ms}ms (>{self.unmanaged_block_ms}ms)",
                        detail="blocked",
                    )
                    target_ident = active_os_tid

                # Try to interrupt blocked Python thread via async exception
                if target_ident is not None:
                    self._inject_async_abort(target_ident)

                if self.exit_on_hang:
                    # Give async exc a brief chance to unwind cleanly, then flush & halt
                    _orig.orig_sleep(0.08)
                    self._emergency_flush_and_halt()
                return
        finally:
            unregister_internal_os_thread(ident)
            self._watchdog_done.set()

    def _sample_frame_location(self, os_ident: int | None, fallback_loc: str) -> LocationInfo | None:
        if os_ident is not None:
            try:
                frame = sys._current_frames().get(os_ident)
                while frame is not None:
                    fname = frame.f_code.co_filename
                    if "rewindpy" not in fname:
                        rel = normalize_loc(fname, None, self.project_root)
                        return LocationInfo(file=rel, line=frame.f_lineno, function=frame.f_code.co_name)
                    frame = frame.f_back
            except Exception:
                pass
        if fallback_loc and ":" in fallback_loc:
            f, _, lno = fallback_loc.rpartition(":")
            try:
                return LocationInfo(file=f, line=int(lno), function="")
            except ValueError:
                pass
        return None

    def _inject_async_abort(self, os_ident: int) -> None:
        try:
            ctypes.pythonapi.PyThreadState_SetAsyncExc(
                ctypes.c_ulong(os_ident),
                ctypes.py_object(RewindAbortError),
            )
        except Exception:
            pass

    def _emergency_flush_and_halt(self) -> None:
        # Called only in worker subprocess mode when a C syscall refuses to unwind.
        try:
            self.event_writer.emit(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid="T0",
                kind="RUN_END",
                op="unmanaged_error",
                loc="",
                res="",
                detail="halted_on_unmanaged_blocking",
            )
            event_hash = self.event_writer.close()
            self.schedule_writer.close()
            from .protocol import WorkerResult, write_worker_result
            res = WorkerResult(
                status="unmanaged_error",
                exit_code=1,
                steps=self.current_step,
                virtual_time_ns=self.virtual_time_ns,
                event_count=self.event_writer.count,
                event_hash=event_hash,
                failure=self.failure_info,
                first_concurrent_step=self.first_concurrent_step,
                last_concurrent_step=self.last_concurrent_step,
                had_unmanaged=True,
                replayable=False,
                unmanaged_threads_observed=self.unmanaged_threads_observed,
                unmanaged_thread_names=self.unmanaged_thread_names,
            )
            write_worker_result(self.schedule_writer.path.parent / ".worker_result.json", res)
        except Exception:
            pass
        try:
            terminate_tracked_child_processes()
        except Exception:
            pass
        import os
        os._exit(1)

    def _trigger_unmanaged_locked(
        self,
        *,
        kind: str,
        tid_name: str,
        loc_info: LocationInfo | None,
        message: str,
        detail: str,
    ) -> None:
        self.had_unmanaged = True
        self.replayable = False
        self._in_turbo_prefix = False
        if self._abort_requested:
            return
        loc_str = f"{loc_info.file}:{loc_info.line}" if loc_info else ""
        self._emit_event_locked(
            step=self.current_step,
            t=self.virtual_time_ns,
            tid=tid_name,
            kind="UNMANAGED",
            op="blocking" if kind == "unmanaged_blocking" else "thread",
            loc=loc_str,
            res="",
            detail=detail,
        )
        self.result_status = "unmanaged_error"
        self.failure_info = FailureInfo(
            kind=kind,
            message=message,
            step=self.current_step,
            thread=tid_name,
            location=loc_info,
        )
        self._abort_requested = True
        self._active_tid = None
        for t in self._threads.values():
            t.cond.notify_all()

    @property
    def unmanaged_threads_observed(self) -> int | None:
        return len(self._unmanaged_os_threads) if self._unmanaged_os_threads else None

    @property
    def unmanaged_thread_names(self) -> list[str] | None:
        return list(self._unmanaged_os_threads.values()) if self._unmanaged_os_threads else None

    def report_unmanaged_thread(self, os_ident: int, filename: str, lineno: int, funcname: str) -> None:
        loc_file = normalize_loc(filename, None, self.project_root)
        loc_info = LocationInfo(file=loc_file, line=lineno, function=funcname)
        tname = f"unmanaged:{os_ident}"
        for t in _orig.orig_enumerate():
            if t.ident == os_ident:
                tname = t.name or tname
                break
        label = f"{os_ident} ({tname})" if tname != f"unmanaged:{os_ident}" else str(os_ident)
        with self._sched_lock:
            self._unmanaged_os_threads.setdefault(os_ident, tname)
            self._trigger_unmanaged_locked(
                kind="unmanaged_thread",
                tid_name=f"unmanaged:{os_ident}",
                loc_info=loc_info,
                message=f"Unmanaged OS thread {label} entered monitored code at {loc_file}:{lineno}",
                detail=f"os_ident={os_ident}",
            )

    def _stop_owned_process_watchdog(self) -> None:
        wd = self._owned_process_watchdog
        if wd is None:
            return
        self._owned_process_watchdog = None
        if get_active_process_watchdog() is wd:
            set_active_process_watchdog(None)
        wd.stop()

    def finish(self, exc: BaseException | None = None) -> tuple[str, int, FailureInfo | None, str, int]:
        """Finalize run, wake remaining threads, flush artifacts, and return outcome tuple."""
        self._watchdog_stop.set()
        if self._watchdog_started and _orig.orig_get_ident() != self.watchdog_ident:
            self._watchdog_done.wait(timeout=0.5)
        self._stop_owned_process_watchdog()

        pre_exc_failure: FailureInfo | None = None
        if exc is not None and not isinstance(exc, RewindAbortError):
            pre_exc_failure = self._build_exception_failure(exc, tid_name="T0")

        with self._sched_lock:
            aborted_early = self._abort_requested
            self._finished = True
            self._in_turbo_prefix = False
            self._sync_outstanding_locks_to_fallback_locked()
            if self.result_status is None:
                if isinstance(exc, RewindAbortError):
                    # Status should already be set; fallback to error if not
                    self.result_status = "error"
                    self.failure_info = FailureInfo(kind="exception", message="Run aborted", step=self.current_step)
                elif pre_exc_failure is not None:
                    pre_exc_failure.step = self.current_step
                    self.failure_info = pre_exc_failure
                    self.result_status = "harness_error" if self.failure_info.kind == "harness_error" else "fail"
                elif self._uncaught_thread_error is not None:
                    self.failure_info = self._uncaught_thread_error
                    self.result_status = "harness_error" if self.failure_info.kind == "harness_error" else "fail"
                else:
                    self.result_status = "pass"
                    self.failure_info = None
            if self._prefix_validator is not None:
                div: tuple[int, str, str] | None = None
                if self.result_status in ("pass", "fail", "deadlock"):
                    div = self._prefix_validator.check_complete()
                elif (
                    self.result_status == "timeout"
                    and not self._counterfactual_diverged
                    and self._prefix_validator.mismatch is not None
                ):
                    div = self._prefix_validator.mismatch
                if div is not None:
                    div_step, expected, actual = div
                    self.result_status = "divergence"
                    self.failure_info = FailureInfo(
                        kind="divergence",
                        message=f"Schedule divergence at step {div_step}: expected {expected}, got {actual}",
                        step=div_step,
                        divergence=DivergenceInfo(step=div_step, expected=expected, actual=actual),
                    )
            if (
                self._in_prefix
                and not self._counterfactual_diverged
                and self.result_status in ("pass", "fail", "deadlock")
                and (
                    (self.mode == "replay" and self.current_step < len(self._parent_decisions))
                    or (
                        self.mode == "fork"
                        and self.fork_from_step is not None
                        and self.fork_from_step > 0
                        and self.current_step < min(self.fork_from_step, len(self._parent_decisions))
                    )
                )
            ):
                # The program finished before consuming the recorded prefix schedule: it took a
                # different path (e.g. fewer asyncio loop turns), so this is not a replay (F-PY-13).
                step = self.current_step + 1
                rec = self._parent_decisions[self.current_step]
                expected = f"T{rec.thread_id} kind={rec.decision_kind} (unconsumed recorded decision)"
                actual = f"run ended at step {self.current_step} ({self.result_status})"
                self.result_status = "divergence"
                self.failure_info = FailureInfo(
                    kind="divergence",
                    message=f"Schedule divergence at step {step}: expected {expected}, got {actual}",
                    step=step,
                    divergence=DivergenceInfo(step=step, expected=expected, actual=actual),
                )
            if self.forced_step is not None and self.result_status in ("pass", "fail"):
                if self.current_step < self.forced_step:
                    div_step = self.forced_step
                    expected = (
                        f"forced decision at step {self.forced_step} (T{self.forced_tid})"
                        if self.forced_tid is not None
                        else f"forced decision at step {self.forced_step}"
                    )
                    actual = (
                        f"run ended at step {self.current_step} before reaching "
                        f"forcedStep={self.forced_step} ({self.result_status})"
                    )
                    self.result_status = "divergence"
                    self.failure_info = FailureInfo(
                        kind="divergence",
                        message=f"Forced decision unreached at step {div_step}: expected {expected}, got {actual}",
                        step=div_step,
                        divergence=DivergenceInfo(step=div_step, expected=expected, actual=actual),
                    )
                elif self.forced_tid is not None and not self._forced_applied:
                    div_step = self.forced_step
                    expected = f"forced decision T{self.forced_tid} at step {self.forced_step}"
                    actual = (
                        self._forced_unreached_detail
                        or f"forced thread T{self.forced_tid} was not applied at step {self.forced_step}"
                    )
                    self.result_status = "divergence"
                    self.failure_info = FailureInfo(
                        kind="divergence",
                        message=f"Forced decision not applied at step {div_step}: expected {expected}, got {actual}",
                        step=div_step,
                        divergence=DivergenceInfo(step=div_step, expected=expected, actual=actual),
                    )

            self._abort_requested = True
            self._active_tid = None
            for t in self._threads.values():
                t.cond.notify_all()

        try:
            # Wait briefly for worker OS threads to exit cleanly
            for done_ev in list(self._worker_done_events):
                done_ev.wait(timeout=0.25)

            for t in _orig.orig_enumerate():
                t_ident = t.ident
                if t_ident is None:
                    continue
                os_mt = self._os_to_managed.get(t_ident)
                if (
                    t_ident in self._baseline_os_idents
                    or (os_mt is not None and os_mt.state != "finished")
                    or t_ident in _INTERNAL_OS_IDENTS
                    or getattr(t, "_is_rewind_internal", False)
                ):
                    continue
                if hasattr(t, "_rewind_started") and not t.is_alive():
                    continue
                self._unmanaged_os_threads.setdefault(t_ident, t.name or f"unmanaged:{t_ident}")

            _set_active_scheduler(None)
            self._cleanup_and_check_spawned_procs()
            if self.detect_port_leaks:
                self._check_and_cleanup_port_leaks()
            if self.check_resource_leaks:
                self._check_and_cleanup_resource_leaks()
            if self.detect_temp_collisions and self._temp_collisions and self.result_status == "pass":
                first_msg, first_loc = self._temp_collisions[0]
                self.result_status = "fail"
                self.failure_info = FailureInfo(
                    kind="temp_collision",
                    message=first_msg,
                    step=self.current_step,
                    thread="T0",
                    location=self._parse_loc_info(first_loc),
                )
            if self.cancel_chaos and not aborted_early:
                for loop_ref in list(self._tracked_asyncio_loops.values()):
                    loop = loop_ref()
                    if loop is not None and not loop.is_closed():
                        self._check_orphan_asyncio_tasks_impl(loop)

            status = self.result_status or "error"
            if status != "pass" and self._timing_margin_woke:
                if self.failure_info is None:
                    self.failure_info = FailureInfo(
                        kind=status,
                        message="Run failed after step-cost virtual time woke a timer",
                        step=self.current_step,
                        thread="T0",
                    )
                if not self.failure_info.detail:
                    self.failure_info.detail = "timing_margin"
                elif "timing_margin" not in self.failure_info.detail:
                    self.failure_info.detail = f"{self.failure_info.detail};timing_margin"
                meta = dict(self.failure_info.metadata) if self.failure_info.metadata else {}
                tags = list(meta.get("tags", [])) if isinstance(meta.get("tags"), list) else []
                if "timing_margin" not in tags:
                    tags.append("timing_margin")
                meta["timing_margin"] = True
                meta["tags"] = tags
                meta["woke_threads"] = list(self._timing_margin_threads)
                self.failure_info.metadata = meta
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid="T0",
                    kind="STEP",
                    op="step_cost.timing_margin",
                    loc="",
                    res="timing_margin",
                    detail=f"step_cost_ns={self.step_cost_ns}",
                )
            if status == "pass" and self._fragile_asserts:
                for f_loc, (elapsed, threshold, margin_pct) in sorted(self._fragile_asserts.items()):
                    self._emit_event_locked(
                        step=self.current_step,
                        t=self.virtual_time_ns,
                        tid="T0",
                        kind="STEP",
                        op="diag.fragile_assert",
                        loc=f_loc,
                        res="timing_margin",
                        detail="margin_lt_10pct",
                    )
                    warnings.warn(
                        f"Fragile timing assertion at {f_loc or '<unknown>'}: "
                        f"elapsed={elapsed:.4f}s vs threshold={threshold:.4f}s (margin={margin_pct:.1f}%)",
                        RuntimeWarning,
                        stacklevel=2,
                    )

            exit_code = 0 if status == "pass" else (2 if status == "divergence" else 1)

            if self._has_turbo_parent_events:
                self._flush_turbo_diag_before_locked(min(self.current_step, self.turbo_prefix_until_step))

            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid="T0",
                kind="RUN_END",
                op=status,
                loc="",
                res="",
                detail=f"steps={self.current_step} vtime_ns={self.virtual_time_ns}",
            )
            discard_events = bool(
                self.pass_fast
                and not self.debug
                and self.mode == "run"
                and status == "pass"
                and not aborted_early
            )
            event_hash = self.event_writer.close(discard=discard_events)
            event_count = self.event_writer.count
            self.schedule_writer.close()
            if self._recorded_reseed_points and hasattr(self.schedule_writer, "path"):
                try:
                    meta_path = self.schedule_writer.path.with_name("schedule_meta.json")
                    last_k, last_seed = self._recorded_reseed_points[-1]
                    meta_payload = {
                        "replayReseedAfterStep": last_k,
                        "replayReseedSeed": last_seed,
                        "reseedPoints": [
                            {"afterStep": k, "seed": s}
                            for k, s in self._recorded_reseed_points
                        ],
                    }
                    meta_text = json.dumps(meta_payload, indent=2, sort_keys=True) + "\n"
                    with _orig.suspend_blockbuster():
                        _orig.orig_os_makedirs(meta_path.parent, exist_ok=True)
                        with _orig.orig_builtins_open(meta_path, "w", encoding="utf-8", newline="\n") as fp:
                            fp.write(meta_text)
                except OSError:
                    pass
            if self.manifest is not None:
                try:
                    self.manifest.write_manifest(self.schedule_writer.path.parent / "manifest.json")
                except Exception:
                    pass
            if self.failure_info is not None and self._crash_slice is not None:
                meta = dict(self.failure_info.metadata) if self.failure_info.metadata else {}
                meta["crashSlice"] = self._crash_slice
                self.failure_info.metadata = meta

            if self._should_write_branch_points(status):
                try:
                    self._write_branch_points_file(status)
                except Exception:
                    pass
            self._clear_heavy_state_after_finish()
            return status, exit_code, self.failure_info, event_hash, event_count
        finally:
            if self.stacklet_pool is not None:
                try:
                    self.stacklet_pool.close()
                except Exception:
                    pass
            self._stop_owned_process_watchdog()
            _set_active_scheduler(None)

    def _clear_heavy_state_after_finish(self) -> None:
        self._lock_objects.clear()
        self._lock_objs_by_id.clear()
        self._race_obj_keepalive.clear()
        if self.pass_fast or self.exit_on_hang:
            self._race_accesses.clear()
            self._cta_state.clear()
        self._parent_decisions.clear()
        self._parent_selector_yield_steps.clear()
        self._parent_thread_starts.clear()
        self._prefix_validator = None
        self._turbo_parent_events.clear()
        self._turbo_parent_raw.clear()
        self._turbo_emitted_diag.clear()
        self._turbo_replayed_diag_res.clear()
        self._caller_loc_cache.clear()
        self._worker_done_events.clear()
        self._tracked_sockets_meta.clear()
        self._tracked_sockets.clear()
        self._tracked_finalizers.clear()
        self._tracked_thread_pools.clear()
        self._actor_locks.clear()
        self._actor_lock_release_epoch.clear()
        self._asyncio_sync_vcs.clear()
        self._asyncio_lock_owner.clear()
        self._asyncio_hb_res_ids.clear()
        self._asyncio_future_done_vcs.clear()
        self._pending_task_creator_vcs.clear()
        self._asyncio_cond_waiter_tickets.clear()
        self._asyncio_cond_fallback_tickets.clear()
        self._asyncio_timer_tags.clear()

    def _should_write_branch_points(self, status: str) -> bool:
        return bool(
            self.record_branch_points
            or status != "pass"
            or (self.forced_step is not None and self.forced_tid is not None)
        )

    def _build_branch_points_payload(self, status: str) -> dict[str, Any]:
        return {
            "schemaVersion": BRANCH_POINTS_SCHEMA,
            "status": status,
            "forcedStep": self.forced_step,
            "forcedTid": self.forced_tid,
            "forcedApplied": self._forced_applied,
            "totalBranchPoints": self._total_branch_points,
            "maxBranchPoints": _MAX_BRANCH_POINTS,
            "truncated": self._total_branch_points > len(self._branch_points),
            "branchPoints": [
                {
                    "step": step,
                    "chosenTid": chosen_tid,
                    "alternatives": list(alternatives),
                    "loc": bp_loc,
                    "op": bp_op,
                }
                for (step, chosen_tid, alternatives, bp_loc, bp_op) in self._branch_points
            ],
        }

    def _write_branch_points_file(self, status: str) -> None:
        out = self.schedule_writer.path.parent / "branch_points.json"
        tmp = out.with_suffix(".json.tmp")
        payload = json.dumps(self._build_branch_points_payload(status), indent=2, sort_keys=True) + "\n"
        with _orig.suspend_blockbuster():
            _orig.orig_os_makedirs(out.parent, exist_ok=True)
            with _orig.orig_builtins_open(tmp, "w", encoding="utf-8", newline="\n") as fp:
                fp.write(payload)
            _orig.orig_os_replace(tmp, out)

    _BLOCKBUSTER_SKIP_FRAME_SUBSTRS = (
        "/blockbuster/",
        "blockbuster.py",
        "posixpath.py",
        "ntpath.py",
        "genericpath.py",
        "threading.py",
    )

    def _is_rewindpy_origin_blocking_error(self, exc: BaseException) -> bool:
        if type(exc).__name__ != "BlockingError":
            return False
        tb = exc.__traceback__
        frames = traceback.extract_tb(tb) if tb is not None else []
        for fs in reversed(frames):
            norm = fs.filename.replace("\\", "/")
            if any(s in norm for s in self._BLOCKBUSTER_SKIP_FRAME_SUBSTRS):
                continue
            return "/rewindpy/" in norm or "rewindpy/" in norm
        return False

    def _build_exception_failure(
        self, exc: BaseException, tid_name: str, step: int | None = None
    ) -> FailureInfo:
        try:
            is_rewindpy_blocking = self._is_rewindpy_origin_blocking_error(exc)
        except BaseException:
            is_rewindpy_blocking = False
        try:
            explicit_kind = getattr(exc, "_rewind_failure_kind", None)
        except BaseException:
            explicit_kind = None
        if explicit_kind == "harness_error" or is_rewindpy_blocking:
            kind = "harness_error"
        else:
            kind = "assertion" if isinstance(exc, AssertionError) else "exception"
        loc_info: LocationInfo | None = None
        tb = exc.__traceback__
        frames = traceback.extract_tb(tb) if tb is not None else []
        fallback_rewindpy_loc: LocationInfo | None = None
        for fs in reversed(frames):
            norm = fs.filename.replace("\\", "/")
            if is_rewindpy_blocking and any(s in norm for s in self._BLOCKBUSTER_SKIP_FRAME_SUBSTRS):
                continue
            if "rewindpy" not in fs.filename:
                loc_info = LocationInfo(
                    file=normalize_loc(fs.filename, None, self.project_root),
                    line=fs.lineno or 0,
                    function=fs.name,
                )
                break
            if is_rewindpy_blocking and fallback_rewindpy_loc is None:
                fallback_rewindpy_loc = LocationInfo(
                    file=normalize_loc(fs.filename, None, self.project_root),
                    line=fs.lineno or 0,
                    function=fs.name,
                )
        if loc_info is None and is_rewindpy_blocking:
            loc_info = fallback_rewindpy_loc
        exc_name = type(exc).__name__
        try:
            exc_text = str(exc)
        except BaseException:
            exc_text = ""
        if is_rewindpy_blocking:
            msg = (
                f"{exc_name} (raised inside rewindpy): {exc_text}"
                if exc_text
                else f"{exc_name} (raised inside rewindpy)"
            )
        else:
            msg = f"{exc_name}: {exc_text}" if exc_text else exc_name
        return FailureInfo(
            kind=kind,
            message=msg,
            step=self.current_step if step is None else step,
            thread=tid_name,
            location=loc_info,
        )

    # ------------------------------------------------------------------
    # Thread Management & Identity
    # ------------------------------------------------------------------

    def get_managed_thread(self, os_ident: int | None = None) -> ManagedThread | None:
        ident = _orig.orig_get_ident() if os_ident is None else os_ident
        mt = self._os_to_managed.get(ident)
        if mt is not None and mt.state == "finished":
            return None
        return mt

    def current_tid_name(self) -> str:
        mt = self.get_managed_thread()
        return mt.name if mt is not None else "T0"

    def is_managed_os_thread(self, os_ident: int) -> bool:
        mt = self._os_to_managed.get(os_ident)
        return mt is not None and getattr(mt, "state", None) != "finished"

    def is_internal_os_thread(self, os_ident: int) -> bool:
        return os_ident in _INTERNAL_OS_IDENTS

    def has_uncaught_thread_error(self) -> bool:
        return self._uncaught_thread_error is not None

    def all_other_threads_blocked_without_deadline(self) -> bool:
        with self._sched_lock:
            caller = self.get_managed_thread()
            caller_tid = caller.tid if caller is not None else None
            for t in self._threads.values():
                if t.tid == caller_tid or t.state == "finished":
                    continue
                if t.state == "runnable":
                    return False
                if t.state == "sleeping" and t.wake_time_ns is not None:
                    return False
                if t.state == "blocked" and t.deadline_ns is not None:
                    return False
            return True

    def _abort_uncaught_thread_error_locked(self) -> None:
        err = self._uncaught_thread_error
        if err is None:
            return
        self._in_turbo_prefix = False
        self.result_status = "harness_error" if err.kind == "harness_error" else "fail"
        self.failure_info = err
        self._abort_requested = True
        self._active_tid = None
        for t in self._threads.values():
            t.cond.notify_all()
        raise RewindAbortError()

    def abort_if_uncaught_thread_error(self) -> None:
        with self._sched_lock:
            self._abort_uncaught_thread_error_locked()

    def next_thread_hash_id(self) -> int:
        with self._sched_lock:
            val = self._next_thread_hash
            self._next_thread_hash += 1
            return val

    def set_monitor(self, monitor: Any) -> None:
        self._monitor = monitor

    def set_active_asyncio_tasks(self, count: int) -> None:
        # Attributed to the calling thread's running loop (loop-less callers keep a slot of their own),
        # so one loop's count can no longer overwrite or zero another live loop's tasks.
        events = sys.modules.get("asyncio.events")
        get_running = getattr(events, "_get_running_loop", None)
        self.set_asyncio_loop_task_count(get_running() if get_running is not None else None, count)

    def set_asyncio_loop_task_count(self, loop: Any, count: int, *, delta: bool = False) -> None:
        """Record ``loop``'s active-task count (or add ``delta``) and publish the sum over all loops."""
        with self._sched_lock:
            counts = self.__dict__.get("_asyncio_loop_task_counts")
            if counts is None:
                counts = self._asyncio_loop_task_counts = weakref.WeakKeyDictionary()
            key: Any = loop if loop is not None else self
            try:
                new = max(0, (counts.get(key, 0) if delta else 0) + count)
                if new:
                    counts[key] = new
                else:
                    counts.pop(key, None)
            except TypeError:
                counts[self] = max(0, count)
            self._active_asyncio_tasks = sum(counts.values())
            if self._active_asyncio_tasks > 1:
                self._saw_multiple_asyncio_tasks = True
        self._update_concurrency_epoch()

    def _update_concurrency_epoch(self) -> None:
        race_active = self.detect_races or self.detect_check_then_act
        concurrent = (
            self.live_thread_count > 1
            or self._active_asyncio_tasks > 1
            or (race_active and self._has_unjoined_finished_threads)
        )
        if concurrent != self._last_concurrent_epoch:
            self._last_concurrent_epoch = concurrent
            notify = getattr(self._monitor, "on_concurrency_epoch_changed", None)
            if notify is not None:
                notify(concurrent)

    def _add_dynamic_conflict_loc(self, loc: str) -> None:
        if loc not in self._dynamic_conflict_locs:
            self._dynamic_conflict_locs.add(loc)
            notify = getattr(self._monitor, "on_dynamic_conflict_loc_added", None)
            if notify is not None:
                notify(loc)

    def start_thread(self, thread_obj: Any, caller_loc: str = "") -> ManagedThread:
        ready_event = _orig.orig_Event()
        done_event = _orig.orig_Event()
        with self._sched_lock:
            if self._abort_requested:
                raise RewindAbortError()
            caller = self.get_managed_thread()
            if caller is None:
                raise RewindAbortError()

            tid = self._next_tid
            prev_next_tid = tid
            self._next_tid += 1
            prev_caller_vc = list(caller.vc)
            has_prev_managed = hasattr(thread_obj, "_managed")
            prev_managed = getattr(thread_obj, "_managed", None)
            has_prev_rewind_managed = hasattr(thread_obj, "_rewind_managed")
            prev_rewind_managed = getattr(thread_obj, "_rewind_managed", None)
            is_orig_thread_obj = not hasattr(thread_obj, "_rewind_started")
            creator_actor: tuple[int, int] | None = None
            prev_creator_actor_seq: int | None = None
            prio = (
                (0, self._sched_rng.next_u64())
                if (
                    self.strategy in ("pct", "pct-sync", "wakeup", "conflict", "starve", "guided", "exhaustive", "surgical")
                    or self._in_prefix
                )
                else (0, 0)
            )
            child_vc: list[int] = []
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                child_vc = list(caller.vc)
                self._vc_ensure(child_vc, tid)
                child_vc[tid] = 1
                creator_task_num = self._current_asyncio_task_num_locked()
                if creator_task_num > 0:
                    creator_actor = (caller.tid, creator_task_num)
                    creator_actor_vc = self._get_actor_vc_locked(caller, creator_task_num)
                    self._sync_caller_vc_into_actor_locked(caller, creator_actor, creator_actor_vc)
                    child_actor_vc = dict(creator_actor_vc)
                    for (tid_idx, tnum), val in creator_actor_vc.items():
                        if tnum == 0 and val > 0:
                            self._vc_ensure(child_vc, tid_idx)
                            if val > child_vc[tid_idx]:
                                child_vc[tid_idx] = val
                    for tid_idx, val in enumerate(child_vc):
                        if val > 0:
                            k = (tid_idx, 0)
                            if val > child_actor_vc.get(k, 0):
                                child_actor_vc[k] = val
                    self._actor_vcs[(tid, 0)] = child_actor_vc
                    prev_creator_actor_seq = creator_actor_vc.get(creator_actor)
                    creator_actor_vc[creator_actor] = (prev_creator_actor_seq or 0) + 1
                self._vc_inc(caller.vc, caller.tid)
            mt = ManagedThread(
                tid=tid,
                name=f"T{tid}",
                cond=_orig.RawCondition(self._sched_lock),
                prio=prio,
                state="runnable",
                loc=self._target_entry_loc(thread_obj, caller_loc),
                os_done_event=done_event,
                daemon=bool(getattr(thread_obj, "daemon", False)),
                vc=child_vc,
                session_gen=self._session_gen,
                in_bootstrap=True,
            )
            self._threads[tid] = mt
            if not self._threads_ordered or tid > self._threads_ordered[-1].tid:
                self._threads_ordered.append(mt)
            else:
                self._threads_ordered.append(mt)
                self._threads_ordered.sort(key=lambda x: x.tid)
            thread_obj._managed = mt
            if is_orig_thread_obj:
                thread_obj._rewind_managed = mt
            self.live_thread_count += 1
            self._worker_done_events.append(done_event)
            try:
                _orig.orig_start_new_thread(self._child_thread_entry, (mt, thread_obj, ready_event, done_event))
            except BaseException:
                self._cleanup_failed_start_locked(
                    mt=mt,
                    thread_obj=thread_obj,
                    done_event=done_event,
                    creator_actor=creator_actor,
                    prev_creator_actor_seq=prev_creator_actor_seq,
                    caller=caller,
                    prev_caller_vc=prev_caller_vc,
                    prev_next_tid=prev_next_tid,
                    has_prev_managed=has_prev_managed,
                    prev_managed=prev_managed,
                    has_prev_rewind_managed=has_prev_rewind_managed,
                    prev_rewind_managed=prev_rewind_managed,
                    is_orig_thread_obj=is_orig_thread_obj,
                )
                raise

        self._update_concurrency_epoch()
        # Wait outside _sched_lock for child OS thread to register ident
        try:
            ready_event.wait()
        except BaseException:
            with self._sched_lock:
                os_tid = mt.os_thread_ident
                if os_tid is not None and self._os_to_managed.get(os_tid) is mt:
                    self._os_to_managed.pop(os_tid, None)
                if mt.state != "finished":
                    mt.state = "finished"
                    self.live_thread_count = max(0, self.live_thread_count - 1)
                mt.cond.notify_all()
            raise

        if mt.bootstrap_error is not None:
            init_err = mt.bootstrap_error
            with self._sched_lock:
                self._cleanup_failed_start_locked(
                    mt=mt,
                    thread_obj=thread_obj,
                    done_event=done_event,
                    creator_actor=creator_actor,
                    prev_creator_actor_seq=prev_creator_actor_seq,
                    caller=caller,
                    prev_caller_vc=prev_caller_vc,
                    prev_next_tid=prev_next_tid,
                    has_prev_managed=has_prev_managed,
                    prev_managed=prev_managed,
                    has_prev_rewind_managed=has_prev_rewind_managed,
                    prev_rewind_managed=prev_rewind_managed,
                    is_orig_thread_obj=is_orig_thread_obj,
                )
            self._update_concurrency_epoch()
            done_event.wait(timeout=1.0)
            raise init_err

        with self._sched_lock:
            if self._abort_requested:
                raise RewindAbortError()
            eff_loc = self._turbo_eff_loc_locked(caller_loc, caller.loc)
            eff_loc = self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="THREAD_CREATE",
                op="thread.start",
                loc=eff_loc,
                res=mt.name,
                detail="",
            )
            if not caller_loc and eff_loc:
                caller_loc = eff_loc
            if not mt.loc and eff_loc:
                mt.loc = eff_loc
            self._record_wakeup_locked([mt.tid])
            self._schedule_decision_locked(
                caller=caller,
                decision_kind=DECISION_YIELD,
                op="thread.start",
                loc=eff_loc,
                res=mt.name,
            )
        self.maybe_run_gc_chaos(loc=caller_loc)
        return mt

    def _target_entry_loc(self, thread_obj: Any, fallback: str) -> str:
        target = getattr(thread_obj, "_target", None) or getattr(thread_obj, "function", None)
        code = getattr(target, "__code__", None)
        if code is not None:
            return normalize_loc(code.co_filename, code.co_firstlineno, self.project_root)
        run_fn = getattr(type(thread_obj), "run", None)
        code = getattr(run_fn, "__code__", None)
        if code is not None and "rewindpy" not in code.co_filename:
            return normalize_loc(code.co_filename, code.co_firstlineno, self.project_root)
        return fallback

    def _deadline_ns(self, timeout: float | None) -> int | None:
        if timeout is None:
            return None
        if timeout <= 0:
            return self.virtual_time_ns
        return self.virtual_time_ns + max(1, math.ceil(timeout * 1_000_000_000))

    def _cleanup_failed_start_locked(
        self,
        *,
        mt: ManagedThread,
        thread_obj: Any,
        done_event: Any,
        creator_actor: tuple[int, int] | None,
        prev_creator_actor_seq: int | None,
        caller: ManagedThread,
        prev_caller_vc: list[int],
        prev_next_tid: int,
        has_prev_managed: bool,
        prev_managed: Any,
        has_prev_rewind_managed: bool,
        prev_rewind_managed: Any,
        is_orig_thread_obj: bool,
    ) -> None:
        tid = mt.tid
        os_tid = mt.os_thread_ident
        if os_tid is not None and self._os_to_managed.get(os_tid) is mt:
            self._os_to_managed.pop(os_tid, None)
        if mt.state != "finished":
            mt.state = "finished"
            self.live_thread_count = max(0, self.live_thread_count - 1)
        mt.cond.notify_all()
        self._threads.pop(tid, None)
        if self._threads_ordered and self._threads_ordered[-1] is mt:
            self._threads_ordered.pop()
        else:
            try:
                self._threads_ordered.remove(mt)
            except ValueError:
                pass
        try:
            self._worker_done_events.remove(done_event)
        except ValueError:
            pass
        self._actor_vcs.pop((tid, 0), None)
        if creator_actor is not None:
            creator_vc_map = self._actor_vcs.get(creator_actor)
            if creator_vc_map is not None:
                if prev_creator_actor_seq is None:
                    creator_vc_map.pop(creator_actor, None)
                else:
                    creator_vc_map[creator_actor] = prev_creator_actor_seq
        caller.vc = prev_caller_vc
        if self._next_tid == tid + 1:
            self._next_tid = prev_next_tid
        if has_prev_managed:
            thread_obj._managed = prev_managed
        else:
            try:
                delattr(thread_obj, "_managed")
            except AttributeError:
                pass
        if is_orig_thread_obj:
            if has_prev_rewind_managed:
                thread_obj._rewind_managed = prev_rewind_managed
            else:
                try:
                    delattr(thread_obj, "_rewind_managed")
                except AttributeError:
                    pass

    def _child_thread_entry(self, mt: ManagedThread, thread_obj: Any, ready_event: Any, done_event: Any) -> None:
        ident = _orig.orig_get_ident()
        active_lock = getattr(threading, "_active_limbo_lock", None)
        active_map = getattr(threading, "_active", None)
        prev_active = None
        added_to_active = False
        ready_signaled = False
        bootstrap_failed = False
        try:
            try:
                native_id = _orig.orig_get_native_id()
                with self._sched_lock:
                    if self._abort_requested or self._finished or mt.state == "finished":
                        return
                    mt.os_thread_ident = ident
                    mt.os_native_id = native_id
                    self._os_to_managed[ident] = mt

                if active_map is not None:
                    if active_lock is not None:
                        with active_lock:
                            prev_active = active_map.get(ident)
                            active_map[ident] = thread_obj
                            added_to_active = True
                    else:
                        prev_active = active_map.get(ident)
                        active_map[ident] = thread_obj
                        added_to_active = True

                if not isinstance(thread_obj, type) and hasattr(thread_obj, "_ident"):
                    try:
                        thread_obj._ident = ident
                        if hasattr(thread_obj, "_native_id"):
                            thread_obj._native_id = mt.os_native_id
                    except AttributeError:
                        pass
            except BaseException as exc:
                bootstrap_failed = True
                mt.bootstrap_error = exc
                return
            finally:
                mt.in_bootstrap = False
                if not ready_signaled:
                    ready_signaled = True
                    ready_event.set()

            with self._sched_lock:
                while self._active_tid != mt.tid and not self._abort_requested:
                    mt.cond.wait()
                if self._abort_requested:
                    return
                self._last_step_wall_ns = _orig.orig_monotonic_ns()

            trace_fn = threading.gettrace() if hasattr(threading, "gettrace") else getattr(threading, "_trace_hook", None)
            if trace_fn is not None:
                sys.settrace(trace_fn)
            try:
                run_body = getattr(thread_obj, "_rewind_run_body", None)
                if run_body is not None:
                    run_body()
                else:
                    ctx = getattr(thread_obj, "_context", None)
                    if ctx is not None:
                        ctx.run(thread_obj.run)
                    else:
                        thread_obj.run()
            finally:
                if trace_fn is not None:
                    sys.settrace(None)
        except RewindAbortError:
            pass
        except BaseException as exc:
            custom_hook = getattr(threading, "excepthook", None)
            default_hook = getattr(threading, "__excepthook__", None)
            is_pytest_hook = _is_pytest_excepthook(custom_hook)
            if (
                isinstance(exc, Exception)
                and custom_hook is not None
                and custom_hook is not default_hook
                and not is_pytest_hook
            ):
                try:
                    args = threading.ExceptHookArgs((type(exc), exc, exc.__traceback__, thread_obj))
                    custom_hook(args)
                except RewindAbortError:
                    pass
                except BaseException as hook_exc:
                    failure = self._build_exception_failure(hook_exc, tid_name=mt.name)
                    with self._sched_lock:
                        if self._uncaught_thread_error is None:
                            failure.step = self.current_step
                            self._uncaught_thread_error = failure
            else:
                failure = self._build_exception_failure(exc, tid_name=mt.name)
                with self._sched_lock:
                    if self._uncaught_thread_error is None:
                        failure.step = self.current_step
                        self._uncaught_thread_error = failure
        finally:
            if added_to_active and active_map is not None:
                if active_lock is not None:
                    with active_lock:
                        if active_map.get(ident) is thread_obj:
                            if prev_active is not None:
                                active_map[ident] = prev_active
                            else:
                                active_map.pop(ident, None)
                else:
                    if active_map.get(ident) is thread_obj:
                        if prev_active is not None:
                            active_map[ident] = prev_active
                        else:
                            active_map.pop(ident, None)
            try:
                if hasattr(thread_obj, "_is_stopped"):
                    thread_obj._is_stopped = True
            except Exception:
                pass
            if bootstrap_failed:
                with self._sched_lock:
                    if self._os_to_managed.get(ident) is mt:
                        self._os_to_managed.pop(ident, None)
                    if mt.state != "finished":
                        mt.state = "finished"
                        self.live_thread_count = max(0, self.live_thread_count - 1)
            else:
                self._thread_exit(mt)
            done_event.set()

    def _thread_exit(self, mt: ManagedThread) -> None:
        try:
            self._finish_thread(mt)
        finally:
            self._update_concurrency_epoch()

    def _finish_thread(self, mt: ManagedThread) -> None:
        with self._sched_lock:
            os_tid = mt.os_thread_ident
            if os_tid is not None and self._os_to_managed.get(os_tid) is mt:
                self._os_to_managed.pop(os_tid, None)
            if mt.state == "finished":
                return
            mt.state = "finished"
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                mt.exit_vc = list(mt.vc)
            if mt.tid != 0 and mt.tid not in self._joined_tids:
                self._unjoined_finished_tids.add(mt.tid)
                self._has_unjoined_finished_threads = True
            self.live_thread_count = max(0, self.live_thread_count - 1)
            # Wake any join() waiters
            woken_join_tids: list[int] = []
            for wtid in mt.join_waiters:
                w = self._threads.get(wtid)
                if w is not None and w.state == "blocked" and w.blocked_res == f"join:{mt.name}":
                    w.state = "runnable"
                    w.blocked_res = ""
                    w.deadline_ns = None
                    woken_join_tids.append(wtid)
            mt.join_waiters.clear()

            if self._abort_requested or self._finished:
                if self._active_tid == mt.tid:
                    self._active_tid = None
                return

            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=mt.name,
                kind="THREAD_END",
                op="thread.exit",
                loc=mt.loc,
                res="",
                detail="",
            )

            if self._active_tid == mt.tid:
                any_remaining = any(t.state != "finished" for t in self._threads.values())
                if any_remaining:
                    if woken_join_tids:
                        self._record_wakeup_locked(woken_join_tids)
                    self._schedule_decision_locked(
                        caller=mt,
                        decision_kind=DECISION_THREAD_EXIT,
                        op="thread.exit",
                        loc=mt.loc,
                        wait_for_turn=False,
                    )
                else:
                    self._active_tid = None

    def _merge_joined_thread_vc_locked(self, caller: ManagedThread, mt: ManagedThread) -> None:
        self._merge_vc(caller.vc, mt.exit_vc)
        target_actor_vc = self._actor_vcs.get((mt.tid, 0))
        task_num = self._current_asyncio_task_num_locked()
        if target_actor_vc is not None or task_num > 0:
            actor_key = (caller.tid, task_num)
            actor_vc = self._get_actor_vc_locked(caller, task_num)
            self._sync_caller_vc_into_actor_locked(caller, actor_key, actor_vc)
            if target_actor_vc is not None:
                self._merge_actor_vc(actor_vc, target_actor_vc)
                for (tid_idx, tnum), val in target_actor_vc.items():
                    if tnum == 0 and val > 0:
                        self._vc_ensure(caller.vc, tid_idx)
                        if val > caller.vc[tid_idx]:
                            caller.vc[tid_idx] = val

    def join_thread(self, mt: ManagedThread, timeout: float | None = None, loc: str = "") -> None:
        did_yield = False
        stale_done_event: Any = None
        unjoined_cleared = False
        early_return = False
        with self._sched_lock:
            caller = self._require_caller_locked()
            if mt.session_gen != self._session_gen or self._threads.get(mt.tid) is not mt:
                if mt.state == "finished" or mt.os_done_event is None:
                    return
                stale_done_event = mt.os_done_event
            else:
                if mt is caller or mt.tid == caller.tid:
                    raise RuntimeError("cannot join current thread")
                if mt.state == "finished":
                    if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                        self._merge_joined_thread_vc_locked(caller, mt)
                    if mt.tid != 0:
                        prev_unjoined = self._has_unjoined_finished_threads
                        self._joined_tids.add(mt.tid)
                        self._unjoined_finished_tids.discard(mt.tid)
                        self._has_unjoined_finished_threads = bool(self._unjoined_finished_tids)
                        if prev_unjoined and not self._has_unjoined_finished_threads:
                            unjoined_cleared = True
                    caller.join_epoch += 1
                    caller.joined_epochs[mt.tid] = caller.join_epoch
                    early_return = True
                if not early_return:
                    deadline_ns = self._deadline_ns(timeout)
                    timed_out = False
                    eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)

                    while mt.state != "finished":
                        if deadline_ns is not None and self.virtual_time_ns >= deadline_ns:
                            timed_out = True
                            break
                        caller.state = "blocked"
                        caller.blocked_res = f"join:{mt.name}"
                        caller.deadline_ns = deadline_ns
                        caller.timed_out = False
                        if caller.tid not in mt.join_waiters:
                            mt.join_waiters.append(caller.tid)
                        eff_loc = self._emit_event_locked(
                            step=self.current_step,
                            t=self.virtual_time_ns,
                            tid=caller.name,
                            kind="SYNC_BLOCK",
                            op="thread.join",
                            loc=eff_loc,
                            res=mt.name,
                            detail="",
                        )
                        did_yield = True
                        self._schedule_decision_locked(
                            caller=caller,
                            decision_kind=DECISION_YIELD,
                            op="thread.join",
                            loc=eff_loc,
                            res=mt.name,
                        )
                        if caller.timed_out:
                            caller.timed_out = False
                            timed_out = True
                            break
                    if not timed_out and mt.state == "finished":
                        if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                            self._merge_joined_thread_vc_locked(caller, mt)
                        if mt.tid != 0:
                            prev_unjoined = self._has_unjoined_finished_threads
                            self._joined_tids.add(mt.tid)
                            self._unjoined_finished_tids.discard(mt.tid)
                            self._has_unjoined_finished_threads = bool(self._unjoined_finished_tids)
                            if prev_unjoined and not self._has_unjoined_finished_threads:
                                unjoined_cleared = True
                        caller.join_epoch += 1
                        caller.joined_epochs[mt.tid] = caller.join_epoch
        if unjoined_cleared:
            self._update_concurrency_epoch()
        if early_return:
            return
        if stale_done_event is not None:
            self.enter_external_wait()
            try:
                stale_done_event.wait(timeout=timeout)
            finally:
                self.exit_external_wait()
            return
        if did_yield:
            self.maybe_run_gc_chaos(loc=loc)

    # ------------------------------------------------------------------
    # Preemption & Virtual Clock
    # ------------------------------------------------------------------

    def yield_point(
        self,
        op: str = "line",
        loc: str = "",
        kind: str = "STEP",
        res: str = "",
        *,
        is_sync: bool | None = None,
        is_rmw_commit: bool = False,
    ) -> None:
        if is_sync is None:
            is_sync = not (kind == "STEP" and op in ("line", "instr", "shared_op", "shared-op"))
        if self._cleanup_only_ident is not None and self._cleanup_only_ident == _orig.orig_get_ident():
            return  # cleanup-only after abort: no further scheduling for this thread
        with self._sched_lock:
            caller = self._require_caller_locked()
            if caller.in_bootstrap:
                return 0
            if loc:
                caller.loc = loc
            self._schedule_decision_locked(
                caller=caller,
                decision_kind=DECISION_YIELD,
                op=op,
                loc=caller.loc,
                res=res,
                is_sync=is_sync,
                is_rmw_commit=is_rmw_commit,
            )
        self.maybe_run_gc_chaos(loc=loc)

    def _advance_clock_locked(self, delta_ns: int, *, absorb_read_offset: bool = True) -> None:
        self.virtual_time_ns += delta_ns
        if absorb_read_offset:
            self._clock_read_offset_ns = max(0, self._clock_read_offset_ns - delta_ns)

    def read_monotonic_ns(self) -> int:
        if self._sched_lock.owner_tid == _orig.orig_get_ident():
            return self.virtual_time_ns + self._clock_read_offset_ns
        with self._sched_lock:
            self._clock_read_seq += 1
            self._clock_read_offset_ns += 1_000
            self._maybe_advance_time_poll_locked()
            return self.virtual_time_ns + self._clock_read_offset_ns

    def read_time_ns(self, loc: str = "") -> int:
        if self._sched_lock.owner_tid == _orig.orig_get_ident():
            return self.base_wall_epoch_ns + self.virtual_time_ns + self._wall_clock_skew_ns
        with self._sched_lock:
            self._clock_read_seq += 1
            self._maybe_advance_time_poll_locked()
            if self.clock_chaos and not self._abort_requested and not self._finished:
                read_idx = self._wall_clock_reads
                self._wall_clock_reads += 1
                if read_idx >= 1 and (read_idx == 1 or self._wall_chaos_rng.next_bound(100) < 40):
                    mag_ms = 50 + self._wall_chaos_rng.next_bound(4951)
                    mag_ns = mag_ms * 1_000_000
                    if self._wall_chaos_rng.next_bound(100) < 60:
                        delta_ns = -mag_ns
                    else:
                        delta_ns = mag_ns
                    self._wall_clock_skew_ns += delta_ns
                    self._clock_jumped = True
                    caller = self.get_managed_thread()
                    tid_name = caller.name if caller is not None else "T0"
                    eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
                    self._emit_event_locked(
                        step=self.current_step,
                        t=self.virtual_time_ns,
                        tid=tid_name,
                        kind="CLOCK_JUMP",
                        op="wall.chaos",
                        loc=eff_loc,
                        res=f"delta_ns={delta_ns}",
                        detail=f"skew_ns={self._wall_clock_skew_ns}",
                    )
            return self.base_wall_epoch_ns + self.virtual_time_ns + self._wall_clock_skew_ns

    def advance_virtual_time_ns(self, delta_ns: int, *, absorb_read_offset: bool = True) -> int:
        if delta_ns <= 0:
            return self.virtual_time_ns
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return self.virtual_time_ns
            self._reset_time_polls_locked()
            self._advance_clock_locked(delta_ns, absorb_read_offset=absorb_read_offset)
            self._clock_jumped = True
            self._last_step_wall_ns = _orig.orig_monotonic_ns()
            if self._virtual_budget_exhausted_locked():
                caller = self.get_managed_thread()
                if caller is not None:
                    self._abort_virtual_timeout_locked(self.current_step, caller, caller.loc)
            self._wake_expired_timers_locked()
            return self.virtual_time_ns

    def selector_yield(self, loc: str = "", step_ns: int = 1_000_000) -> None:
        with self._sched_lock:
            caller = self._require_caller_locked()
            if caller.in_bootstrap:
                return 0
            if loc:
                caller.loc = loc
            caller.in_selector_yield = True
            runnable = [
                t for t in self._threads.values()
                if t.state == "runnable" and not t.yielded_by_watchdog
            ]
            other_runnable = any(t.tid != caller.tid for t in runnable)
            if other_runnable or step_ns <= 0:
                if other_runnable and step_ns > 0 and all(t.in_selector_yield for t in runnable):
                    self._reset_time_polls_locked()
                    self._advance_clock_locked(step_ns, absorb_read_offset=False)
                    self._clock_jumped = True
                    if (
                        not self._abort_requested
                        and not self._finished
                        and self._virtual_budget_exhausted_locked()
                    ):
                        self._abort_virtual_timeout_locked(self.current_step, caller, caller.loc)
                    self._wake_expired_timers_locked()
                if other_runnable and not self._in_prefix:
                    self._demote_pct_priority_locked(caller)
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_YIELD,
                    op="selector.yield",
                    loc=caller.loc,
                )
            else:
                self._reset_time_polls_locked()
                caller.state = "sleeping"
                caller.wake_time_ns = self.virtual_time_ns + step_ns
                eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
                eff_loc = self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SLEEP",
                    op="selector.yield",
                    loc=eff_loc,
                    res=f"duration_ns={step_ns}",
                    detail="",
                )
                if not loc and eff_loc:
                    caller.loc = eff_loc
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_YIELD,
                    op="selector.yield",
                    loc=eff_loc or caller.loc,
                )
        self.maybe_run_gc_chaos(loc=loc)

    def enter_external_wait(self) -> None:
        """Mark the current thread as waiting on an external OS process/pool (watchdog exemption)."""
        with self._sched_lock:
            mt = self.get_managed_thread()
            if mt is not None:
                mt.external_wait_depth += 1
            else:
                self._global_external_wait_depth += 1
            self._last_step_wall_ns = _orig.orig_monotonic_ns()

    def exit_external_wait(self) -> None:
        """Clear one level of external wait exemption for the current thread."""
        with self._sched_lock:
            mt = self.get_managed_thread()
            if mt is not None:
                mt.external_wait_depth = max(0, mt.external_wait_depth - 1)
            else:
                self._global_external_wait_depth = max(0, self._global_external_wait_depth - 1)
            self._last_step_wall_ns = _orig.orig_monotonic_ns()

    def touch_external_wait(self) -> None:
        """Refresh the watchdog step timestamp while polling an external wait."""
        with self._sched_lock:
            self._last_step_wall_ns = _orig.orig_monotonic_ns()

    def has_other_runnable_threads(self) -> bool:
        """Return True if another managed thread is currently runnable."""
        with self._sched_lock:
            caller = self.get_managed_thread()
            caller_tid = caller.tid if caller is not None else self._active_tid
            return any(
                t.state == "runnable" and t.tid != caller_tid
                for t in self._threads.values()
            )

    def is_next_prefix_selector_yield(self) -> bool:
        """Return True when replay/fork prefix expects a canonical selector.yield next."""
        with self._sched_lock:
            if not self._in_prefix or self._counterfactual_diverged:
                return False
            next_step = self.current_step + 1
            if self.mode == "fork" and self.fork_from_step is not None and next_step > self.fork_from_step:
                return False
            idx = self.current_step
            if idx < 0 or idx >= len(self._parent_decisions):
                return False
            rec = self._parent_decisions[idx]
            if rec.decision_kind != DECISION_YIELD:
                return False
            target = self._threads.get(rec.thread_id)
            expect_first_dispatch = (
                target is not None
                and not target.started_emitted
                and target.tid != 0
                and target.state == "runnable"
            )
            pv = self._prefix_validator
            if pv is not None:
                if next_step <= pv.end_step:
                    if pv.peek_next_is(next_step, "STEP", "selector.yield"):
                        return True
                    return expect_first_dispatch and pv.peek_next_is(
                        next_step, "THREAD_START", "thread.begin", tid=target.name
                    )
                if next_step in self._parent_selector_yield_steps:
                    return True
                return (
                    expect_first_dispatch
                    and self._parent_thread_starts.get(next_step) == target.name
                )
            return True

    def is_next_prefix_clock_jump(self) -> bool:
        """Return True when replay/fork prefix expects a CLOCK_JUMP decision next."""
        with self._sched_lock:
            if not self._in_prefix or self._counterfactual_diverged:
                return False
            next_step = self.current_step + 1
            if self.mode == "fork" and self.fork_from_step is not None and next_step > self.fork_from_step:
                return False
            idx = self.current_step
            if idx < 0 or idx >= len(self._parent_decisions):
                return False
            return self._parent_decisions[idx].decision_kind == DECISION_CLOCK_JUMP

    def pick_asyncio_ready_index(self, ready_len: int, loc: str = "") -> int:
        """Deterministically choose and record the next asyncio ready-queue index."""
        if ready_len <= 1 or self._should_bypass_sync():
            return 0
        with self._sched_lock:
            caller = self._require_caller_locked()
            if caller.in_bootstrap:
                return 0
            if loc:
                caller.loc = loc
            if self._abort_requested or self._finished:
                raise RewindAbortError()

            self._check_prefix_mismatch_locked()
            if self._step_budget_exhausted_locked():
                self._abort_max_steps_locked(caller, caller.loc)

            self.current_step += 1
            step = self.current_step
            self.sync_step += 1
            self._in_turbo_prefix = self._is_in_turbo_prefix_locked()

            if not self._pct_initialized:
                if self.strategy in ("pct", "pct-sync", "conflict", "guided", "exhaustive", "surgical"):
                    self._init_pct_locked(base_step=0)
                elif self.strategy == "wakeup" and self.seed > 0:
                    self._init_pct_locked(base_step=0)

            if (
                self.snapshot_keypoint_step is not None
                and step == self.snapshot_keypoint_step
                and self.snapshot_control_pipe is not None
                and not self._snapshot_keypoint_done
            ):
                self._snapshot_handshake_locked(step)

            self._check_prefix_mismatch_locked()

            if self._in_prefix:
                idx = step - 1
                if idx >= len(self._parent_decisions):
                    self._abort_divergence_locked(step, "end_of_schedule", f"asyncio_ready_len={ready_len}")
                rec = self._parent_decisions[idx]
                if rec.decision_kind != DECISION_YIELD:
                    self._abort_divergence_locked(step, f"kind={rec.decision_kind}", f"kind={DECISION_YIELD}")
                chosen_idx = rec.thread_id
                if chosen_idx < 0 or chosen_idx >= ready_len:
                    self._abort_divergence_locked(
                        step,
                        f"asyncio_idx<{ready_len}",
                        f"idx={chosen_idx}",
                    )
            elif self.strategy == "wakeup":
                if self.seed == 0 or self._sched_rng.next_bound(2) == 0:
                    chosen_idx = ready_len - 1
                else:
                    chosen_idx = self._sched_rng.next_bound(ready_len)
            else:
                chosen_idx = self._sched_rng.next_bound(ready_len)

            self.schedule_writer.write_decision(chosen_idx, DECISION_YIELD, None)
            self._emit_event_locked(
                step=step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="STEP",
                op="asyncio.ready",
                loc=caller.loc,
                res=f"idx={chosen_idx}/{ready_len}",
                detail="",
            )

            self._check_prefix_mismatch_locked()

            if self._in_prefix and self.mode == "fork" and self.fork_from_step is not None and step >= self.fork_from_step:
                self._perform_fork_handoff_locked(self.fork_from_step)
            elif self.mode == "replay" or (
                self.mode == "fork" and self.fork_from_step is not None and step < self.fork_from_step
            ):
                self._maybe_apply_replay_reseed_locked(step)

            self._last_step_wall_ns = _orig.orig_monotonic_ns()
            return chosen_idx

    def resolve_sleep_scale(self, seconds: float, loc: str) -> tuple[float, bool]:
        """Resolve optional per-site sleep scaling from REWIND_SLEEP_SCALE_* env vars.

        Returns ``(scaled_seconds, is_never)``.
        """
        if seconds <= 0:
            return (seconds, False)
        factor_raw = _orig.orig_environ_get(os.environ, "REWIND_SLEEP_SCALE_FACTOR")
        if factor_raw is None or not factor_raw.strip():
            factor_raw = _orig.orig_environ_get(os.environ, "REWIND_SLEEP_SCALE")
        if factor_raw is None or not factor_raw.strip():
            return (seconds, False)

        site_raw = _orig.orig_environ_get(os.environ, "REWIND_SLEEP_SCALE_SITE")
        if site_raw is None or not site_raw.strip():
            site_raw = _orig.orig_environ_get(os.environ, "REWIND_SLEEP_SITE")
        if site_raw is not None and site_raw.strip():
            eff_loc = loc.replace("\\", "/") if loc else ""
            sites = [s.strip().replace("\\", "/") for s in site_raw.split(",") if s.strip()]
            if not eff_loc or not any(site in eff_loc for site in sites):
                return (seconds, False)

        fstr = factor_raw.strip().lower()
        if fstr in ("never", "inf", "infinity", "+inf"):
            return (float("inf"), True)
        if fstr.endswith("x"):
            fstr = fstr[:-1].strip()
        try:
            scale = float(fstr)
        except ValueError:
            return (seconds, False)
        if math.isinf(scale) and scale > 0:
            return (float("inf"), True)
        if math.isnan(scale) or scale < 0:
            return (seconds, False)
        if scale == 0.0:
            return (0.0, False)
        return (seconds * scale, False)

    def _compute_sleep_jitter_ns_locked(self, duration_ns: int) -> int:
        if self.sleep_jitter_pct <= 0 or duration_ns <= 0:
            return 0
        return self._clock_rng.next_bound(max(1, (duration_ns * self.sleep_jitter_pct) // 100))

    def _compute_scaled_sleep_locked(self, seconds: float, loc: str) -> tuple[bool, int, int]:
        if math.isinf(seconds) or math.isnan(seconds):
            return (True, 0, 0)
        scaled_seconds, is_never = self.resolve_sleep_scale(seconds, loc)
        if is_never or math.isinf(scaled_seconds) or math.isnan(scaled_seconds):
            return (True, 0, 0)
        if scaled_seconds <= 0:
            return (False, 0, 0)
        duration_ns = max(1, int(scaled_seconds * 1_000_000_000))
        jitter_ns = self._compute_sleep_jitter_ns_locked(duration_ns)
        return (False, duration_ns, jitter_ns)

    def _record_timing_margin_threads_locked(self, *threads: ManagedThread) -> None:
        self._timing_margin_woke = True
        for wt in threads:
            if wt.name not in self._timing_margin_threads:
                self._timing_margin_threads.append(wt.name)

    def advance_step_cost_for_asyncio(self, had_ready: bool = False) -> int:
        """Advance virtual time by step_cost_ns for an asyncio event-loop step; return ns charged."""
        if self.step_cost_ns <= 0 or self._should_bypass_sync():
            return 0
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return 0
            self._advance_clock_locked(self.step_cost_ns, absorb_read_offset=False)
            if self._virtual_budget_exhausted_locked():
                caller = self.get_managed_thread()
                if caller is not None:
                    self._abort_virtual_timeout_locked(self.current_step, caller, caller.loc)
            woken_sleep, woken_timed = self._wake_expired_timers_locked()
            if had_ready and (woken_sleep or woken_timed):
                self._record_timing_margin_threads_locked(*woken_sleep, *woken_timed)
            return self.step_cost_ns

    # A03 liveness: after this many consecutive ready-spin loop turns without the
    # virtual clock moving, advance it toward the earliest pending deadline by the
    # loop's current quantum, which starts at ASYNCIO_SPIN_QUANTUM_NS and doubles while
    # the same spin continues (F-PY-13). Every turn that runs a handle is a scheduler
    # step (note_asyncio_turn_step), so max_steps bounds loop turns directly; a turn
    # that runs nothing blocks in the selector, which is itself a scheduler operation,
    # so no separate loop-turn budget is needed.
    ASYNCIO_SPIN_TURNS = 64
    ASYNCIO_SPIN_QUANTUM_NS = 1_000_000
    _TIME_POLL_THRESHOLD = 64
    _TIME_POLL_LINEAR_ADVANCES = 64
    _TIME_POLL_BASE_QUANTUM_NS = 1_000_000
    _TIME_POLL_SINGLE_THREAD_MAX_QUANTUM_NS = 20_000_000
    _TIME_POLL_MAX_QUANTUM_NS = 100_000_000
    _CLOCK_POLL_FRESH_TURNS = 16
    # Program clock reads (time.monotonic/perf_counter/time, loop.time); a read during a
    # spin resets its quantum so `while loop.time() < t` cannot overshoot t by a big jump.
    _clock_read_seq: int = 0

    def _reset_time_polls_locked(self) -> None:
        self._consecutive_time_polls = 0
        self._time_poll_advances = 0
        self._time_poll_quantum_ns = self._TIME_POLL_BASE_QUANTUM_NS

    def _earliest_pending_timer_ns_locked(self) -> int | None:
        earliest = self.earliest_thread_deadline_ns_locked()
        now = self.virtual_time_ns
        for loop_ref in list(self._tracked_asyncio_loops.values()):
            loop = loop_ref()
            if loop is None:
                continue
            try:
                if loop.is_closed():
                    continue
                scheduled = getattr(loop, "_scheduled", None)
                if not scheduled:
                    continue
                for h in scheduled:
                    if getattr(h, "_cancelled", False):
                        continue
                    when = getattr(h, "_when", None)
                    if when is None:
                        continue
                    when_ns = int(round(when * 1_000_000_000))
                    if when_ns > now and (earliest is None or when_ns < earliest):
                        earliest = when_ns
            except Exception:
                continue
        return earliest

    def _maybe_advance_time_poll_locked(self) -> None:
        if self._abort_requested or self._finished:
            return
        self._consecutive_time_polls += 1
        if (
            self._consecutive_time_polls < self._TIME_POLL_THRESHOLD
            and self._clock_read_offset_ns < self._TIME_POLL_BASE_QUANTUM_NS
        ):
            return
        self._consecutive_time_polls = 0
        now = self.virtual_time_ns
        earliest = self._earliest_pending_timer_ns_locked()
        # Keep single-threaded clock-poll jumps tightly bounded so tight loops and
        # timing checks (e.g. Hypothesis deadlines) never experience 1s spikes; allow
        # faster acceleration only when multiple threads or a pending timer exist.
        has_peers_or_timer = self.live_thread_count > 1 or earliest is not None
        max_quantum = (
            self._TIME_POLL_MAX_QUANTUM_NS
            if has_peers_or_timer
            else self._TIME_POLL_SINGLE_THREAD_MAX_QUANTUM_NS
        )
        quantum = min(self._time_poll_quantum_ns, max_quantum)
        if earliest is not None and earliest > now:
            delta = max(1, min(earliest - now, quantum))
        else:
            delta = quantum
        # Keep 1 ms resolution during the initial linear polling window; afterwards
        # grow quantum geometrically up to the mode-appropriate cap.
        self._time_poll_advances += 1
        if self._time_poll_advances >= self._TIME_POLL_LINEAR_ADVANCES:
            self._time_poll_quantum_ns = min(quantum * 2, max_quantum)
        else:
            self._time_poll_quantum_ns = self._TIME_POLL_BASE_QUANTUM_NS
        self._advance_clock_locked(delta)
        self._clock_jumped = True
        if (
            not self._abort_requested
            and not self._finished
            and self._virtual_budget_exhausted_locked()
        ):
            caller = self.get_managed_thread()
            if caller is not None:
                self._abort_virtual_timeout_locked(self.current_step, caller, caller.loc)
        woken_sleep, woken_timed = self._wake_expired_timers_locked()
        if woken_sleep or woken_timed:
            self._time_poll_advances = 0
            self._time_poll_quantum_ns = self._TIME_POLL_BASE_QUANTUM_NS

    def earliest_thread_deadline_ns_locked(self) -> int | None:
        """Earliest virtual deadline of a managed thread sleeping or blocked with a timeout."""
        best: int | None = None
        for t in self._threads_ordered:
            if t.state == "sleeping" and t.wake_time_ns is not None:
                d = t.wake_time_ns
            elif t.state == "blocked" and t.deadline_ns is not None:
                d = t.deadline_ns
            else:
                continue
            if best is None or d < best:
                best = d
        return best

    def note_asyncio_loop_turn(
        self,
        loop: Any,
        *,
        ready_spin: bool,
        step_cost_charged_ns: int = 0,
        loop_deadline_ns: int | None = None,
    ) -> int:
        """Account one patched asyncio loop turn; return the spin advance in ns (0 if none).

        ``ready_spin`` means the loop is about to poll with timeout 0 because ``_ready`` is
        non-empty. Counting and advancing depend only on the execution (turn sequence,
        virtual time, deadlines), so replay of the same schedule reproduces them exactly.
        """
        if self._should_bypass_sync():
            return 0
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return 0
            self._asyncio_loop_turns += 1
            # state: [spin turns, clock at last turn, quantum ns, latched clock-read seq,
            #         clock-poll advances, fresh clock-read turn countdown]
            state = self._asyncio_spin_state.get(loop)
            if state is None:
                state = [0, None, self.ASYNCIO_SPIN_QUANTUM_NS, self._clock_read_seq, 0, 0]
                self._asyncio_spin_state[loop] = state
            now = self.virtual_time_ns
            if not ready_spin:
                state[0] = 0
                state[1] = None
                state[2] = self.ASYNCIO_SPIN_QUANTUM_NS
                state[4] = 0
                state[5] = 0
                return 0
            # Step-cost charges made by this turn do not count as progress.
            if state[1] is not None and now == state[1] + step_cost_charged_ns:
                state[0] += 1
            else:
                state[0] = 1
                state[2] = self.ASYNCIO_SPIN_QUANTUM_NS
                state[4] = 0
                state[5] = 0
            state[1] = now
            had_clock_read = (state[5] > 0) or (state[3] != self._clock_read_seq)
            if state[3] != self._clock_read_seq:
                state[3] = self._clock_read_seq
            if had_clock_read:
                # Keep 1 ms resolution for short (< 64 ms) clock-polling loops; after 64
                # consecutive clock-polling advances without progress, allow geometric backoff.
                if state[4] < 64:
                    state[2] = self.ASYNCIO_SPIN_QUANTUM_NS
            else:
                state[4] = 0
            if state[0] < self.ASYNCIO_SPIN_TURNS:
                return 0
            state[0] = 0
            caller = self._require_caller_locked()
            if any(t.state == "runnable" and t.tid != caller.tid for t in self._threads.values()):
                # Runnable work exists: hand it a turn before letting time pass.
                self._asyncio_spin_yield_locked(caller)
                return 0
            target: int | None = None
            if loop_deadline_ns is not None and loop_deadline_ns > now:
                target = loop_deadline_ns
            thread_deadline = self.earliest_thread_deadline_ns_locked()
            if thread_deadline is not None and thread_deadline > now and (target is None or thread_deadline < target):
                target = thread_deadline
            if target is None and not had_clock_read:
                return 0
            quantum = state[2]
            if target is not None:
                delta = max(1, min(target - now, quantum))
            else:
                max_quantum = (
                    self._TIME_POLL_MAX_QUANTUM_NS
                    if self.live_thread_count > 1
                    else self._TIME_POLL_SINGLE_THREAD_MAX_QUANTUM_NS
                )
                quantum = min(quantum, max_quantum)
                delta = quantum
            if had_clock_read:
                state[4] += 1
            state[5] = 0
            if not had_clock_read or state[4] >= 64:
                # The same spin continues: the next advance may cover twice the distance.
                next_quantum = quantum * 2
                if target is None:
                    next_quantum = min(next_quantum, max_quantum)
                state[2] = next_quantum
            self._emit_event_locked(
                step=self.current_step,
                t=now,
                tid=caller.name,
                kind="CLOCK_JUMP",
                op="asyncio.spin_advance",
                loc=self._turbo_eff_loc_locked("", caller.loc),
                res=f"delta_ns={delta}",
                detail=f"spin_turns={self.ASYNCIO_SPIN_TURNS}",
            )
            self._reset_time_polls_locked()
            self._advance_clock_locked(
                delta,
                absorb_read_offset=(target is None or target == loop_deadline_ns),
            )
            self._clock_jumped = True
            self._last_step_wall_ns = _orig.orig_monotonic_ns()
            state[1] = self.virtual_time_ns
            if self._virtual_budget_exhausted_locked():
                self._abort_virtual_timeout_locked(self.current_step, caller, caller.loc)
            woken_sleep, woken_timed = self._wake_expired_timers_locked()
            if woken_sleep or woken_timed:
                state[2] = self.ASYNCIO_SPIN_QUANTUM_NS  # a thread woke: progress
                state[4] = 0
                state[5] = 0
                self._asyncio_spin_yield_locked(caller)
            return delta

    def _asyncio_spin_yield_locked(self, caller: ManagedThread) -> None:
        """A spinning loop is a busy-wait: demote it (PCT) and offer other threads a turn."""
        if not self._in_prefix:
            self._demote_pct_priority_locked(caller)
        self._schedule_decision_locked(
            caller=caller,
            decision_kind=DECISION_YIELD,
            op="asyncio.spin_yield",
            loc=caller.loc,
        )

    def note_asyncio_turn_step(self, loop: Any, *, timers_fired: bool = False) -> None:
        """A patched loop turn about to run its ready batch is one scheduler step (F-PY-13).

        One YIELD decision by the loop thread (op ``asyncio.turn``): written to schedule.bin,
        consumed on replay, charged against the step budget, and a real scheduling point when
        other managed threads are runnable. The turn's step cost was already charged at its
        start (advance_step_cost_for_asyncio), so this decision charges none. A timer firing is
        progress for the spin detector: it resets the loop's spin count and quantum.
        """
        if self._cleanup_only_ident is not None and self._cleanup_only_ident == _orig.orig_get_ident():
            return
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self.get_managed_thread() is None:
                return
            caller = self._require_caller_locked()
            state = self._asyncio_spin_state.get(loop)
            if state is not None and timers_fired:
                state[0] = 0
                state[2] = self.ASYNCIO_SPIN_QUANTUM_NS
                state[4] = 0
                state[5] = 0
            self._schedule_decision_locked(
                caller=caller,
                decision_kind=DECISION_YIELD,
                op="asyncio.turn",
                loc=caller.loc,
                charge_step_cost=False,
            )
            if state is not None:
                # Clock reads up to here were the loop's own (run_once's timeout/end time).
                state[3] = self._clock_read_seq

    def latch_asyncio_clock_read_seq(self, loop: Any) -> None:
        """Latch post-handle clock read sequence to detect user clock polling in callbacks."""
        if self._cleanup_only_ident is not None and self._cleanup_only_ident == _orig.orig_get_ident():
            return
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            state = self._asyncio_spin_state.get(loop)
            if state is not None:
                if self._clock_read_seq != state[3]:
                    state[5] = self._CLOCK_POLL_FRESH_TURNS
                    state[3] = self._clock_read_seq
                elif state[5] > 0:
                    state[5] -= 1

    def note_timing_margin_asyncio(self, label: str = "asyncio") -> None:
        """Record that step-cost advancement woke an asyncio timer while other tasks were ready."""
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            self._timing_margin_woke = True
            eff_label = label or "asyncio"
            if eff_label not in self._timing_margin_threads:
                self._timing_margin_threads.append(eff_label)

    def prepare_asyncio_sleep(self, delay: float, *, op: str = "asyncio.sleep", loc: str = "") -> float:
        """Apply sleep scaling/jitter, emit canonical SLEEP event, and return effective delay in seconds."""
        if delay <= 0:
            return 0.0
        if self._should_bypass_sync():
            return float(delay)
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return float(delay)
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            is_never, duration_ns, jitter_ns = self._compute_scaled_sleep_locked(delay, eff_loc)
            if is_never:
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=tid_name,
                    kind="SLEEP",
                    op=op,
                    loc=eff_loc,
                    res="duration_ns=never",
                    detail="scale=never",
                )
                return (max(self._virtual_deadline_ns_locked(), self.virtual_time_ns) + 1_000_000_000) / 1_000_000_000.0
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="SLEEP",
                op=op,
                loc=eff_loc,
                res=f"duration_ns={duration_ns}",
                detail=f"delta_ns={duration_ns} jitter_ns={jitter_ns}",
            )
            return (duration_ns + jitter_ns) / 1_000_000_000.0

    def permute_asyncio_timers(self, handles: list[Any], loc: str = "") -> list[Any]:
        """Deterministically shuffle expired asyncio timer handles using _clock_rng."""
        if len(handles) <= 1 or self._should_bypass_sync():
            return list(handles)
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return list(handles)
            out = list(handles)
            for i in range(len(out) - 1, 0, -1):
                j = self._clock_rng.next_bound(i + 1)
                if i != j:
                    out[i], out[j] = out[j], out[i]
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op="asyncio.timer_order",
                loc=eff_loc,
                res=f"count={len(out)}",
                detail="",
            )
            return out

    @staticmethod
    def _format_asyncio_arg_sigs(sigs: Sequence[str]) -> str:
        if len(sigs) <= 4:
            return ",".join(sigs)
        tail_digest = hashlib.sha256("\x00".join(sigs[4:]).encode("utf-8", errors="surrogatepass")).hexdigest()[:12]
        return f"{','.join(sigs[:4])},...+{len(sigs) - 4}:{tail_digest}"

    def _describe_asyncio_arg_locked(
        self, arg: Any, *, _depth: int = 0, _seen: dict[int, int] | None = None
    ) -> str:
        if arg is _UNSET_SLOT_SENTINEL:
            return "<unset>"
        if arg is _UNREADABLE_ATTR_SENTINEL:
            return "<error>"
        if arg is None or isinstance(arg, (bool, float)):
            return repr(arg)
        if isinstance(arg, int):
            return _encode_deterministic_int(arg)
        if isinstance(arg, str):
            if len(arg) <= 32:
                return repr(arg)
            digest = hashlib.sha256(arg.encode("utf-8", errors="surrogatepass")).hexdigest()[:12]
            return f"{repr(arg[:24])}..{digest}"
        if isinstance(arg, (bytes, bytearray, memoryview)):
            type_name = type(arg).__qualname__
            try:
                raw = arg.tobytes() if isinstance(arg, memoryview) else arg
                digest = hashlib.sha256(raw).hexdigest()[:12]
                nbytes = len(raw) if isinstance(arg, memoryview) else len(arg)
                return f"{type_name}({nbytes}:{digest})"
            except (ValueError, BufferError, TypeError):
                return f"{type_name}(released)"
        if isinstance(arg, functools.partial):
            if _depth >= 4:
                return "partial(...)"
            if _seen is not None and id(arg) in _seen:
                return f"<cycle:partial@{_seen[id(arg)]}>"
            return self._describe_asyncio_callback_locked(
                None, arg, (), _depth=_depth + 1, _seen=_seen
            )
        if isinstance(arg, tuple):
            if _depth >= 4:
                return "tuple(...)"
            rid = id(arg)
            seen = _seen if _seen is not None else {}
            if rid in seen:
                return f"<cycle:tuple@{seen[rid]}>"
            seen[rid] = _depth
            try:
                n = len(arg)
                if n <= 256:
                    elem_sigs = [
                        self._describe_asyncio_arg_locked(item, _depth=_depth + 1, _seen=seen)
                        for item in arg
                    ]
                else:
                    elem_sigs = (
                        [
                            self._describe_asyncio_arg_locked(item, _depth=_depth + 1, _seen=seen)
                            for item in arg[:128]
                        ]
                        + [f"<...{n - 256}...>"]
                        + [
                            self._describe_asyncio_arg_locked(item, _depth=_depth + 1, _seen=seen)
                            for item in arg[-128:]
                        ]
                    )
                return f"({self._format_asyncio_arg_sigs(elem_sigs)})"
            finally:
                seen.pop(rid, None)
        if isinstance(arg, list):
            type_name = type(arg).__qualname__
            if _depth >= 4:
                return f"{type_name}(...)"
            rid = id(arg)
            seen = _seen if _seen is not None else {}
            if rid in seen:
                return f"<cycle:{type_name}@{seen[rid]}>"
            seen[rid] = _depth
            try:
                n = len(arg)
                if n <= 256:
                    elem_sigs = [
                        self._describe_asyncio_arg_locked(item, _depth=_depth + 1, _seen=seen)
                        for item in arg
                    ]
                else:
                    elem_sigs = (
                        [
                            self._describe_asyncio_arg_locked(item, _depth=_depth + 1, _seen=seen)
                            for item in arg[:128]
                        ]
                        + [f"<...{n - 256}...>"]
                        + [
                            self._describe_asyncio_arg_locked(item, _depth=_depth + 1, _seen=seen)
                            for item in arg[-128:]
                        ]
                    )
                prefix = "" if type(arg) is list else type_name
                return f"{prefix}[{self._format_asyncio_arg_sigs(elem_sigs)}]"
            finally:
                seen.pop(rid, None)
        if isinstance(arg, (dict, types.MappingProxyType)):
            type_name = type(arg).__qualname__
            if _depth >= 4:
                return f"{type_name}(...)"
            rid = id(arg)
            seen = _seen if _seen is not None else {}
            if rid in seen:
                return f"<cycle:{type_name}@{seen[rid]}>"
            seen[rid] = _depth
            try:
                n = len(arg)
                if n <= 512:
                    kv_sigs = sorted(
                        (
                            self._describe_asyncio_arg_locked(k, _depth=_depth + 1, _seen=seen),
                            self._describe_asyncio_arg_locked(v, _depth=_depth + 1, _seen=seen),
                        )
                        for k, v in arg.items()
                    )
                    entry_sigs = [f"{k_sig}:{v_sig}" for k_sig, v_sig in kv_sigs]
                else:
                    keyed = sorted(
                        (
                            (
                                self._describe_asyncio_arg_locked(k, _depth=_depth + 1, _seen=seen),
                                v,
                            )
                            for k, v in arg.items()
                        ),
                        key=lambda item: item[0],
                    )
                    head_entries = sorted(
                        (
                            k_sig,
                            self._describe_asyncio_arg_locked(v, _depth=_depth + 1, _seen=seen),
                        )
                        for k_sig, v in keyed[:128]
                    )
                    tail_entries = sorted(
                        (
                            k_sig,
                            self._describe_asyncio_arg_locked(v, _depth=_depth + 1, _seen=seen),
                        )
                        for k_sig, v in keyed[-128:]
                    )
                    entry_sigs = (
                        [f"{k_sig}:{v_sig}" for k_sig, v_sig in head_entries]
                        + [f"<...{n - 256}...>"]
                        + [f"{k_sig}:{v_sig}" for k_sig, v_sig in tail_entries]
                    )
                prefix = "" if type(arg) is dict else type_name
                return f"{prefix}{{{self._format_asyncio_arg_sigs(entry_sigs)}}}"
            finally:
                seen.pop(rid, None)
        if isinstance(arg, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            type_name = type(arg).__qualname__
            if _depth >= 4:
                return f"{type_name}(...)"
            rid = id(arg)
            seen = _seen if _seen is not None else {}
            if rid in seen:
                return f"<cycle:{type_name}@{seen[rid]}>"
            seen[rid] = _depth
            try:
                raw_iter = (
                    _orig.orig_builtins_set.__iter__(arg)
                    if isinstance(arg, _orig.orig_builtins_set)
                    else _orig.orig_builtins_frozenset.__iter__(arg)
                )
                elem_sigs = sorted(
                    self._describe_asyncio_arg_locked(item, _depth=_depth + 1, _seen=seen)
                    for item in raw_iter
                )
                if len(elem_sigs) > 256:
                    n = len(elem_sigs)
                    elem_sigs = elem_sigs[:128] + [f"<...{n - 256}...>"] + elem_sigs[-128:]
                return f"{type_name}({{{self._format_asyncio_arg_sigs(elem_sigs)}}})"
            finally:
                seen.pop(rid, None)
        if self._is_asyncio_task_obj(arg):
            return self._get_asyncio_task_label_locked(arg)
        if self._is_asyncio_future_obj(arg):
            return self._get_asyncio_future_label_locked(arg)
        if self._is_cf_future_obj(arg):
            return self._get_cf_future_label_locked(arg)
        sync_res = self._lookup_sync_res_id_locked(arg)
        if sync_res is not None:
            return sync_res
        if isinstance(arg, types.FunctionType) or (
            callable(arg) and getattr(arg, "__self__", None) is not None
        ):
            if _depth >= 4:
                return str(
                    getattr(arg, "__qualname__", None)
                    or getattr(arg, "__name__", None)
                    or type(arg).__qualname__
                )
            return self._describe_asyncio_callback_locked(
                None, arg, (), _depth=_depth + 1, _seen=_seen
            )
        if isinstance(arg, BaseException):
            seen = _seen if _seen is not None else {}
            rid = id(arg)
            if rid in seen:
                return f"<cycle:{type(arg).__qualname__}@{seen[rid]}>"
            if _depth >= 4:
                return type(arg).__qualname__
            seen[rid] = _depth
            try:
                args_sig = self._describe_asyncio_arg_locked(
                    getattr(arg, "args", ()), _depth=_depth + 1, _seen=seen
                )
                return f"{type(arg).__qualname__}{args_sig}"
            finally:
                seen.pop(rid, None)
        return self._describe_instance_locked(arg, _depth=_depth, _seen=_seen)

    def _lookup_sync_res_id_locked(self, obj: Any) -> str | None:
        raw_id = id(obj)
        sync_res = self._asyncio_sync_res_ids.get(raw_id)
        if sync_res is not None:
            return sync_res
        for state_map in (
            self._lock_states,
            self._cond_states,
            self._event_states,
            self._sem_states,
            self._barrier_states,
        ):
            st = state_map.get(raw_id)
            if st is not None:
                return st.res_id
        return None

    def _describe_instance_locked(
        self, obj: Any, *, _depth: int = 0, _seen: dict[int, int] | None = None
    ) -> str:
        """Return a deterministic bounded structural fingerprint for an ordinary instance."""
        cls = type(obj)
        if obj is self or isinstance(obj, RewindScheduler):
            return "RewindScheduler"
        if isinstance(obj, type):
            return f"{obj.__module__}.{obj.__qualname__}"
        if isinstance(obj, types.ModuleType):
            return f"module:{getattr(obj, '__name__', '')}"
        if isinstance(obj, _NON_ORDINARY_INSTANCE_ATTR_TYPES) or _is_non_fingerprinted_runtime_obj(obj):
            return cls.__qualname__
        seen = _seen if _seen is not None else {}
        rid = id(obj)
        if rid in seen:
            return f"<cycle:{cls.__qualname__}@{seen[rid]}>"
        if _depth >= 4:
            return cls.__qualname__
        seen[rid] = _depth
        try:
            attrs = _extract_instance_attrs(obj)
            if not attrs:
                return cls.__qualname__
            n = len(attrs)
            if n <= 256:
                attr_sigs = [
                    f"{k}={self._describe_asyncio_arg_locked(v, _depth=_depth + 1, _seen=seen)}"
                    for k, v in attrs
                ]
            else:
                attr_sigs = (
                    [
                        f"{k}={self._describe_asyncio_arg_locked(v, _depth=_depth + 1, _seen=seen)}"
                        for k, v in attrs[:128]
                    ]
                    + [f"<...{n - 256}...>"]
                    + [
                        f"{k}={self._describe_asyncio_arg_locked(v, _depth=_depth + 1, _seen=seen)}"
                        for k, v in attrs[-128:]
                    ]
                )
            return f"{cls.__qualname__}{{{self._format_asyncio_arg_sigs(attr_sigs)}}}"
        finally:
            seen.pop(rid, None)

    def _describe_asyncio_receiver_locked(
        self,
        loop: Any,
        obj: Any,
        *,
        _depth: int = 0,
        _seen: dict[int, int] | None = None,
    ) -> str:
        """Return a deterministic label or structural fingerprint for a bound callback receiver."""
        if self._is_asyncio_task_obj(obj):
            return self._get_asyncio_task_label_locked(obj)
        if self._is_asyncio_future_obj(obj):
            return self._get_asyncio_future_label_locked(obj)
        if self._is_cf_future_obj(obj):
            return self._get_cf_future_label_locked(obj)
        if loop is not None and obj is loop:
            return "loop"
        sync_res = self._lookup_sync_res_id_locked(obj)
        if sync_res is not None:
            return sync_res
        if isinstance(
            obj,
            (
                bool,
                int,
                float,
                str,
                bytes,
                bytearray,
                memoryview,
                tuple,
                list,
                dict,
                types.MappingProxyType,
                _orig.orig_builtins_set,
                _orig.orig_builtins_frozenset,
                functools.partial,
                types.FunctionType,
                BaseException,
            ),
        ):
            return self._describe_asyncio_arg_locked(obj, _depth=_depth + 1, _seen=_seen)
        return self._describe_instance_locked(obj, _depth=_depth, _seen=_seen)

    def _describe_function_captures_locked(
        self,
        fn: Any,
        *,
        _depth: int,
        _seen: dict[int, int],
    ) -> str:
        """Describe default arguments and closure cell values on a Python function."""
        if _depth >= 4:
            return ""
        parts: list[str] = []
        defaults = getattr(fn, "__defaults__", None)
        if isinstance(defaults, tuple) and defaults:
            n_def = len(defaults)
            if n_def <= 256:
                def_sigs = [
                    self._describe_asyncio_arg_locked(d, _depth=_depth + 1, _seen=_seen)
                    for d in defaults
                ]
            else:
                def_sigs = (
                    [
                        self._describe_asyncio_arg_locked(d, _depth=_depth + 1, _seen=_seen)
                        for d in defaults[:128]
                    ]
                    + [f"<...{n_def - 256}...>"]
                    + [
                        self._describe_asyncio_arg_locked(d, _depth=_depth + 1, _seen=_seen)
                        for d in defaults[-128:]
                    ]
                )
            parts.append(f"d=({self._format_asyncio_arg_sigs(def_sigs)})")
        kwdefaults = getattr(fn, "__kwdefaults__", None)
        if isinstance(kwdefaults, dict) and kwdefaults:
            keys = sorted(kwdefaults.keys(), key=_safe_attr_key_str)
            n_kw = len(keys)
            if n_kw <= 256:
                kw_sigs = [
                    f"{k if isinstance(k, str) else self._describe_asyncio_arg_locked(k, _depth=_depth + 1, _seen=_seen)}="
                    f"{self._describe_asyncio_arg_locked(kwdefaults[k], _depth=_depth + 1, _seen=_seen)}"
                    for k in keys
                ]
            else:
                kw_sigs = (
                    [
                        f"{k if isinstance(k, str) else self._describe_asyncio_arg_locked(k, _depth=_depth + 1, _seen=_seen)}="
                        f"{self._describe_asyncio_arg_locked(kwdefaults[k], _depth=_depth + 1, _seen=_seen)}"
                        for k in keys[:128]
                    ]
                    + [f"<...{n_kw - 256}...>"]
                    + [
                        f"{k if isinstance(k, str) else self._describe_asyncio_arg_locked(k, _depth=_depth + 1, _seen=_seen)}="
                        f"{self._describe_asyncio_arg_locked(kwdefaults[k], _depth=_depth + 1, _seen=_seen)}"
                        for k in keys[-128:]
                    ]
                )
            parts.append(f"kw={{{self._format_asyncio_arg_sigs(kw_sigs)}}}")
        closure = getattr(fn, "__closure__", None)
        if isinstance(closure, tuple) and closure:
            code = getattr(fn, "__code__", None)
            freevars = getattr(code, "co_freevars", ()) if code is not None else ()
            n_cl = len(closure)
            indices: Iterable[int] = (
                range(n_cl)
                if n_cl <= 256
                else list(range(128)) + [-1] + list(range(n_cl - 128, n_cl))
            )
            cl_sigs: list[str] = []
            for idx in indices:
                if idx < 0:
                    cl_sigs.append(f"<...{n_cl - 256}...>")
                    continue
                var_name = str(freevars[idx]) if idx < len(freevars) else f"c{idx}"
                cell = closure[idx]
                try:
                    cell_val = cell.cell_contents
                except ValueError:
                    val_sig = "<empty-cell>"
                else:
                    val_sig = self._describe_asyncio_arg_locked(
                        cell_val, _depth=_depth + 1, _seen=_seen
                    )
                cl_sigs.append(f"{var_name}={val_sig}")
            parts.append(f"c=[{self._format_asyncio_arg_sigs(cl_sigs)}]")
        if not parts:
            return ""
        return f"[{';'.join(parts)}]"

    def _describe_asyncio_callback_locked(
        self,
        loop: Any,
        callback: Any,
        args: Sequence[Any] = (),
        *,
        _depth: int = 0,
        _seen: dict[int, int] | None = None,
    ) -> str:
        seen = _seen if _seen is not None else {}
        rid = id(callback)
        if rid in seen:
            return f"<cycle:cb@{seen[rid]}>"
        seen[rid] = _depth
        try:
            cb_self = getattr(callback, "__self__", None)
            if cb_self is not None:
                if self._is_asyncio_task_obj(cb_self):
                    fn = getattr(callback, "__name__", None) or "step"
                else:
                    fn = getattr(callback, "__name__", None) or "call"
                base = (
                    f"{self._describe_asyncio_receiver_locked(loop, cb_self, _depth=_depth, _seen=seen)}.{fn}"
                )
                if (
                    not self._is_asyncio_task_obj(cb_self)
                    and not self._is_asyncio_future_obj(cb_self)
                    and not self._is_cf_future_obj(cb_self)
                    and not (loop is not None and cb_self is loop)
                ):
                    fn_obj = getattr(callback, "__func__", None)
                    if fn_obj is not None:
                        base += self._describe_function_captures_locked(
                            fn_obj, _depth=_depth, _seen=seen
                        )
            elif isinstance(callback, functools.partial):
                inner = getattr(callback, "func", None)
                if _depth < 4 and inner is not None:
                    inner_sig = self._describe_asyncio_callback_locked(
                        loop, inner, (), _depth=_depth + 1, _seen=seen
                    )
                else:
                    inner_sig = str(
                        getattr(inner, "__qualname__", None)
                        or getattr(inner, "__name__", None)
                        or type(inner).__qualname__
                    )
                p_args = getattr(callback, "args", ()) or ()
                p_kw = getattr(callback, "keywords", None) or {}
                bound_sigs = [
                    self._describe_asyncio_arg_locked(a, _depth=_depth + 1, _seen=seen)
                    for a in p_args
                ]
                for k in sorted(p_kw.keys(), key=_safe_attr_key_str):
                    k_str = (
                        k
                        if isinstance(k, str)
                        else self._describe_asyncio_arg_locked(k, _depth=_depth + 1, _seen=seen)
                    )
                    v_sig = self._describe_asyncio_arg_locked(
                        p_kw[k], _depth=_depth + 1, _seen=seen
                    )
                    bound_sigs.append(f"{k_str}={v_sig}")
                if bound_sigs:
                    base = f"partial({inner_sig},{self._format_asyncio_arg_sigs(bound_sigs)})"
                else:
                    base = f"partial({inner_sig})"
            else:
                cb_name = getattr(callback, "__qualname__", None) or getattr(
                    callback, "__name__", None
                )
                if cb_name and str(cb_name).endswith("<lambda>"):
                    code = getattr(callback, "__code__", None)
                    if code is not None:
                        scalar_consts = [
                            (
                                _encode_deterministic_int(c)
                                if isinstance(c, int) and not isinstance(c, bool)
                                else repr(c[:16] if isinstance(c, str) else c)
                            )
                            for c in getattr(code, "co_consts", ())
                            if c is not None and isinstance(c, (bool, int, float, str))
                        ]
                        const_suffix = f"[{','.join(scalar_consts[:3])}]" if scalar_consts else ""
                        cb_name = f"{cb_name}@L{code.co_firstlineno}{const_suffix}"
                base = str(cb_name) if cb_name else type(callback).__qualname__
                base += self._describe_function_captures_locked(
                    callback, _depth=_depth, _seen=seen
                )
        finally:
            seen.pop(rid, None)
        if args:
            arg_sigs = [
                self._describe_asyncio_arg_locked(a, _depth=_depth + 1, _seen=seen) for a in args
            ]
            return f"{base}({self._format_asyncio_arg_sigs(arg_sigs)})"
        return base

    def _tag_asyncio_timer_locked(
        self,
        loop: Any,
        timer: Any,
        when_ns: int,
        callback: Any,
        args: Sequence[Any] = (),
    ) -> tuple[str, str, int]:
        key = id(timer)
        existing = self._asyncio_timer_tags.get(key)
        if existing is not None and existing[3]() is timer:
            return (existing[0], existing[1], existing[2])
        self._next_asyncio_timer_id += 1
        timer_tag = f"timer:{self._next_asyncio_timer_id}"
        cb_sig = self._describe_asyncio_callback_locked(loop, callback, args)

        def _cleanup(_ref: Any, _k: int = key, _tag: str = timer_tag) -> None:
            cur = self._asyncio_timer_tags.get(_k)
            if cur is not None and cur[0] == _tag:
                self._asyncio_timer_tags.pop(_k, None)

        try:
            ref: weakref.ref[Any] = weakref.ref(timer, _cleanup)
        except TypeError:
            ref = lambda _t=timer: _t  # type: ignore[assignment]
        self._asyncio_timer_tags[key] = (timer_tag, cb_sig, when_ns, ref)
        return (timer_tag, cb_sig, when_ns)

    @staticmethod
    def _safe_seconds_to_ns(val: float) -> int:
        fval = float(val)
        if not math.isfinite(fval):
            return 0
        return round(fval * 1_000_000_000)

    def tag_asyncio_timer(
        self,
        loop: Any,
        timer: Any,
        when_ns: int,
        callback: Any,
        args: Sequence[Any] = (),
    ) -> None:
        if timer is None or self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self.get_managed_thread() is None:
                return
            self._tag_asyncio_timer_locked(loop, timer, when_ns, callback, args)

    def record_asyncio_call_at(
        self,
        loop: Any,
        timer: Any,
        when: float,
        now: float,
        callback: Any,
        args: Sequence[Any] = (),
        *,
        loc: str = "",
    ) -> None:
        """Record a canonical event for loop.call_at() with deadline delay and callback identity."""
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            when_ns = self._safe_seconds_to_ns(when)
            delay_ns = self._safe_seconds_to_ns(float(when) - float(now))
            timer_tag, cb_sig, _ = self._tag_asyncio_timer_locked(loop, timer, when_ns, callback, args)
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SLEEP",
                op="asyncio.call_at",
                loc=eff_loc,
                res=f"duration_ns={delay_ns};cb={cb_sig}",
                detail=f"timer={timer_tag} when_ns={when_ns}",
            )

    def record_asyncio_timers_fired(
        self, loop: Any, handles: Sequence[Any], *, loc: str = ""
    ) -> None:
        """Record canonical firing order and deadlines for expired asyncio timers."""
        if not handles or self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            entries: list[str] = []
            for h in handles:
                entry = self._asyncio_timer_tags.get(id(h))
                if entry is not None and entry[3]() is h:
                    entries.append(f"{entry[0]}:{entry[1]}@{entry[2]}")
                else:
                    when_ns = self._safe_seconds_to_ns(getattr(h, "_when", 0.0) or 0.0)
                    cb_sig = self._describe_asyncio_callback_locked(
                        loop, getattr(h, "_callback", None), getattr(h, "_args", ())
                    )
                    entries.append(f"{cb_sig}@{when_ns}")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="STEP",
                op="asyncio.timers_fired",
                loc=eff_loc,
                res=",".join(entries),
                detail=f"count={len(entries)}",
            )

    def record_asyncio_callback(self, loop: Any, handle: Any, *, loc: str = "") -> None:
        """Record execution of an asyncio ready handle for replay order validation."""
        if handle is None or self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            entry = self._asyncio_timer_tags.get(id(handle))
            if entry is not None and entry[3]() is handle:
                res_sig = f"{entry[0]}:{entry[1]}"
            else:
                res_sig = self._describe_asyncio_callback_locked(
                    loop, getattr(handle, "_callback", None), getattr(handle, "_args", ())
                )
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="STEP",
                op="asyncio.callback",
                loc=eff_loc,
                res=res_sig,
                detail="",
            )

    def sleep(self, seconds: float, loc: str = "") -> None:
        with self._sched_lock:
            caller = self._require_caller_locked()
            self._sleep_locked(caller, seconds, loc=loc)
        self.maybe_run_gc_chaos(loc=loc)

    def _sleep_locked(self, caller: ManagedThread, seconds: float, loc: str = "") -> None:
        turbo_skip_loc = not loc and self._in_turbo_prefix and self._has_turbo_parent_events
        if loc:
            caller.loc = loc
        elif turbo_skip_loc:
            caller.loc = ""
        if seconds <= 0:
            emitted_loc = self._schedule_decision_locked(
                caller=caller,
                decision_kind=DECISION_YIELD,
                op="sleep.zero",
                loc="" if turbo_skip_loc else caller.loc,
            )
            if turbo_skip_loc and emitted_loc and self._active_tid == caller.tid:
                caller.loc = emitted_loc
            return

        eff_loc = "" if turbo_skip_loc else caller.loc
        is_never, duration_ns, jitter_ns = self._compute_scaled_sleep_locked(seconds, eff_loc)
        if is_never:
            self._reset_time_polls_locked()
            caller.state = "sleeping"
            caller.wake_time_ns = max(self._virtual_deadline_ns_locked(), self.virtual_time_ns) + 1_000_000_000
            eff_loc = self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SLEEP",
                op="sleep",
                loc=eff_loc,
                res="duration_ns=never",
                detail="scale=never",
            )
            if not loc and eff_loc:
                caller.loc = eff_loc
            self._schedule_decision_locked(
                caller=caller,
                decision_kind=DECISION_YIELD,
                op="sleep",
                loc=eff_loc or caller.loc,
            )
            return

        if duration_ns <= 0:
            emitted_loc = self._schedule_decision_locked(
                caller=caller,
                decision_kind=DECISION_YIELD,
                op="sleep.zero",
                loc="" if turbo_skip_loc else caller.loc,
            )
            if turbo_skip_loc and emitted_loc and self._active_tid == caller.tid:
                caller.loc = emitted_loc
            return

        wake_ns = self.virtual_time_ns + duration_ns + jitter_ns

        self._reset_time_polls_locked()
        caller.state = "sleeping"
        caller.wake_time_ns = wake_ns
        eff_loc = self._emit_event_locked(
            step=self.current_step,
            t=self.virtual_time_ns,
            tid=caller.name,
            kind="SLEEP",
            op="sleep",
            loc=eff_loc,
            res=f"duration_ns={duration_ns}",
            detail=f"delta_ns={duration_ns} jitter_ns={jitter_ns}",
        )
        if not loc and eff_loc:
            caller.loc = eff_loc
        self._schedule_decision_locked(
            caller=caller,
            decision_kind=DECISION_YIELD,
            op="sleep",
            loc=eff_loc or caller.loc,
        )

    # ------------------------------------------------------------------
    # External-Boundary Auditing & Fault/Latency Injection
    # ------------------------------------------------------------------

    def on_external_net_connect(self, host: str, port: Any = None, loc: str = "") -> None:
        """Audit an external socket connection and optionally fail or inject latency/faults."""
        target = f"{host}:{port}" if port is not None and port != "" else str(host)
        with self._sched_lock:
            caller = self._require_caller_locked()
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            eff_loc = self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="EXTERNAL_IO",
                op="socket.connect",
                loc=eff_loc,
                res="net",
                detail=f"addr={target}",
            )
            if self.fail_on_external_io:
                raise RuntimeError(f"rewind: unexpected external network I/O to {target}")
            if self._inject_net_latency:
                latency_ms = 10 + self._user_rng.next_bound(241)
                self._sleep_locked(caller, latency_ms / 1000.0, loc=eff_loc)
            if self._inject_net_error:
                if self._user_rng.next_bound(100) < 40:
                    if self._user_rng.next_bound(2) == 0:
                        raise ConnectionResetError("rewind injected network fault")
                    raise TimeoutError("rewind injected network timeout")

    def on_external_proc_spawn(self, cmd: str, loc: str = "") -> None:
        """Audit a subprocess spawn and optionally fail or inject latency/faults."""
        with self._sched_lock:
            caller = self._require_caller_locked()
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            eff_loc = self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="EXTERNAL_IO",
                op="subprocess.spawn",
                loc=eff_loc,
                res="proc",
                detail=f"cmd={cmd}",
            )
            if self.fail_on_external_io:
                raise RuntimeError(f"rewind: unexpected subprocess spawn: {cmd}")
            if self._inject_proc_latency:
                latency_ms = 10 + self._user_rng.next_bound(241)
                self._sleep_locked(caller, latency_ms / 1000.0, loc=eff_loc)
            if self._inject_proc_error:
                if self._user_rng.next_bound(100) < 40:
                    raise OSError("rewind injected subprocess fault")

    def on_external_net_bind(self, host: str, port: int, loc: str = "") -> None:
        """Audit a hardcoded non-zero socket.bind() port and optionally fail."""
        target = f"{host}:{port}"
        with self._sched_lock:
            caller = self._require_caller_locked()
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="EXTERNAL_IO",
                op="socket.bind",
                loc=eff_loc,
                res="net",
                detail=f"addr={target} hardcoded_port={port}",
            )
            if self.fail_on_external_io:
                raise RuntimeError(f"rewind: unexpected hardcoded socket.bind on {target}")

    def next_tcp_partial_read_cap(self, orig_n: int, loc: str = "") -> int:
        """Deterministically choose a partial TCP read size cap in [1, orig_n - 1] and emit EXTERNAL_IO."""
        with self._sched_lock:
            if orig_n <= 1:
                return orig_n
            if self._user_rng.next_bound(2) == 0:
                cap = 1
            else:
                cap = 1 + self._user_rng.next_bound(min(orig_n - 1, 8))
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="EXTERNAL_IO",
                op="socket.partial_read",
                loc=eff_loc,
                res="net",
                detail=f"requested={orig_n} cap={cap}",
            )
            return cap

    def shuffle_fs_entries(self, entries: list[Any], path_str: str, loc: str = "") -> list[Any]:
        """Deterministically Fisher-Yates shuffle sorted directory entries and emit RANDOM."""
        with self._sched_lock:
            if len(entries) > 1:
                for i in range(len(entries) - 1, 0, -1):
                    j = self._fs_rng.next_bound(i + 1)
                    entries[i], entries[j] = entries[j], entries[i]
                caller = self.get_managed_thread()
                tid_name = caller.name if caller is not None else "T0"
                eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=tid_name,
                    kind="RANDOM",
                    op="fs.listdir_shuffle",
                    loc=eff_loc,
                    res=normalize_fs_path(path_str),
                    detail=f"count={len(entries)}",
                )
            return entries

    def _emit_unhermetic_fs_locked(self, op: str, loc: str, detail: str, err_target: str) -> None:
        caller = self.get_managed_thread()
        tid_name = caller.name if caller is not None else "T0"
        eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
        self._emit_event_locked(
            step=self.current_step,
            t=self.virtual_time_ns,
            tid=tid_name,
            kind="EXTERNAL_IO",
            op=op,
            loc=eff_loc,
            res="fs",
            detail=detail,
        )
        if self.fail_on_unhermetic_fs:
            raise RuntimeError(
                f"rewind: unhermetic filesystem {op} outside workspace/temp: {err_target}"
            )

    def check_unresolvable_dir_fd_fs(self, dir_fd: int, raw_path: Any, op: str, loc: str = "") -> None:
        """Audit/block relative dir_fd operations whose directory descriptor cannot be resolved."""
        path_str = os.fsdecode(os.fspath(raw_path))
        with self._sched_lock:
            self._emit_unhermetic_fs_locked(
                op,
                loc,
                detail=f"dir_fd={dir_fd} path={normalize_fs_path(path_str)}",
                err_target=f"dir_fd={dir_fd} path={path_str}",
            )

    def check_hermetic_fs(self, raw_path: Any, op: str, loc: str = "") -> None:
        """Audit filesystem access against workspace/temp boundaries and optionally fail."""
        path_str = os.fsdecode(os.fspath(raw_path))
        real_path = _orig.safe_realpath(path_str)
        if real_path == "/dev" or real_path.startswith("/dev/"):
            return
        for root in self._hermetic_rw_roots:
            if _is_within_root(real_path, root):
                return
        try:
            cwd_real = _orig.safe_realpath(_orig.orig_os_getcwd())
        except OSError:
            cwd_real = ""
        if cwd_real and _is_within_root(real_path, cwd_real):
            return
        if op == "fs.read":
            for root in self._hermetic_ro_roots:
                if _is_within_root(real_path, root):
                    return
        with self._sched_lock:
            self._emit_unhermetic_fs_locked(
                op,
                loc,
                detail=f"path={normalize_fs_path(real_path)}",
                err_target=real_path,
            )

    def maybe_run_gc_chaos(self, loc: str = "") -> None:
        """Sparsely and deterministically trigger gc.collect() OUTSIDE _sched_lock."""
        if not self.gc_chaos or self._abort_requested or self._finished:
            return
        ident = _orig.orig_get_ident()
        if ident in self._in_gc_chaos or self._sched_lock.owner_tid == ident:
            return
        should_collect = False
        with self._sched_lock:
            if (
                self.gc_chaos
                and not self._abort_requested
                and not self._finished
                and self._gc_count < self._gc_max_count
                and self._gc_rng.next_bound(32) == 0
            ):
                self._gc_count += 1
                count = self._gc_count
                caller = self.get_managed_thread()
                tid_name = caller.name if caller is not None else "T0"
                eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=tid_name,
                    kind="STEP",
                    op="gc.collect",
                    loc=eff_loc,
                    res="gc",
                    detail=f"count={count}",
                )
                should_collect = True
        if should_collect:
            self._in_gc_chaos.add(ident)
            try:
                gc.collect()
            finally:
                self._in_gc_chaos.discard(ident)
        self._drain_unreachable_finalizers_outside_lock(loc=loc)

    def register_finalizer(self, obj_ref: weakref.ref[Any], fin: Any, loc: str = "") -> None:
        """Register a weakref.finalize callback for deterministic cleanup draining."""
        with self._sched_lock:
            if not self._abort_requested and not self._finished:
                self._tracked_finalizers.append((obj_ref, fin, loc))

    def _drain_unreachable_finalizers_outside_lock(self, loc: str = "") -> None:
        ident = _orig.orig_get_ident()
        if ident in self._in_finalizer_drain or self._sched_lock.owner_tid == ident:
            return
        if not self._tracked_finalizers:
            return
        ready: list[tuple[Any, str]] = []
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            remaining: list[tuple[weakref.ref[Any], Any, str]] = []
            for obj_ref, fin, fin_loc in self._tracked_finalizers:
                if not getattr(fin, "alive", False):
                    continue
                if obj_ref() is None:
                    ready.append((fin, fin_loc))
                else:
                    remaining.append((obj_ref, fin, fin_loc))
            self._tracked_finalizers = remaining
        if not ready:
            return
        self._in_finalizer_drain.add(ident)
        try:
            for fin, fin_loc in ready:
                if not getattr(fin, "alive", False):
                    continue
                with self._sched_lock:
                    if self._abort_requested or self._finished:
                        break
                    caller = self.get_managed_thread()
                    tid_name = caller.name if caller is not None else "T0"
                    eff_loc = fin_loc or loc or (caller.loc if caller is not None else "")
                    self._emit_event_locked(
                        step=self.current_step,
                        t=self.virtual_time_ns,
                        tid=tid_name,
                        kind="STEP",
                        op="weakref.finalize",
                        loc=eff_loc,
                        res="",
                        detail="",
                    )
                try:
                    fin()
                except Exception:
                    pass
        finally:
            self._in_finalizer_drain.discard(ident)

    def maybe_run_deterministic_cleanups(self, loc: str = "") -> None:
        """Fire unreachable weakref.finalize callbacks deterministically outside _sched_lock."""
        if self._abort_requested or self._finished or not self._tracked_finalizers:
            return
        self._drain_unreachable_finalizers_outside_lock(loc=loc)

    def register_asyncgen(self, agen: Any) -> None:
        """Track an async generator in deterministic creation order."""
        with self._sched_lock:
            key = id(agen)
            existing = self._tracked_asyncgens.get(key)
            if existing is not None and existing[1]() is agen:
                return
            self._next_asyncgen_seq += 1
            self._tracked_asyncgens[key] = (self._next_asyncgen_seq, weakref.ref(agen))

    def permute_asyncgens(self, agens: Any, loc: str = "") -> list[Any]:
        """Canonically order and deterministically permute async generators for shutdown."""
        out = list(agens)
        if len(out) <= 1 or self._should_bypass_sync():
            return out
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return out
            seq_map: dict[int, int] = {}
            for ag in out:
                key = id(ag)
                entry = self._tracked_asyncgens.get(key)
                if entry is not None and entry[1]() is ag:
                    seq_map[key] = entry[0]
                else:
                    self._next_asyncgen_seq += 1
                    seq = self._next_asyncgen_seq
                    self._tracked_asyncgens[key] = (seq, weakref.ref(ag))
                    seq_map[key] = seq
            out.sort(key=lambda ag: seq_map[id(ag)])
            for i in range(len(out) - 1, 0, -1):
                j = self._async_sync_rng.next_bound(i + 1)
                if i != j:
                    out[i], out[j] = out[j], out[i]
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op="asyncio.shutdown_asyncgens",
                loc=eff_loc,
                res="asyncgens",
                detail=f"count={len(out)}",
            )
            return out

    def shuffle_collection(self, items: Any, *, type_name: str = "set", loc: str = "") -> list[Any]:
        """Canonically sort and Fisher-Yates shuffle collection items deterministically."""
        out = list(items)
        if len(out) <= 1 or self._should_bypass_sync():
            return out
        out.sort(key=lambda x: (type(x).__module__, type(x).__qualname__, _safe_repr(x)))
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return out
            for i in range(len(out) - 1, 0, -1):
                j = self._collection_rng.next_bound(i + 1)
                if i != j:
                    out[i], out[j] = out[j], out[i]
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="RANDOM",
                op="collection.shuffle",
                loc=eff_loc,
                res=type_name,
                detail=f"count={len(out)}",
            )
            return out

    def record_fragile_assert(
        self,
        elapsed: float,
        threshold: float,
        margin_pct: float,
        loc: str = "",
    ) -> None:
        """Record a fragile timing assertion margin warning to emit on clean finish."""
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            caller = self.get_managed_thread()
            eff_loc = loc or (caller.loc if caller is not None else "")
            if eff_loc not in self._fragile_asserts:
                self._fragile_asserts[eff_loc] = (float(elapsed), float(threshold), float(margin_pct))

    def record_mtime_drift(self, mtime_val: float, virtual_val: float, loc: str = "") -> None:
        """Emit deduplicated diagnostic and RuntimeWarning when native mtime meets virtual clock."""
        eff_loc = loc
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = loc or (caller.loc if caller is not None else "")
            if eff_loc in self._reported_mtime_drifts:
                return
            self._reported_mtime_drifts.add(eff_loc)
            self.event_writer.emit(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op="diag.mtime_drift",
                loc=eff_loc,
                res="mtime",
                detail="native_mtime_vs_virtual_clock",
            )
        warnings.warn(
            f"Native file mtime ({mtime_val}) compared against virtual clock ({virtual_val}) at {eff_loc or '<unknown>'}",
            RuntimeWarning,
            stacklevel=2,
        )

    def record_temp_access(self, raw_path: Any, op: str, loc: str = "") -> None:
        """Track shared temp path accesses across tests and emit diag.temp_collision on conflict."""
        if self.temp_tracker is None or self._should_bypass_sync():
            return
        collision = self.temp_tracker.record_access(
            self.test_id or "run",
            raw_path,
            op,
            run_dir=self.schedule_writer.path.parent,
        )
        if collision is None:
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            if collision in self._reported_temp_collisions:
                return
            self._reported_temp_collisions.add(collision)
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = loc or (caller.loc if caller is not None else "")
            self._temp_collisions.append((collision, eff_loc))
            self.event_writer.emit(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op="diag.temp_collision",
                loc=eff_loc,
                res="temp_path",
                detail=collision,
            )

    def record_file_read(self, raw_path: Any) -> None:
        """Record a regular file read into the run manifest."""
        if self.manifest is not None:
            self.manifest.record_file_read(raw_path)

    def record_fs_access(self, raw_path: Any) -> None:
        """Record a filesystem access capability into the run manifest."""
        if self.manifest is not None:
            self.manifest.record_fs_access(raw_path)

    def record_env_read(self, key: str, value: str | None) -> None:
        """Record an environment variable read into the run manifest."""
        if self.manifest is not None:
            self.manifest.record_env_read(key, value)

    def record_clock_read(self, api: str) -> None:
        """Record a clock API read into the run manifest."""
        if self.manifest is not None:
            self.manifest.record_clock_read(api)

    def record_entropy_read(self, count: int = 1) -> None:
        """Record entropy/RNG reads into the run manifest."""
        if self.manifest is not None:
            self.manifest.record_entropy_read(count)

    def record_module_loaded(self, module_name: str, module_file: Any = None) -> None:
        """Record a loaded user module into the run manifest."""
        if self.manifest is not None:
            self.manifest.record_module_loaded(module_name, module_file)

    def record_subprocess_spawn(
        self,
        argv: Any,
        cwd: Any = None,
        proc: Any = None,
        exit_code: int | None = None,
    ) -> list[Any] | None:
        """Record a spawned subprocess into the run manifest."""
        if self.manifest is not None:
            return self.manifest.record_subprocess(argv, cwd=cwd, proc=proc, exit_code=exit_code)
        return None

    def update_subprocess_exit_code(self, entry: Any, exit_code: int) -> None:
        """Update the persisted exit code for a recorded subprocess."""
        if self.manifest is not None and entry is not None:
            self.manifest.update_subprocess_exit_code(entry, exit_code)

    def emit_state_leak(self, res: str, detail: str, loc: str = "") -> None:
        """Emit a STEP event recording a detected state leak."""
        with self._sched_lock:
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = loc or (caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op="state.leak",
                loc=eff_loc,
                res=res,
                detail=detail,
            )

    def register_spawned_process(self, proc: Any, cmd: str, loc: str = "") -> None:
        """Track a spawned Popen instance for leaked-process auditing at teardown."""
        with self._sched_lock:
            self._spawned_procs.append((proc, cmd, loc))

    def register_spawned_pid(self, pid: int, pgid: int | None = None) -> None:
        """Track a child PID (and optional pgid) in both session and global registries."""
        if not isinstance(pid, int) or pid <= 0:
            return
        norm_pgid = pgid if isinstance(pgid, int) and pgid > 0 else None
        with self._sched_lock:
            existing = self._session_child_pids.get(pid)
            self._session_child_pids[pid] = norm_pgid if norm_pgid is not None else existing
        register_tracked_child_pid(pid, norm_pgid)

    def unregister_spawned_pid(self, pid: int) -> None:
        """Unregister a child PID from session and global registries."""
        if not isinstance(pid, int) or pid <= 0:
            return
        with self._sched_lock:
            self._session_child_pids.pop(pid, None)
        unregister_tracked_child_pid(pid)

    def _cleanup_and_check_spawned_procs(self) -> None:
        """Check for unawaited/running child or orphan processes at teardown, terminate cleanly, and record failure."""
        with self._sched_lock:
            tracked = list(self._spawned_procs)
            self._spawned_procs.clear()
            session_pids = list(self._session_child_pids.items())
            self._session_child_pids.clear()

        audit_enabled = bool(self.detect_external_io or self.detect_subprocess)
        leaked: list[tuple[Any, str, str]] = []
        handled_pids: set[int] = set()
        for proc, cmd, spawn_loc in tracked:
            try:
                is_running = proc.poll() is None
            except Exception:
                is_running = False
            if is_running:
                if audit_enabled:
                    leaked.append((proc, cmd, spawn_loc))
                try:
                    proc.terminate()
                    proc.wait(timeout=0.5 if not audit_enabled else 2.0)
                except Exception:
                    try:
                        proc.kill()
                        proc.wait(timeout=0.5 if not audit_enabled else 2.0)
                    except Exception:
                        pass
            pid = getattr(proc, "pid", None)
            if isinstance(pid, int) and pid > 0:
                handled_pids.add(pid)
                unregister_tracked_child_pid(pid)

        orphans: list[tuple[int, int, str, str, str]] = []
        if self.detect_subprocess and os.name == "posix" and tracked:
            tracked_by_pid: dict[int, tuple[str, str]] = {}
            for proc, cmd, spawn_loc in tracked:
                pid = getattr(proc, "pid", None)
                if isinstance(pid, int) and pid > 0:
                    tracked_by_pid[pid] = (cmd, spawn_loc)
            if tracked_by_pid:
                orphans = self._find_and_kill_orphan_procs(tracked_by_pid)

        if audit_enabled:
            for _proc, cmd, spawn_loc in leaked:
                self.had_external_io = True
                self.event_writer.emit(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid="T0",
                    kind="EXTERNAL_IO",
                    op="subprocess.leaked",
                    loc=spawn_loc,
                    res="proc",
                    detail=f"cmd={cmd}",
                )
            for orphan_pid, parent_pid, orphan_cmd, parent_cmd, spawn_loc in orphans:
                self.had_external_io = True
                self.event_writer.emit(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid="T0",
                    kind="EXTERNAL_IO",
                    op="subprocess.orphan",
                    loc=spawn_loc,
                    res="proc",
                    detail=f"pid={orphan_pid} parent_pid={parent_pid} cmd={orphan_cmd or parent_cmd}",
                )

            if self.result_status == "pass":
                if leaked:
                    _, first_cmd, first_loc = leaked[0]
                    self.result_status = "fail"
                    self.failure_info = FailureInfo(
                        kind="external_io",
                        message=f"Leaked subprocess detected ({len(leaked)} unawaited): {first_cmd}",
                        step=self.current_step,
                        thread="T0",
                        location=self._parse_loc_info(first_loc),
                    )
                elif orphans:
                    orphan_pid, parent_pid, orphan_cmd, parent_cmd, first_loc = orphans[0]
                    self.result_status = "fail"
                    self.failure_info = FailureInfo(
                        kind="external_io",
                        message=(
                            f"Orphan subprocess detected ({len(orphans)} surviving): "
                            f"pid={orphan_pid} parent_pid={parent_pid} cmd={orphan_cmd or parent_cmd}"
                        ),
                        step=self.current_step,
                        thread="T0",
                        location=self._parse_loc_info(first_loc),
                    )

        rt, rt_pid = _get_active_resource_tracker()
        if self.exit_on_hang and rt is not None and rt_pid is not None:
            handled_pids.add(rt_pid)
            unregister_tracked_child_pid(rt_pid)
            try:
                rt._stop(use_blocking_lock=False, wait_timeout=0.3)
            except Exception:
                pass
        elif rt_pid is not None:
            handled_pids.add(rt_pid)

        remaining_pids = [(pid, pgid) for pid, pgid in session_pids if pid not in handled_pids]
        if remaining_pids:
            terminate_tracked_child_processes(remaining_pids)

    def _parse_loc_info(self, loc: str) -> LocationInfo | None:
        if loc and ":" in loc:
            f, _, lno = loc.rpartition(":")
            try:
                return LocationInfo(file=f, line=int(lno), function="")
            except ValueError:
                return None
        return None

    @staticmethod
    def _run_unpatched_command(argv: list[str], timeout_s: float = 1.5) -> tuple[int | None, str]:
        """Run a helper command and drain stdout using only unpatched OS/time/select primitives."""
        try:
            proc = _orig.orig_Popen(
                argv,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
            )
        except Exception:
            return None, ""

        stdout_pipe = proc.stdout
        chunks: list[bytes] = []
        deadline = _orig.orig_monotonic() + max(0.0, float(timeout_s))
        timed_out = False
        try:
            if stdout_pipe is not None:
                fd = stdout_pipe.fileno()
                while True:
                    remaining = deadline - _orig.orig_monotonic()
                    if remaining <= 0.0:
                        timed_out = True
                        break
                    try:
                        rlist, _, _ = _orig.orig_select_select([fd], [], [], remaining)
                    except InterruptedError:
                        continue
                    if not rlist:
                        timed_out = True
                        break
                    try:
                        chunk = os.read(fd, 65536)
                    except (BlockingIOError, InterruptedError):
                        continue
                    if not chunk:
                        break
                    chunks.append(chunk)
        finally:
            if stdout_pipe is not None:
                try:
                    stdout_pipe.close()
                except Exception:
                    pass

        rc: int | None = None
        if not timed_out:
            rc = proc.poll()
            while rc is None:
                if _orig.orig_monotonic() >= deadline:
                    timed_out = True
                    break
                _orig.orig_sleep(0.002)
                rc = proc.poll()

        if timed_out:
            try:
                proc.kill()
            except Exception:
                pass
            reap_deadline = _orig.orig_monotonic() + 0.5
            while proc.poll() is None and _orig.orig_monotonic() < reap_deadline:
                _orig.orig_sleep(0.005)
            return None, ""

        return rc, b"".join(chunks).decode("utf-8", errors="replace")

    def _find_and_kill_orphan_procs(
        self, tracked_by_pid: dict[int, tuple[str, str]]
    ) -> list[tuple[int, int, str, str, str]]:
        """Scan POSIX process table for surviving children/process-group orphans and terminate them."""
        orphans: list[tuple[int, int, str, str, str]] = []
        my_pid = os.getpid()
        my_pgid = os.getpgrp()
        rc, stdout = self._run_unpatched_command(
            ["ps", "-eo", "pid=,ppid=,pgid=,comm="],
            timeout_s=2.0,
        )
        if rc != 0 or not stdout:
            return orphans

        for line in stdout.splitlines():
            parts = line.strip().split(None, 3)
            if len(parts) < 3:
                continue
            try:
                pid = int(parts[0])
                ppid = int(parts[1])
                pgid = int(parts[2])
            except ValueError:
                continue
            comm = parts[3].strip() if len(parts) > 3 else ""
            if pid <= 1 or pid == my_pid or pid in tracked_by_pid:
                continue
            matched_parent: int | None = None
            if ppid in tracked_by_pid:
                matched_parent = ppid
            elif pgid in tracked_by_pid and pgid != my_pgid:
                matched_parent = pgid
            if matched_parent is None:
                continue
            parent_cmd, spawn_loc = tracked_by_pid[matched_parent]
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                continue
            except Exception:
                pass
            # Brief poll then SIGKILL if still alive
            still_alive = False
            for _ in range(10):
                try:
                    os.kill(pid, 0)
                    still_alive = True
                except ProcessLookupError:
                    still_alive = False
                    break
                except Exception:
                    still_alive = False
                    break
                _orig.orig_sleep(0.02)
            if still_alive:
                try:
                    os.kill(pid, signal.SIGKILL)
                except Exception:
                    pass
            orphans.append((pid, matched_parent, comm, parent_cmd, spawn_loc))
        return orphans

    # ------------------------------------------------------------------
    # Random / User RNG
    # ------------------------------------------------------------------

    def next_user_seed(self, op: str = "random", loc: str = "") -> int:
        with self._sched_lock:
            val = self._user_rng.next_u64()
            caller = self.get_managed_thread()
            if caller is not None:
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="RANDOM",
                    op=op,
                    loc=self._turbo_eff_loc_locked(loc, caller.loc),
                    res="",
                    detail="",
                )
            return val

    def next_user_u64(self) -> int:
        with self._sched_lock:
            return self._user_rng.next_u64()

    def next_user_bound(self, bound: int) -> int:
        with self._sched_lock:
            return self._user_rng.next_bound(bound)

    def next_entropy_u64(self) -> int:
        with self._sched_lock:
            return self._entropy_rng.next_u64()

    def next_entropy_bound(self, bound: int) -> int:
        with self._sched_lock:
            return self._entropy_rng.next_bound(bound)

    def next_entropy_bytes(self, n: int) -> bytes:
        if n < 0:
            raise ValueError("negative argument not allowed")
        if n == 0:
            return b""
        out = bytearray()
        with self._sched_lock:
            while len(out) < n:
                out.extend(self._entropy_rng.next_u64().to_bytes(8, "little"))
        return bytes(out[:n])

    # ------------------------------------------------------------------
    # Resource Leak Detection & Asyncio Cancel Chaos
    # ------------------------------------------------------------------

    def _internal_open_fds(self) -> set[int]:
        excluded: set[int] = set()
        tracker = getattr(sys.modules.get("multiprocessing.resource_tracker"), "_resource_tracker", None)
        for fd in (getattr(tracker, "_fd", None), getattr(get_active_process_watchdog(), "_stdin_fd", None)):
            if isinstance(fd, int) and fd >= 0:
                excluded.add(fd)
        if isinstance(self.snapshot_control_pipe, int) and self.snapshot_control_pipe >= 0:
            excluded.add(self.snapshot_control_pipe)
        candidates: list[Any] = [
            getattr(self.schedule_writer, "_fp", None),
            getattr(self.event_writer, "_fp", None),
            getattr(self.event_writer, "_spool_fp", None),
        ]
        for fp in candidates:
            if fp is not None and not getattr(fp, "closed", True):
                try:
                    excluded.add(fp.fileno())
                except Exception:
                    pass
        return excluded

    def _snapshot_open_fds(self) -> set[int]:
        open_fds = _list_open_fds()
        if open_fds is None:
            return set()
        return open_fds - self._internal_open_fds()

    def register_thread_pool(self, pool: Any, loc: str = "") -> None:
        if not self.check_resource_leaks:
            return
        with self._sched_lock:
            self._tracked_thread_pools.append((pool, loc))

    @staticmethod
    def _is_socket_open(sock: Any) -> bool:
        try:
            return sock.fileno() != -1
        except Exception:
            return False

    @staticmethod
    def _sock_host_port(sock: Any) -> tuple[str | None, int | None]:
        try:
            addr = sock.getsockname()
            if isinstance(addr, tuple) and len(addr) >= 2 and isinstance(addr[1], int):
                return str(addr[0]), int(addr[1])
        except Exception:
            pass
        return None, None

    def register_socket(self, sock: Any, loc: str = "") -> None:
        if not (self.check_resource_leaks or self.detect_port_leaks or self.record_manifest):
            return
        with self._sched_lock:
            if self.check_resource_leaks:
                self._tracked_sockets.append((weakref.ref(sock), loc))
            self._tracked_sockets_meta[id(sock)] = [weakref.ref(sock), loc, None, None, False]

    def on_socket_bind(
        self,
        sock: Any,
        host: str,
        port: int | None = None,
        *,
        requested_port: int | None = None,
        loc: str = "",
    ) -> None:
        """Record socket bind metadata, manifest endpoint, and hardcoded-port diagnostics."""
        req_port = port if requested_port is None else requested_port
        actual_host: str | None = host
        actual_port: int | None = port
        if (actual_port is None or actual_port == 0) and sock is not None:
            sock_host, sock_port = self._sock_host_port(sock)
            if sock_port is not None:
                actual_port = sock_port
            if sock_host is not None and not actual_host:
                actual_host = sock_host

        with self._sched_lock:
            if self.check_resource_leaks or self.detect_port_leaks or self.record_manifest:
                sock_id = id(sock)
                entry = self._tracked_sockets_meta.get(sock_id)
                if entry is not None and entry[0]() is sock:
                    if loc and not entry[1]:
                        entry[1] = loc
                    entry[2] = actual_host
                    entry[3] = actual_port
                else:
                    self._tracked_sockets_meta[sock_id] = [
                        weakref.ref(sock),
                        loc,
                        actual_host,
                        actual_port,
                        False,
                    ]
            if self.manifest is not None and actual_host is not None:
                self.manifest.record_network_endpoint(
                    str(actual_host),
                    actual_port,
                    "bind",
                    loopback_owned_by_tree=True,
                )
            if (
                (req_port is None or req_port == 0)
                and isinstance(actual_port, int)
                and not isinstance(actual_port, bool)
                and actual_port > 0
            ):
                self._ephemeral_bound_ports.add(actual_port)
            if (
                self.detect_port_leaks
                and isinstance(req_port, int)
                and not isinstance(req_port, bool)
                and req_port > 0
                and req_port not in self._ephemeral_bound_ports
            ):
                caller = self.get_managed_thread()
                tid_name = caller.name if caller is not None else "T0"
                eff_loc = loc or (caller.loc if caller is not None else "")
                target = f"{actual_host or ''}:{req_port}"
                self.event_writer.emit(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=tid_name,
                    kind="STEP",
                    op="diag.port_leak",
                    loc=eff_loc,
                    res="hardcoded_bind",
                    detail=f"addr={target} port={req_port}",
                )
                self._port_leak_issues.append(
                    ("hardcoded_bind", eff_loc, f"Hardcoded port bind on {target}")
                )

    def on_socket_listen(self, sock: Any, loc: str = "") -> None:
        """Mark a tracked socket as actively listening."""
        with self._sched_lock:
            if not (self.check_resource_leaks or self.detect_port_leaks or self.record_manifest):
                return
            sock_id = id(sock)
            entry = self._tracked_sockets_meta.get(sock_id)
            if entry is not None and entry[0]() is sock:
                entry[4] = True
                if loc and not entry[1]:
                    entry[1] = loc
                if entry[3] is None:
                    bhost, bport = self._sock_host_port(sock)
                    entry[2] = bhost
                    entry[3] = bport
            else:
                bhost, bport = self._sock_host_port(sock)
                self._tracked_sockets_meta[sock_id] = [
                    weakref.ref(sock),
                    loc,
                    bhost,
                    bport,
                    True,
                ]

    def _collect_descendant_pids(self, root_pids: set[int]) -> set[int]:
        """Collect root_pids and all their POSIX descendant PIDs."""
        owned = set(root_pids)
        children_by_ppid: dict[int, list[int]] = {}
        try:
            if os.path.isdir("/proc"):
                for name in _orig.orig_listdir("/proc"):
                    if not name.isdigit():
                        continue
                    pid = int(name)
                    try:
                        with _orig.orig_builtins_open(f"/proc/{pid}/stat", "r", encoding="utf-8") as fp:
                            stat_line = fp.read()
                        rparen = stat_line.rfind(")")
                        if rparen == -1:
                            continue
                        rest = stat_line[rparen + 2 :].split()
                        if len(rest) >= 2:
                            ppid = int(rest[1])
                            children_by_ppid.setdefault(ppid, []).append(pid)
                    except Exception:
                        continue
            else:
                rc, stdout = self._run_unpatched_command(
                    ["ps", "-eo", "pid=,ppid="],
                    timeout_s=1.5,
                )
                if rc != 0:
                    return owned
                for line in stdout.splitlines():
                    parts = line.split()
                    if len(parts) < 2:
                        continue
                    try:
                        pid = int(parts[0])
                        ppid = int(parts[1])
                    except ValueError:
                        continue
                    children_by_ppid.setdefault(ppid, []).append(pid)
        except Exception:
            return owned

        q: deque[int] = deque(root_pids)
        while q:
            cur = q.popleft()
            for child in children_by_ppid.get(cur, ()):
                if child not in owned:
                    owned.add(child)
                    q.append(child)
        return owned

    def _is_port_owned_by_spawned_procs(self, port: int, spawned_pids: set[int]) -> bool:
        """Check via lsof or /proc if any spawned process or descendant listens on TCP port."""
        if not spawned_pids or os.name != "posix":
            return False
        descendants = self._collect_descendant_pids(spawned_pids)
        lsof_bin = (
            "/usr/sbin/lsof"
            if os.path.exists("/usr/sbin/lsof")
            else ("/usr/bin/lsof" if os.path.exists("/usr/bin/lsof") else "lsof")
        )
        rc, stdout = self._run_unpatched_command(
            [lsof_bin, "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-F", "p"],
            timeout_s=1.5,
        )
        if rc in (0, 1):
            for line in stdout.splitlines():
                if line.startswith("p"):
                    try:
                        if int(line[1:].strip()) in descendants:
                            return True
                    except ValueError:
                        continue
            return False

        # Fallback to /proc/net/tcp{,6} on Linux if lsof is unavailable
        if os.path.isdir("/proc"):
            inodes: set[str] = set()
            for tcp_path in ("/proc/net/tcp", "/proc/net/tcp6"):
                try:
                    with _orig.orig_builtins_open(tcp_path, "r", encoding="utf-8") as fp:
                        next(fp, None)
                        for line in fp:
                            cols = line.split()
                            if len(cols) < 10 or cols[3] != "0A":
                                continue
                            _, _, hex_port = cols[1].rpartition(":")
                            if int(hex_port, 16) == port:
                                inodes.add(f"socket:[{cols[9]}]")
                except Exception:
                    continue
            if inodes:
                for pid in descendants:
                    fd_dir = f"/proc/{pid}/fd"
                    try:
                        for fd_name in _orig.orig_listdir(fd_dir):
                            try:
                                if os.readlink(f"{fd_dir}/{fd_name}") in inodes:
                                    return True
                            except OSError:
                                continue
                    except OSError:
                        continue
        return False

    def is_loopback_listener_owned(self, host: str, port: int) -> bool:
        """Return True if an open tracked socket or spawned child tree owns the loopback port."""
        if not host or not _is_loopback_host(host) or not isinstance(port, int) or port <= 0:
            return False
        spawned_pids: set[int] = set()
        with self._sched_lock:
            for entry in list(self._tracked_sockets_meta.values()):
                sock_ref, _loc, bound_host, bound_port, _is_listening = entry
                sock = sock_ref()
                if sock is None or not self._is_socket_open(sock):
                    continue
                if bound_port is None:
                    bhost, bport = self._sock_host_port(sock)
                    if bport is not None:
                        bound_host, bound_port = bhost, bport
                        entry[2], entry[3] = bhost, bport
                if bound_port != port:
                    continue
                bh = str(bound_host or "").strip().lower().strip("[]")
                if bh in ("", "0.0.0.0", "::") or _is_loopback_host(bh):
                    return True
            for proc, _cmd, _loc in self._spawned_procs:
                pid = getattr(proc, "pid", None)
                if isinstance(pid, int) and pid > 0:
                    spawned_pids.add(pid)
        if spawned_pids and os.name == "posix":
            return self._is_port_owned_by_spawned_procs(port, spawned_pids)
        return False

    def on_socket_connect(self, host: str, port: int | None = None, loc: str = "") -> None:
        """Record socket connect in manifest and flag unowned external loopback listeners."""
        host_str = str(host or "").strip()
        is_loopback = bool(host_str and _is_loopback_host(host_str))
        owned = False
        if is_loopback and isinstance(port, int) and not isinstance(port, bool) and port > 0:
            owned = self.is_loopback_listener_owned(host_str, port)
        with self._sched_lock:
            if self.manifest is not None and host_str:
                self.manifest.record_network_endpoint(
                    host_str,
                    port,
                    "connect",
                    loopback_owned_by_tree=owned,
                )
            if (
                self.detect_port_leaks
                and is_loopback
                and isinstance(port, int)
                and not isinstance(port, bool)
                and port > 0
                and not owned
            ):
                caller = self.get_managed_thread()
                tid_name = caller.name if caller is not None else "T0"
                eff_loc = loc or (caller.loc if caller is not None else "")
                target = f"{host_str}:{port}"
                self.event_writer.emit(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=tid_name,
                    kind="STEP",
                    op="diag.port_leak",
                    loc=eff_loc,
                    res="external_loopback_listener",
                    detail=f"addr={target} port={port}",
                )
                self._port_leak_issues.append(
                    (
                        "external_loopback_listener",
                        eff_loc,
                        f"Connected to external loopback listener on {target}",
                    )
                )

    def _check_and_cleanup_port_leaks(self) -> None:
        """Check for unclosed listening sockets at teardown, close them, and fail run on port leaks."""
        if not self.detect_port_leaks:
            return
        unclosed_listeners: list[tuple[Any, str, Any, Any]] = []
        for entry in list(self._tracked_sockets_meta.values()):
            sock_ref, sock_loc, bound_host, bound_port, is_listening = entry
            sock = sock_ref()
            if sock is None or not self._is_socket_open(sock):
                continue
            listening = bool(is_listening)
            if not listening and hasattr(socket, "SO_ACCEPTCONN"):
                try:
                    listening = bool(sock.getsockopt(socket.SOL_SOCKET, socket.SO_ACCEPTCONN))
                except OSError:
                    pass
            if listening:
                if bound_port is None:
                    bhost, bport = self._sock_host_port(sock)
                    if bport is not None:
                        bound_host, bound_port = bhost, bport
                unclosed_listeners.append((sock, sock_loc, bound_host, bound_port))

        for sock, sock_loc, bound_host, bound_port in unclosed_listeners:
            host_str = "" if bound_host is None else str(bound_host)
            port_str = "" if bound_port is None else str(bound_port)
            self.event_writer.emit(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid="T0",
                kind="STEP",
                op="diag.port_leak",
                loc=sock_loc,
                res="unclosed_listener",
                detail=f"addr={host_str}:{port_str}",
            )
            self._port_leak_issues.append(
                ("unclosed_listener", sock_loc, f"Unclosed listening socket on {host_str}:{port_str}")
            )
            try:
                _orig.orig_socket_close(sock)
            except Exception:
                try:
                    sock.close()
                except Exception:
                    pass

        if self._port_leak_issues and self.result_status == "pass":
            _kind, first_loc, first_msg = self._port_leak_issues[0]
            self.result_status = "fail"
            self.failure_info = FailureInfo(
                kind="port_leak",
                message=f"Port leak detected ({len(self._port_leak_issues)}): {first_msg}",
                step=self.current_step,
                thread="T0",
                location=self._parse_loc_info(first_loc),
            )

    @staticmethod
    def _is_macos_resolver_fd_name(name: str) -> bool:
        return "/var/run/mDNSResponder" in name or "com.apple.netsrc" in name

    def _filter_macos_resolver_fds(self, fds: set[int]) -> set[int]:
        """Exclude macOS system resolver FDs (mDNSResponder / com.apple.netsrc) from leak checks."""
        if not fds or sys.platform != "darwin":
            return fds
        fd_spec = ",".join(str(fd) for fd in sorted(fds))
        lsof_bin = (
            "/usr/sbin/lsof"
            if os.path.exists("/usr/sbin/lsof")
            else ("/usr/bin/lsof" if os.path.exists("/usr/bin/lsof") else "lsof")
        )
        try:
            with _orig.suspend_blockbuster():
                _, stdout = self._run_unpatched_command(
                    [lsof_bin, "-nP", "-a", "-p", str(os.getpid()), "-d", fd_spec, "-F", "fn"],
                    timeout_s=2.0,
                )
        except (OSError, subprocess.SubprocessError):
            return fds
        if not stdout:
            return fds
        excluded: set[int] = set()
        current_fd: int | None = None
        for line in stdout.splitlines():
            if not line:
                continue
            tag = line[0]
            val = line[1:]
            if tag == "f":
                try:
                    current_fd = int(val)
                except ValueError:
                    current_fd = None
            elif tag == "n" and current_fd is not None:
                if self._is_macos_resolver_fd_name(val):
                    excluded.add(current_fd)
        return fds - excluded

    def _check_and_cleanup_resource_leaks(self) -> None:
        if not self.check_resource_leaks:
            return
        leaked_pools = [
            (pool, pool_loc)
            for pool, pool_loc in self._tracked_thread_pools
            if not getattr(pool, "_shutdown", True)
        ]
        if leaked_pools:
            self.event_writer.emit(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid="T0",
                kind="STEP",
                op="diag.resource_leak",
                loc=leaked_pools[0][1],
                res="threadpool",
                detail=f"count={len(leaked_pools)}",
            )
            for pool, _ in leaked_pools:
                try:
                    pool.shutdown(wait=False, cancel_futures=True)
                except Exception:
                    pass

        leaked_sockets: list[tuple[Any, str]] = []
        sock_fds: set[int] = set()
        for sock_ref, sock_loc in self._tracked_sockets:
            sock = sock_ref()
            if sock is None:
                continue
            try:
                fd = sock.fileno()
            except Exception:
                fd = -1
            if fd != -1 and fd not in self._baseline_fds:
                sock_fds.add(fd)
                leaked_sockets.append((sock, sock_loc))
        if leaked_sockets:
            self.event_writer.emit(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid="T0",
                kind="STEP",
                op="diag.resource_leak",
                loc=leaked_sockets[0][1],
                res="socket",
                detail=f"count={len(leaked_sockets)}",
            )
            for sock, _ in leaked_sockets:
                try:
                    sock.close()
                except Exception:
                    pass

        after_fds = self._snapshot_open_fds()
        extra_fds = after_fds - self._baseline_fds - sock_fds
        if extra_fds:
            extra_fds = self._filter_macos_resolver_fds(extra_fds)
        if extra_fds:
            self.event_writer.emit(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid="T0",
                kind="STEP",
                op="diag.resource_leak",
                loc="",
                res="fd",
                detail=f"count={len(extra_fds)}",
            )

        if (
            leaked_pools or leaked_sockets or extra_fds or self._context_leaks
        ) and self.result_status == "pass":
            if leaked_pools:
                msg = f"Resource leak detected: {len(leaked_pools)} unclosed threadpool(s)"
                first_loc = leaked_pools[0][1]
            elif leaked_sockets:
                msg = f"Resource leak detected: {len(leaked_sockets)} unclosed socket(s)"
                first_loc = leaked_sockets[0][1]
            elif extra_fds:
                msg = f"Resource leak detected: {len(extra_fds)} leaked file descriptor(s)"
                first_loc = ""
            else:
                first_res, first_loc, first_detail = self._context_leaks[0]
                msg = f"Context/thread-local leak detected ({first_res}): {first_detail}"
            self.result_status = "fail"
            self.failure_info = FailureInfo(
                kind="resource_leak",
                message=msg,
                step=self.current_step,
                thread="T0",
                location=self._parse_loc_info(first_loc),
            )

    def register_asyncio_loop(self, loop: Any) -> None:
        with self._sched_lock:
            loop_id = id(loop)
            if loop_id not in self._tracked_asyncio_loops:
                self._tracked_asyncio_loops[loop_id] = weakref.ref(loop)

    def _get_asyncio_task_label_locked(self, task: Any) -> str:
        raw_id = id(task)
        label = self._asyncio_task_ids.get(raw_id)
        if label is None:
            self._next_asyncio_task_id += 1
            label = f"task:{self._next_asyncio_task_id}"
            self._asyncio_task_ids[raw_id] = label
            try:
                weakref.finalize(task, self._asyncio_task_ids.pop, raw_id, None)
            except TypeError:
                pass
        return label

    def get_asyncio_task_label(self, task: Any) -> str:
        with self._sched_lock:
            return self._get_asyncio_task_label_locked(task)

    @staticmethod
    def _asyncio_coro_name(task: Any) -> str:
        get_coro = getattr(task, "get_coro", None)
        coro = get_coro() if callable(get_coro) else getattr(task, "_coro", None)
        if coro is not None:
            return getattr(coro, "__qualname__", None) or getattr(coro, "__name__", None) or type(coro).__name__
        get_name = getattr(task, "get_name", None)
        return str(get_name()) if callable(get_name) else type(task).__name__

    @staticmethod
    def _match_module_or_path(mod_name: str, filename: str, prefixes: tuple[str, ...]) -> bool:
        for prefix in prefixes:
            if mod_name == prefix or mod_name.startswith(prefix + "."):
                return True
        if filename:
            norm = filename.replace("\\", "/")
            for prefix in prefixes:
                marker = "/" + prefix.replace(".", "/") + "/"
                if marker in norm:
                    return True
        return False

    @staticmethod
    def _is_cancel_chaos_excluded_task(task: Any) -> bool:
        """Exclude pytest/pluggy runner tasks and anyio._backends root/innermost tasks from cancel_chaos."""
        get_coro = getattr(task, "get_coro", None)
        coro = get_coro() if callable(get_coro) else getattr(task, "_coro", None)
        seen_coros: set[int] = set()
        cur = coro
        innermost_mod = ""
        innermost_file = ""
        is_root = True
        while cur is not None and id(cur) not in seen_coros:
            seen_coros.add(id(cur))
            frame = (
                getattr(cur, "cr_frame", None)
                or getattr(cur, "gi_frame", None)
                or getattr(cur, "ag_frame", None)
            )
            code = (
                getattr(cur, "cr_code", None)
                or getattr(cur, "gi_code", None)
                or getattr(cur, "ag_code", None)
            )
            mod = ""
            if frame is not None:
                f_globals = getattr(frame, "f_globals", None)
                if isinstance(f_globals, dict):
                    mod = str(f_globals.get("__name__", "") or "")
                if code is None:
                    code = getattr(frame, "f_code", None)
            filename = str(getattr(code, "co_filename", "") or "") if code is not None else ""
            if mod or filename:
                if RewindScheduler._match_module_or_path(mod, filename, ("_pytest", "pluggy")):
                    return True
                if is_root and RewindScheduler._match_module_or_path(mod, filename, ("anyio._backends",)):
                    return True
                innermost_mod = mod
                innermost_file = filename
            is_root = False
            cur = (
                getattr(cur, "cr_await", None)
                or getattr(cur, "gi_yieldfrom", None)
                or getattr(cur, "ag_await", None)
            )

        get_stack = getattr(task, "get_stack", None)
        stack: list[Any] = []
        if callable(get_stack):
            try:
                stack = list(get_stack())
            except Exception:
                stack = []
        for idx, frame in enumerate(stack):
            f_globals = getattr(frame, "f_globals", None)
            mod = str(f_globals.get("__name__", "") or "") if isinstance(f_globals, dict) else ""
            f_code = getattr(frame, "f_code", None)
            filename = str(getattr(f_code, "co_filename", "") or "") if f_code is not None else ""
            if RewindScheduler._match_module_or_path(mod, filename, ("_pytest", "pluggy")):
                return True
            if idx == 0 and RewindScheduler._match_module_or_path(mod, filename, ("anyio._backends",)):
                return True
        if stack:
            inner_frame = stack[-1]
            f_globals = getattr(inner_frame, "f_globals", None)
            innermost_mod = str(f_globals.get("__name__", "") or "") if isinstance(f_globals, dict) else ""
            f_code = getattr(inner_frame, "f_code", None)
            innermost_file = str(getattr(f_code, "co_filename", "") or "") if f_code is not None else ""
        if innermost_mod or innermost_file:
            if RewindScheduler._match_module_or_path(innermost_mod, innermost_file, ("anyio._backends",)):
                return True
        return False

    def maybe_asyncio_cancel_chaos(self, loop: Any, candidates: list[Any], loc: str = "") -> None:
        if not self.cancel_chaos or not candidates:
            return
        target: Any = None
        with self._sched_lock:
            if (
                not self.cancel_chaos
                or self._abort_requested
                or self._finished
                or self._chaos_cancel_count >= 2
            ):
                return
            eligible: list[tuple[Any, str]] = []
            for task in candidates:
                if self._is_cancel_chaos_excluded_task(task):
                    continue
                label = self._get_asyncio_task_label_locked(task)
                if not task.done() and label not in self._chaos_cancelled_tasks:
                    eligible.append((task, label))
            if not eligible:
                return
            if self._cancel_rng.next_bound(2) == 0:
                chosen_task, chosen_label = eligible[self._cancel_rng.next_bound(len(eligible))]
                self._chaos_cancelled_tasks.add(chosen_label)
                self._chaos_cancel_count += 1
                caller = self.get_managed_thread()
                tid_name = caller.name if caller is not None else "T0"
                eff_loc = loc or (caller.loc if caller is not None else "")
                coro_name = self._asyncio_coro_name(chosen_task)
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=tid_name,
                    kind="STEP",
                    op="asyncio.cancel_chaos",
                    loc=eff_loc,
                    res=chosen_label,
                    detail=f"coro={coro_name}",
                )
                target = chosen_task
        if target is not None:
            target.cancel("rewind cancel_chaos")

    def check_orphan_asyncio_tasks(self, loop: Any, loc: str = "") -> None:
        if not self.cancel_chaos or self._abort_requested:
            return
        self._check_orphan_asyncio_tasks_impl(loop, loc=loc)

    def _check_orphan_asyncio_tasks_impl(self, loop: Any, loc: str = "") -> None:
        import asyncio as _asyncio

        try:
            candidates = list(_asyncio.all_tasks(loop))
        except Exception:
            return
        with self._sched_lock:
            pending: list[tuple[tuple[int, str], str, Any]] = []
            for task in candidates:
                if task.done():
                    continue
                label = self._get_asyncio_task_label_locked(task)
                if label in self._reported_orphan_tasks:
                    continue
                try:
                    num = int(label.split(":", 1)[1])
                except (IndexError, ValueError):
                    num = 0
                pending.append(((num, label), label, task))
            pending.sort(key=lambda item: item[0])
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = loc or (caller.loc if caller is not None else "")
            for _, label, task in pending:
                self._reported_orphan_tasks.add(label)
                coro_name = self._asyncio_coro_name(task)
                self.event_writer.emit(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=tid_name,
                    kind="STEP",
                    op="diag.orphan_task",
                    loc=eff_loc,
                    res=label,
                    detail=f"coro={coro_name}",
                )

    def get_asyncio_task_sort_key(self, task: Any) -> tuple[int, str]:
        label = self.get_asyncio_task_label(task)
        try:
            num = int(label.split(":", 1)[1])
        except (IndexError, ValueError):
            num = 0
        return (num, label)

    @staticmethod
    def _cleanup_id_maps(raw_id: int, *maps: dict[int, Any]) -> None:
        for m in maps:
            m.pop(raw_id, None)

    @staticmethod
    def _is_asyncio_task_obj(obj: Any) -> bool:
        asyncio_mod = sys.modules.get("asyncio")
        task_cls = getattr(asyncio_mod, "Task", None) if asyncio_mod is not None else None
        if task_cls is not None and isinstance(obj, task_cls):
            return True
        return _orig.orig_asyncio_Task is not None and isinstance(obj, _orig.orig_asyncio_Task)

    @staticmethod
    def _is_asyncio_future_obj(obj: Any) -> bool:
        asyncio_mod = sys.modules.get("asyncio")
        fut_cls = getattr(asyncio_mod, "Future", None) if asyncio_mod is not None else None
        if fut_cls is not None and isinstance(obj, fut_cls):
            return True
        return _orig.orig_asyncio_Future is not None and isinstance(obj, _orig.orig_asyncio_Future)

    @staticmethod
    def _is_cf_future_obj(obj: Any) -> bool:
        if _orig.orig_cf_Future is not None and isinstance(obj, _orig.orig_cf_Future):
            return True
        cf_mod = sys.modules.get("concurrent.futures")
        cf_fut_cls = getattr(cf_mod, "Future", None) if cf_mod is not None else None
        return cf_fut_cls is not None and isinstance(obj, cf_fut_cls)

    def _get_or_alloc_asyncio_future_num_locked(self, fut: Any) -> int:
        if self._is_asyncio_task_obj(fut):
            return self._get_or_alloc_asyncio_task_num_locked(fut)
        raw_id = id(fut)
        num = self._asyncio_future_nums.get(raw_id)
        if num is None:
            self._next_asyncio_future_num += 1
            num = self._next_asyncio_future_num
            self._asyncio_future_nums[raw_id] = num
            self._next_asyncio_waitable_seq += 1
            self._asyncio_waitable_seqs[raw_id] = self._next_asyncio_waitable_seq
            try:
                _orig.orig_weakref_finalize(
                    fut,
                    self._cleanup_id_maps,
                    raw_id,
                    self._asyncio_future_nums,
                    self._asyncio_waitable_seqs,
                )
            except TypeError:
                pass
        elif raw_id not in self._asyncio_waitable_seqs:
            self._next_asyncio_waitable_seq += 1
            self._asyncio_waitable_seqs[raw_id] = self._next_asyncio_waitable_seq
        return num

    def register_asyncio_future(self, fut: Any) -> int:
        """Assign and return a deterministic creation sequence ID for an asyncio.Future."""
        if fut is None or self._should_bypass_sync():
            return 0
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return 0
            return self._get_or_alloc_asyncio_future_num_locked(fut)

    def register_asyncio_task(self, task: Any) -> int:
        """Assign and return a deterministic creation sequence ID for an asyncio.Task."""
        if task is None or self._should_bypass_sync():
            return 0
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return 0
            return self._get_or_alloc_asyncio_task_num_locked(task)

    def _get_asyncio_future_label_locked(self, fut: Any) -> str:
        if self._is_asyncio_task_obj(fut):
            return self._get_asyncio_task_label_locked(fut)
        return f"fut:{self._get_or_alloc_asyncio_future_num_locked(fut)}"

    def _get_or_alloc_cf_future_num_locked(self, fut: Any) -> int:
        raw_id = id(fut)
        num = self._cf_future_nums.get(raw_id)
        if num is None:
            num = self._next_thread_hash
            self._next_thread_hash += 1
            self._cf_future_nums[raw_id] = num
            try:
                _orig.orig_weakref_finalize(
                    fut,
                    self._cleanup_id_maps,
                    raw_id,
                    self._cf_future_nums,
                )
            except TypeError:
                pass
        return num

    def get_cf_future_id(self, fut: Any) -> int | None:
        """Return the per-session ID of a registered concurrent.futures.Future, if any."""
        with self._sched_lock:
            return self._cf_future_nums.get(id(fut))

    def register_cf_future(self, fut: Any) -> int:
        """Assign and return a deterministic creation ID for a concurrent.futures.Future."""
        with self._sched_lock:
            return self._get_or_alloc_cf_future_num_locked(fut)

    def register_cf_futures_ordered(self, futures: Sequence[Any]) -> None:
        """Assign stable per-session IDs in sequence order to unregistered concurrent.futures.Future objects."""
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            for fut in futures:
                if (
                    getattr(fut, "_rewind_cf_seq", None) is None
                    and getattr(fut, "_rewind_id", None) is None
                    and id(fut) not in self._cf_future_nums
                ):
                    self._get_or_alloc_cf_future_num_locked(fut)

    def _abort_non_replayable_collection_locked(
        self,
        *,
        op: str,
        res: str,
        detail: str,
        message: str,
        loc: str = "",
    ) -> None:
        self.replayable = False
        self.had_unmanaged = True
        self._in_turbo_prefix = False
        if not self._abort_requested:
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="UNMANAGED",
                op=op,
                loc=eff_loc,
                res=res,
                detail=detail,
            )
            self.result_status = "unmanaged_error"
            self.failure_info = FailureInfo(
                kind="unmanaged_error",
                message=message,
                step=self.current_step,
                thread=tid_name,
                location=self._parse_loc_info(eff_loc),
            )
            self._abort_requested = True
            self._active_tid = None
            for t in self._threads.values():
                t.cond.notify_all()
        raise RewindAbortError()

    def report_non_replayable_cf_futures(self, *, count: int, op: str, loc: str = "") -> None:
        """Reject an ambiguous unordered collection of multiple unregistered futures as non-replayable."""
        with self._sched_lock:
            self._abort_non_replayable_collection_locked(
                op=op,
                res="futures",
                detail=f"unregistered={count}",
                message=(
                    f"Non-replayable unordered collection of {count} unregistered "
                    f"concurrent.futures.Future objects in {op}"
                ),
                loc=loc,
            )

    def report_non_replayable_awaitables(self, *, count: int, op: str, loc: str = "") -> None:
        """Reject an ambiguous unordered collection of tying awaitables as non-replayable."""
        with self._sched_lock:
            self._abort_non_replayable_collection_locked(
                op=op,
                res="awaitables",
                detail=f"ambiguous={count}",
                message=(
                    f"Non-replayable ambiguous unordered collection of {count} "
                    f"indistinguishable awaitables in {op}"
                ),
                loc=loc,
            )

    def _has_other_os_threads_locked(self, *, include_baseline: bool = True) -> bool:
        cur_ident = _orig.orig_get_ident()
        for t in _orig.orig_enumerate():
            t_ident = t.ident
            if t_ident is None or not t.is_alive():
                continue
            if (
                t_ident == cur_ident
                or t_ident == self.watchdog_ident
                or t_ident in _INTERNAL_OS_IDENTS
                or getattr(t, "_is_rewind_internal", False)
            ):
                continue
            os_mt = self._os_to_managed.get(t_ident)
            if os_mt is not None and os_mt.state != "finished":
                continue
            if not include_baseline and t_ident in self._baseline_os_idents:
                continue
            return True
        return False

    def _has_active_baseline_executor_threads_locked(self) -> bool:
        """Return True if a live baseline OS executor thread can complete an outstanding Future."""
        cur_ident = _orig.orig_get_ident()
        cf_thread_mod = sys.modules.get("concurrent.futures.thread")
        threads_queues = (
            getattr(cf_thread_mod, "_threads_queues", None)
            if cf_thread_mod is not None
            else None
        )
        cf_proc_mod = sys.modules.get("concurrent.futures.process")
        proc_mgr_cls = (
            getattr(cf_proc_mod, "_ExecutorManagerThread", None)
            if cf_proc_mod is not None
            else None
        )
        for t in _orig.orig_enumerate():
            t_ident = t.ident
            if t_ident is None or not t.is_alive():
                continue
            if (
                t_ident == cur_ident
                or t_ident == self.watchdog_ident
                or t_ident in _INTERNAL_OS_IDENTS
                or getattr(t, "_is_rewind_internal", False)
            ):
                continue
            os_mt = self._os_to_managed.get(t_ident)
            if os_mt is not None and os_mt.state != "finished":
                continue
            if t_ident not in self._baseline_os_idents:
                continue
            if threads_queues is not None:
                try:
                    work_queue = threads_queues.get(t)
                except TypeError:
                    work_queue = None
                if work_queue is not None:
                    try:
                        if not work_queue.empty():
                            return True
                    except Exception:
                        return True
                    args = getattr(t, "_args", None)
                    ex = None
                    has_ex_ref = False
                    if isinstance(args, tuple) and args and callable(args[0]):
                        has_ex_ref = True
                        try:
                            ex = args[0]()
                        except Exception:
                            ex = None
                    if not has_ex_ref or ex is None:
                        return True
                    idle_sem = getattr(ex, "_idle_semaphore", None)
                    ex_threads = getattr(ex, "_threads", None)
                    idle_val = getattr(idle_sem, "_value", None)
                    if isinstance(idle_val, int) and ex_threads is not None:
                        if idle_val < len(ex_threads):
                            return True
                    elif not getattr(ex, "_shutdown", False):
                        return True
            if proc_mgr_cls is not None and isinstance(t, proc_mgr_cls):
                if getattr(t, "pending_work_items", None):
                    return True
        return False

    def has_sleeping_threads(self) -> bool:
        """Return True if any managed thread is currently sleeping in virtual time."""
        with self._sched_lock:
            return any(t.state == "sleeping" for t in self._threads.values())

    def has_timed_threads(self) -> bool:
        """Return True if another managed thread is sleeping or blocked with a finite virtual deadline."""
        with self._sched_lock:
            caller = self.get_managed_thread()
            caller_tid = caller.tid if caller is not None else self._active_tid
            return any(
                t.tid != caller_tid
                and (
                    (t.state == "sleeping" and t.wake_time_ns is not None)
                    or (t.state == "blocked" and t.deadline_ns is not None)
                )
                for t in self._threads.values()
            )

    def _wait_external_cf_future(
        self,
        fut: Any,
        done_ev: Any,
        real_endtime: float | None,
        *,
        loc: str = "",
    ) -> bool:
        def _is_ready() -> bool:
            return bool(done_ev.is_set() or (fut is not None and fut.done()))

        delay = 0.001
        self.enter_external_wait()
        try:
            while not _is_ready():
                if real_endtime is not None:
                    rem = real_endtime - _orig.orig_monotonic()
                    if rem <= 0:
                        return _is_ready()
                    slice_s = min(delay, rem, 0.02)
                else:
                    slice_s = min(delay, 0.02)
                self.touch_external_wait()
                if self._abort_requested:
                    raise RewindAbortError()
                if self._in_prefix:
                    if self.has_other_runnable_threads() and self.is_next_prefix_selector_yield():
                        self.selector_yield(loc=loc, step_ns=0)
                    elif (
                        not self.has_other_runnable_threads()
                        and self.has_timed_threads()
                        and self.is_next_prefix_clock_jump()
                    ):
                        self.selector_yield(loc=loc, step_ns=1_000_000)
                    else:
                        done_ev.wait(slice_s)
                elif self.has_other_runnable_threads():
                    self.selector_yield(loc=loc, step_ns=0)
                elif self.has_timed_threads():
                    self.selector_yield(loc=loc, step_ns=1_000_000)
                else:
                    done_ev.wait(slice_s)
                delay = min(delay * 2, 0.02)
            return True
        finally:
            self.exit_external_wait()

    def _wait_native_cf_ticket(
        self,
        fut_ids: Sequence[int],
        done_ev: Any,
        *,
        single_fut: Any = None,
        require_done_ev: bool = False,
        timeout: float | None = None,
        loc: str = "",
        real_endtime: float | None = None,
    ) -> bool:
        def _is_ready() -> bool:
            return bool(done_ev.is_set() or (single_fut is not None and single_fut.done()))

        if self._should_bypass_sync():
            if real_endtime is not None and math.isfinite(real_endtime):
                rem = max(0.0, real_endtime - _orig.orig_monotonic())
                eff_bypass = rem if timeout is None else min(float(timeout), rem)
                return (
                    bool(done_ev.wait(eff_bypass))
                    if single_fut is None
                    else bool(single_fut.done())
                )
            return bool(done_ev.wait(timeout)) if single_fut is None else bool(single_fut.done())
        if timeout is not None:
            if not isinstance(timeout, (int, float)):
                return bool(done_ev.wait(timeout))
            if math.isnan(timeout) or timeout <= 0:
                return _is_ready()
            eff_timeout: float | None = None if math.isinf(timeout) else float(timeout)
        else:
            eff_timeout = None
        if real_endtime is None:
            real_endtime = (
                _orig.orig_monotonic() + eff_timeout
                if (eff_timeout is not None and math.isfinite(eff_timeout))
                else None
            )
        elif not math.isfinite(real_endtime):
            real_endtime = None
        if _is_ready():
            return True
        if real_endtime is not None:
            rem_real = real_endtime - _orig.orig_monotonic()
            if rem_real <= 0:
                return _is_ready()
            if eff_timeout is None:
                eff_timeout = rem_real
        unique_fids = list(dict.fromkeys(fut_ids)) or [0]
        ticket: _NativeCfWaitTicket | None = None
        try:
            with self._sched_lock:
                caller = self._require_caller_locked()
                if _is_ready():
                    return True
                eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
                if (
                    eff_timeout is not None
                    and eff_timeout > 0
                    and self._should_timeout_chaos_locked(
                        caller, op="cf.wait", res="cf.future", loc=eff_loc
                    )
                ):
                    self._schedule_decision_locked(
                        caller=caller,
                        decision_kind=DECISION_YIELD,
                        op="chaos.timeout",
                        loc=eff_loc,
                        res="cf.future",
                    )
                    return _is_ready()
                use_external_only = (
                    (self.live_thread_count <= 1 and self._has_other_os_threads_locked(include_baseline=True))
                    or self._has_other_os_threads_locked(include_baseline=False)
                    or self._has_active_baseline_executor_threads_locked()
                )
                if not use_external_only:
                    deadline_ns = self._deadline_ns(eff_timeout)
                    ticket = _NativeCfWaitTicket(
                        tid=caller.tid,
                        fut_id=unique_fids[0],
                        done_ev=done_ev,
                        require_done_ev=require_done_ev,
                    )
                    for fid in unique_fids:
                        self._native_cf_waiters.setdefault(fid, []).append(ticket)
                    caller.state = "blocked"
                    caller.blocked_res = "cf.future"
                    caller.deadline_ns = deadline_ns
                    caller.timed_out = False
                    ticket.blocked = True
                    eff_loc = self._emit_event_locked(
                        step=self.current_step,
                        t=self.virtual_time_ns,
                        tid=caller.name,
                        kind="SYNC_BLOCK",
                        op="cf.wait",
                        loc=eff_loc,
                        res="cf.future",
                        detail="",
                    )
                    self._schedule_decision_locked(
                        caller=caller,
                        decision_kind=DECISION_YIELD,
                        op="cf.wait",
                        loc=eff_loc,
                        res="cf.future",
                    )
                    if ticket.fallback_external:
                        use_external_only = True
                    elif caller.timed_out:
                        caller.timed_out = False
                        return _is_ready()
                    else:
                        if (
                            (self.detect_races or self.detect_check_then_act)
                            and not self._in_turbo_prefix
                            and ticket.wakeup_vc
                        ):
                            self._merge_vc(caller.vc, ticket.wakeup_vc)
                        return _is_ready()
            if use_external_only:
                return self._wait_external_cf_future(
                    single_fut, done_ev, real_endtime, loc=loc
                )
            return _is_ready()
        finally:
            if ticket is not None:
                with self._sched_lock:
                    ticket.active = False
                    ticket.blocked = False
                    for fid in unique_fids:
                        waiters = self._native_cf_waiters.get(fid)
                        if waiters is not None:
                            kept = [t for t in waiters if t is not ticket and t.active]
                            if kept:
                                self._native_cf_waiters[fid] = kept
                            else:
                                self._native_cf_waiters.pop(fid, None)

    def wait_native_cf_future(
        self,
        fut: Any,
        timeout: float | None = None,
        loc: str = "",
        real_endtime: float | None = None,
    ) -> bool:
        """Wait cooperatively on a concurrent.futures.Future backed by native threading.Condition."""
        if self._should_bypass_sync():
            return bool(fut.done())
        if timeout is not None and timeout <= 0:
            return bool(fut.done())
        done_ev = _orig.orig_Event()

        def _on_done(_f: Any) -> None:
            done_ev.set()
            s = get_active_scheduler()
            if s is self and not self._should_bypass_sync() and self.get_managed_thread() is not None:
                self.notify_native_cf_future(fut)

        on_done_cb = _InternalCfWaiterCallback(_on_done)
        add_cb = getattr(fut, "add_done_callback", None)
        if callable(add_cb):
            add_cb(on_done_cb)
        cond = getattr(fut, "_condition", None)
        try:
            return self._wait_native_cf_ticket(
                (id(fut),),
                done_ev,
                single_fut=fut,
                require_done_ev=False,
                timeout=timeout,
                loc=loc,
                real_endtime=real_endtime,
            )
        finally:
            if callable(add_cb) and cond is not None:
                try:
                    with cond:
                        cbs = getattr(fut, "_done_callbacks", None)
                        if isinstance(cbs, list):
                            try:
                                cbs.remove(on_done_cb)
                            except ValueError:
                                pass
                except Exception:
                    pass

    def wait_native_cf_futures(
        self,
        futures: Sequence[Any],
        done_ev: Any,
        timeout: float | None = None,
        loc: str = "",
        real_endtime: float | None = None,
    ) -> bool:
        """Wait cooperatively for a bulk waiter Event tied to native-condition Futures."""
        return self._wait_native_cf_ticket(
            [id(f) for f in futures],
            done_ev,
            single_fut=None,
            require_done_ev=True,
            timeout=timeout,
            loc=loc,
            real_endtime=real_endtime,
        )

    def _poll_native_cf_waiters_locked(
        self, runnable: list[ManagedThread]
    ) -> list[ManagedThread]:
        if not self._native_cf_waiters:
            return runnable
        allow_external_fallback = not runnable and (
            (
                self.live_thread_count <= 1
                and self._has_other_os_threads_locked(include_baseline=True)
            )
            or self._has_other_os_threads_locked(include_baseline=False)
            or self._has_active_baseline_executor_threads_locked()
        )
        woken_cf = False
        for fid, tickets in list(self._native_cf_waiters.items()):
            kept_tickets: list[_NativeCfWaitTicket] = []
            for ticket in tickets:
                if not ticket.active:
                    continue
                w = self._threads.get(ticket.tid)
                if w is None or w.state == "finished":
                    ticket.active = False
                    continue
                if (
                    ticket.blocked
                    and w.state == "blocked"
                    and w.blocked_res == "cf.future"
                    and (ticket.done_ev.is_set() or allow_external_fallback)
                ):
                    ticket.active = False
                    if ticket.done_ev.is_set():
                        ticket.notified = True
                    else:
                        ticket.fallback_external = True
                    w.state = "runnable"
                    w.blocked_res = ""
                    w.deadline_ns = None
                    woken_cf = True
                else:
                    kept_tickets.append(ticket)
            if kept_tickets:
                self._native_cf_waiters[fid] = kept_tickets
            else:
                self._native_cf_waiters.pop(fid, None)
        if woken_cf:
            return [t for t in self._threads_ordered if t.state == "runnable"]
        return runnable

    def notify_native_cf_future(self, fut: Any, loc: str = "") -> None:
        """Wake managed threads waiting cooperatively on a native-condition Future."""
        if self._should_bypass_sync():
            return
        did_yield = False
        fut_id = id(fut)
        with self._sched_lock:
            waiters = self._native_cf_waiters.get(fut_id)
            if not waiters:
                return
            caller = self.get_managed_thread()
            if caller is None or caller.state == "finished" or self._abort_requested or self._finished:
                return
            woke: list[str] = []
            woken_tids: list[int] = []
            snap_vc: list[int] | None = None
            track_vc = (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix
            if track_vc:
                snap_vc = list(caller.vc)
                self._vc_inc(caller.vc, caller.tid)
            remaining: list[_NativeCfWaitTicket] = []
            for ticket in waiters:
                if not ticket.active:
                    continue
                w = self._threads.get(ticket.tid)
                if w is None or w.state == "finished":
                    ticket.active = False
                    continue
                if ticket.blocked and w.state == "blocked" and w.blocked_res == "cf.future":
                    if ticket.require_done_ev and not ticket.done_ev.is_set():
                        remaining.append(ticket)
                        continue
                    ticket.active = False
                    ticket.notified = True
                    if snap_vc is not None:
                        ticket.wakeup_vc = list(snap_vc)
                    w.state = "runnable"
                    w.blocked_res = ""
                    w.deadline_ns = None
                    woke.append(w.name)
                    woken_tids.append(ticket.tid)
                else:
                    remaining.append(ticket)
            if remaining:
                self._native_cf_waiters[fut_id] = remaining
            else:
                self._native_cf_waiters.pop(fut_id, None)
            if woke:
                eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
                eff_loc = self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SYNC_RELEASE",
                    op="cf.notify",
                    loc=eff_loc,
                    res="cf.future",
                    detail=f"woke={','.join(woke)}",
                )
                self._record_wakeup_locked(woken_tids)
                did_yield = True
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_UNBLOCK,
                    op="cf.notify",
                    loc=eff_loc,
                    res="cf.future",
                )
        if did_yield:
            self.maybe_run_gc_chaos(loc=loc)

    def _get_cf_future_label_locked(self, fut: Any) -> str:
        return f"cfut:{self._get_or_alloc_cf_future_num_locked(fut)}"

    def get_cf_future_label(self, fut: Any) -> str:
        """Return a stable per-session resource label for a concurrent.futures.Future."""
        with self._sched_lock:
            return self._get_cf_future_label_locked(fut)

    def peek_asyncio_waitable_seq(self, obj: Any) -> int | None:
        """Return existing creation sequence for a registered Task/Future without side effects."""
        if obj is None:
            return None
        raw_id = id(obj)
        with self._sched_lock:
            seq = self._asyncio_waitable_seqs.get(raw_id)
            if seq is not None:
                return seq
            return self._asyncio_task_nums.get(raw_id)

    def sort_asyncio_tasks(
        self,
        tasks: Iterable[Any],
        *,
        unordered: bool | None = None,
        op: str = "asyncio.wait",
        loc: str = "",
    ) -> list[Any]:
        if unordered is None:
            is_unordered = isinstance(tasks, _orig.orig_set_iterator_types) or (
                isinstance(tasks, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset))
                and not getattr(tasks, "_rewind_deterministic_set", False)
            )
        else:
            is_unordered = bool(unordered)
        if (
            isinstance(tasks, _orig.orig_builtins_set)
            and not getattr(tasks, "_rewind_deterministic_set", False)
        ):
            raw_tasks = _orig.orig_builtins_list(_orig.orig_builtins_set.__iter__(tasks))
        elif (
            isinstance(tasks, _orig.orig_builtins_frozenset)
            and not getattr(tasks, "_rewind_deterministic_set", False)
        ):
            raw_tasks = _orig.orig_builtins_list(_orig.orig_builtins_frozenset.__iter__(tasks))
        else:
            raw_tasks = _orig.orig_builtins_list(tasks)

        def _unreg_key(item: Any) -> tuple[Any, ...]:
            if self._is_asyncio_task_obj(item):
                t_name = str(item.get_name()) if callable(getattr(item, "get_name", None)) else ""
                return (1, t_name, self._asyncio_coro_name(item))
            cls = type(item)
            return (0, f"{cls.__module__}.{cls.__qualname__}", "")

        with self._sched_lock:
            registered: list[tuple[int, Any]] = []
            unregistered: list[Any] = []
            for item in raw_tasks:
                seq = self._asyncio_waitable_seqs.get(id(item))
                if seq is None:
                    seq = self._asyncio_task_nums.get(id(item))
                if seq is not None:
                    registered.append((seq, item))
                else:
                    unregistered.append(item)
            registered.sort(key=lambda entry: entry[0])
            if unregistered:
                unreg_keyed = [(_unreg_key(item), item) for item in unregistered]
                unreg_keyed.sort(key=lambda entry: entry[0])
                if is_unordered and len(unreg_keyed) >= 2:
                    tied_items = 0
                    idx = 0
                    n_unreg = len(unreg_keyed)
                    while idx < n_unreg:
                        j = idx + 1
                        k_val = unreg_keyed[idx][0]
                        while j < n_unreg and unreg_keyed[j][0] == k_val:
                            j += 1
                        distinct_in_group: list[Any] = []
                        for _, item in unreg_keyed[idx:j]:
                            if not any(item is seen for seen in distinct_in_group):
                                distinct_in_group.append(item)
                        if len(distinct_in_group) >= 2:
                            tied_items += len(distinct_in_group)
                        idx = j
                    if tied_items >= 2:
                        self._abort_non_replayable_collection_locked(
                            op=op,
                            res="awaitables",
                            detail=f"ambiguous={tied_items}",
                            message=(
                                f"Non-replayable ambiguous unordered collection of {tied_items} "
                                f"indistinguishable awaitables in {op}"
                            ),
                            loc=loc,
                        )
                for _, item in unreg_keyed:
                    if self._is_asyncio_future_obj(item) and not self._is_asyncio_task_obj(item):
                        self._get_or_alloc_asyncio_future_num_locked(item)
                    else:
                        self._get_or_alloc_asyncio_task_num_locked(item)
                    seq = self._asyncio_waitable_seqs.get(id(item))
                    if seq is None:
                        seq = self._asyncio_task_nums[id(item)]
                    registered.append((seq, item))
            return [item for _, item in registered]

    def _get_asyncio_sync_res_id_locked(self, obj: Any, prefix: str) -> str:
        if obj is None:
            return prefix
        key = id(obj)
        res_id = self._asyncio_sync_res_ids.get(key)
        if res_id is None:
            res_id = self._alloc_res_id(prefix)
            self._asyncio_sync_res_ids[key] = res_id
            try:
                weakref.finalize(obj, self._asyncio_sync_res_ids.pop, key, None)
            except TypeError:
                pass
        return res_id

    def get_asyncio_sync_label(self, obj: Any, prefix: str) -> str:
        """Stable resource label for an asyncio primitive or a bare waiter future."""
        with self._sched_lock:
            return self._get_asyncio_sync_res_id_locked(obj, prefix)

    def pick_asyncio_waiter_index(
        self,
        count: int,
        *,
        op: str,
        res_obj: Any = None,
        prefix: str = "asyncio",
        loc: str = "",
    ) -> int:
        if count <= 1 or self._should_bypass_sync():
            return 0
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return 0
            res_id = self._get_asyncio_sync_res_id_locked(res_obj, prefix)
            idx = self._async_sync_rng.next_bound(count)
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op=op,
                loc=eff_loc,
                res=res_id,
                detail=f"idx={idx}/{count}",
            )
            return idx

    def permute_asyncio_waiters(
        self,
        items: list[Any],
        *,
        op: str,
        res_obj: Any = None,
        prefix: str = "asyncio",
        loc: str = "",
        labels: list[str] | None = None,
    ) -> list[Any]:
        if len(items) <= 1 or self._should_bypass_sync():
            return list(items)
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return list(items)
            res_id = self._get_asyncio_sync_res_id_locked(res_obj, prefix)
            out = list(items)
            out_labels = list(labels) if labels is not None else None
            for i in range(len(out) - 1, 0, -1):
                j = self._async_sync_rng.next_bound(i + 1)
                if i != j:
                    out[i], out[j] = out[j], out[i]
                    if out_labels is not None:
                        out_labels[i], out_labels[j] = out_labels[j], out_labels[i]
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            detail = f"order={','.join(out_labels)}" if out_labels is not None else f"count={len(out)}"
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op=op,
                loc=eff_loc,
                res=res_id,
                detail=detail,
            )
            return out

    def emit_asyncio_sync_event(
        self,
        *,
        op: str,
        res_obj: Any = None,
        prefix: str = "asyncio",
        loc: str = "",
        detail: str = "",
    ) -> None:
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            res_id = self._get_asyncio_sync_res_id_locked(res_obj, prefix)
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op=op,
                loc=eff_loc,
                res=res_id,
                detail=detail,
            )

    def should_spurious_wakeup_asyncio(self, cond_obj: Any, loc: str = "") -> bool:
        if not self.spurious_wakeups or self._should_bypass_sync():
            return False
        with self._sched_lock:
            res_id = self._get_asyncio_sync_res_id_locked(cond_obj, "acond")
            caller = self.get_managed_thread()
            tid = caller.tid if caller is not None else 0
            if self._should_spurious_wakeup_locked(tid, res_id):
                tid_name = caller.name if caller is not None else "T0"
                eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=tid_name,
                    kind="STEP",
                    op="chaos.spurious_wakeup",
                    loc=eff_loc,
                    res=res_id,
                    detail="asyncio.Condition.wait",
                )
                return True
            return False

    def emit_futures_event(self, *, op: str, res_id: str, detail: str = "", loc: str = "") -> None:
        """Trace a concurrent.futures operation whose order is left to the stdlib (no RNG draw)."""
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op=op,
                loc=eff_loc,
                res=res_id,
                detail=detail,
            )

    def permute_futures(
        self,
        items: list[Any],
        *,
        op: str,
        res_id: str = "",
        loc: str = "",
        label_fn: Callable[[Any], str] | None = None,
    ) -> list[Any]:
        if len(items) <= 1 or self._should_bypass_sync():
            return list(items)
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return list(items)
            out = list(items)
            for i in range(len(out) - 1, 0, -1):
                j = self._futures_rng.next_bound(i + 1)
                if i != j:
                    out[i], out[j] = out[j], out[i]
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            detail = (
                f"order={','.join(label_fn(x) for x in out)}"
                if label_fn is not None
                else f"count={len(out)}"
            )
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op=op,
                loc=eff_loc,
                res=res_id or f"count={len(out)}",
                detail=detail,
            )
            return out

    def emit_futures_wait_event(
        self,
        *,
        done_count: int,
        total_count: int,
        loc: str = "",
    ) -> None:
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc if caller is not None else "")
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op="futures.wait",
                loc=eff_loc,
                res=f"done={done_count}/{total_count}",
                detail="",
            )

    def record_context_leak(self, *, res: str, detail: str, loc: str = "") -> None:
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            caller = self.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = loc or (caller.loc if caller is not None else "")
            self.event_writer.emit(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op="diag.context_leak",
                loc=eff_loc,
                res=res,
                detail=detail,
            )
            self._context_leaks.append((res, eff_loc, detail))

    def check_worker_context_before(
        self,
        *,
        worker_ident: int,
        ctx_before: dict[Any, Any],
        tls_before: dict[int, tuple[Any, str, dict[str, Any]]],
        loc: str = "",
    ) -> None:
        del ctx_before, tls_before
        if not self.check_resource_leaks or self._should_bypass_sync():
            return
        with self._sched_lock:
            dirty = self._dirty_worker_contexts.pop(worker_ident, None)
            if dirty is not None and not self._abort_requested and not self._finished:
                prev_diff, prev_loc = dirty
                caller = self.get_managed_thread()
                caller_name = caller.name if caller is not None else "T0"
                caller_loc = caller.loc if caller is not None else ""
                eff_loc = prev_loc or loc or caller_loc
                detail = f"worker={caller_name} {prev_diff}"
                self.event_writer.emit(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller_name,
                    kind="STEP",
                    op="diag.context_leak",
                    loc=eff_loc,
                    res="threadpool",
                    detail=detail,
                )
                self._context_leaks.append(("threadpool", eff_loc, detail))

    def record_worker_context_after(
        self,
        *,
        worker_ident: int,
        ctx_before: dict[Any, Any],
        ctx_after: dict[Any, Any],
        tls_before: dict[int, tuple[Any, str, dict[str, Any]]],
        tls_after: dict[int, tuple[Any, str, dict[str, Any]]],
        loc: str = "",
    ) -> None:
        if not self.check_resource_leaks or self._abort_requested or self._finished:
            return
        diffs = _diff_context_dicts(ctx_before, ctx_after) + _diff_tls_snapshots(
            tls_before, tls_after
        )
        if diffs:
            with self._sched_lock:
                self._dirty_worker_contexts[worker_ident] = (",".join(diffs), loc)

    def on_asyncio_task_created(
        self,
        task: Any,
        explicit_context: Any = None,
        loc: str = "",
    ) -> None:
        label = self.get_asyncio_task_label(task)
        with self._sched_lock:
            task_num = self._get_or_alloc_asyncio_task_num_locked(task)
            if self.detect_races or self.detect_check_then_act:
                caller = self.get_managed_thread()
                if caller is not None:
                    creator_task_num = self._current_asyncio_task_num_locked()
                    creator_actor = (caller.tid, creator_task_num)
                    creator_vc = self._get_actor_vc_locked(caller, creator_task_num)
                    child_actor = (caller.tid, task_num)
                    child_vc = dict(creator_vc)
                    for tid_idx, val in enumerate(caller.vc):
                        if val > 0:
                            k = (tid_idx, 0)
                            if val > child_vc.get(k, 0):
                                child_vc[k] = val
                    child_vc[child_actor] = child_vc.get(child_actor, 0) + 1
                    creator_vc[creator_actor] = creator_vc.get(creator_actor, 0) + 1
                    if creator_task_num == 0:
                        self._vc_inc(caller.vc, caller.tid)
                    existing_child_vc = self._actor_vcs.get(child_actor)
                    if existing_child_vc is not None:
                        self._merge_actor_vc(existing_child_vc, child_vc)
                    else:
                        self._actor_vcs[child_actor] = child_vc
        if not self.check_resource_leaks:
            return
        ctx = task.get_context() if hasattr(task, "get_context") else explicit_context
        if ctx is None:
            return
        try:
            ctx_ref = weakref.ref(ctx)
        except TypeError:
            return
        with self._sched_lock:
            self._asyncio_task_contexts[id(task)] = (ctx_ref, label, loc)
        task.add_done_callback(self.on_asyncio_task_done)

    def on_asyncio_task_step_begin(self, task: Any, loc: str = "") -> None:
        if not self.check_resource_leaks or self._should_bypass_sync():
            return
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return
            entry = self._asyncio_task_contexts.get(id(task))
            if entry is None:
                return
            ctx_ref, label, create_loc = entry
            ctx = ctx_ref()
            if ctx is None:
                return
            ctx_id = id(ctx)
            dirty = self._dirty_asyncio_contexts.get(ctx_id)
            if dirty is not None:
                prev_ctx_ref, prev_label, prev_diff, prev_loc = dirty
                if prev_ctx_ref() is not ctx:
                    self._dirty_asyncio_contexts.pop(ctx_id, None)
                elif prev_label != label:
                    self._dirty_asyncio_contexts.pop(ctx_id, None)
                    caller = self.get_managed_thread()
                    tid_name = caller.name if caller is not None else "T0"
                    eff_loc = (
                        prev_loc or loc or create_loc or (caller.loc if caller is not None else "")
                    )
                    detail = f"prev_task={prev_label} next_task={label} {prev_diff}"
                    self.event_writer.emit(
                        step=self.current_step,
                        t=self.virtual_time_ns,
                        tid=tid_name,
                        kind="STEP",
                        op="diag.context_leak",
                        loc=eff_loc,
                        res="asyncio",
                        detail=detail,
                    )
                    self._context_leaks.append(("asyncio", eff_loc, detail))
            if id(task) not in self._asyncio_task_entry_ctx:
                self._asyncio_task_entry_ctx[id(task)] = {var: val for var, val in ctx.items()}

    def on_asyncio_task_done(self, task: Any) -> None:
        with self._sched_lock:
            entry = self._asyncio_task_contexts.pop(id(task), None)
            entry_snap = self._asyncio_task_entry_ctx.pop(id(task), None)
            if (
                entry is None
                or entry_snap is None
                or not self.check_resource_leaks
                or self._abort_requested
                or self._finished
            ):
                return
            ctx_ref, label, create_loc = entry
            ctx = ctx_ref()
            if ctx is None:
                return
            after_snap = {var: val for var, val in ctx.items()}
            diffs = _diff_context_dicts(entry_snap, after_snap)
            if diffs:
                self._dirty_asyncio_contexts[id(ctx)] = (
                    weakref.ref(ctx),
                    label,
                    ",".join(diffs),
                    create_loc,
                )

    # ------------------------------------------------------------------
    # Passive Data-Race Detector & Happens-Before Tracking
    # ------------------------------------------------------------------

    @staticmethod
    def _vc_get(vc: list[int], tid: int) -> int:
        return vc[tid] if 0 <= tid < len(vc) else 0

    @staticmethod
    def _vc_ensure(vc: list[int], tid: int) -> None:
        if tid >= len(vc):
            vc.extend([0] * (tid + 1 - len(vc)))

    @staticmethod
    def _vc_inc(vc: list[int], tid: int) -> int:
        if tid >= len(vc):
            vc.extend([0] * (tid + 1 - len(vc)))
        val = vc[tid] + 1
        vc[tid] = val
        return val

    @staticmethod
    def _merge_vc(dst: list[int], src: list[int]) -> None:
        src_len = len(src)
        if src_len > len(dst):
            dst.extend([0] * (src_len - len(dst)))
        for i in range(src_len):
            sv = src[i]
            if sv > dst[i]:
                dst[i] = sv

    def reserve_eager_asyncio_task_num(self) -> tuple[int, int]:
        """Allocate a deterministic Task-<n> identity before custom eager task execution starts."""
        with self._sched_lock:
            self._next_asyncio_task_num += 1
            num = self._next_asyncio_task_num
            self._next_asyncio_waitable_seq += 1
            wait_seq = self._next_asyncio_waitable_seq
            self._reserved_eager_task_nums[f"Task-{num}"] = (num, wait_seq)
            return num, wait_seq

    def bind_reserved_asyncio_task_num(self, task: Any, task_num: int, wait_seq: int) -> None:
        """Bind a pre-reserved eager Task-<n> identity to the constructed Task object."""
        if task is None:
            self.cancel_reserved_asyncio_task_num(task_num)
            return
        with self._sched_lock:
            self._reserved_eager_task_nums.pop(f"Task-{task_num}", None)
            raw_id = id(task)
            if raw_id in self._asyncio_task_nums:
                return
            self._asyncio_task_nums[raw_id] = task_num
            if raw_id not in self._asyncio_waitable_seqs:
                self._asyncio_waitable_seqs[raw_id] = wait_seq
            try:
                _orig.orig_weakref_finalize(
                    task,
                    self._cleanup_id_maps,
                    raw_id,
                    self._asyncio_task_nums,
                    self._asyncio_waitable_seqs,
                )
            except TypeError:
                pass

    def cancel_reserved_asyncio_task_num(self, task_num: int) -> None:
        """Release an unused reserved eager Task-<n> identity on constructor error."""
        with self._sched_lock:
            self._reserved_eager_task_nums.pop(f"Task-{task_num}", None)

    def _get_or_alloc_asyncio_task_num_locked(self, task: Any) -> int:
        raw_id = id(task)
        num = self._asyncio_task_nums.get(raw_id)
        if num is None:
            reserved: tuple[int, int] | None = None
            if self._reserved_eager_task_nums:
                get_name = getattr(task, "get_name", None)
                if callable(get_name):
                    try:
                        cur_name = get_name()
                    except Exception:
                        cur_name = None
                    if isinstance(cur_name, str):
                        reserved = self._reserved_eager_task_nums.pop(cur_name, None)
            if reserved is not None:
                num, wait_seq = reserved
                self._asyncio_task_nums[raw_id] = num
                self._asyncio_waitable_seqs[raw_id] = wait_seq
            else:
                self._next_asyncio_task_num += 1
                num = self._next_asyncio_task_num
                self._asyncio_task_nums[raw_id] = num
                self._next_asyncio_waitable_seq += 1
                self._asyncio_waitable_seqs[raw_id] = self._next_asyncio_waitable_seq
            try:
                _orig.orig_weakref_finalize(
                    task,
                    self._cleanup_id_maps,
                    raw_id,
                    self._asyncio_task_nums,
                    self._asyncio_waitable_seqs,
                )
            except TypeError:
                pass
        elif raw_id not in self._asyncio_waitable_seqs:
            self._next_asyncio_waitable_seq += 1
            self._asyncio_waitable_seqs[raw_id] = self._next_asyncio_waitable_seq
        return num

    def _current_asyncio_task_num_locked(self) -> int:
        events = sys.modules.get("asyncio.events")
        tasks_mod = sys.modules.get("asyncio.tasks")
        if events is None or tasks_mod is None:
            return 0
        get_running = getattr(events, "_get_running_loop", None)
        current_tasks = getattr(tasks_mod, "_current_tasks", None)
        if get_running is None or current_tasks is None:
            return 0
        try:
            loop = get_running()
        except Exception:
            return 0
        if loop is None:
            return 0
        task = current_tasks.get(loop)
        if task is None:
            return 0
        return self._get_or_alloc_asyncio_task_num_locked(task)

    def _get_actor_vc_locked(self, caller: ManagedThread, task_num: int) -> dict[tuple[int, int], int]:
        actor_key = (caller.tid, task_num)
        actor_vc = self._actor_vcs.get(actor_key)
        if actor_vc is None:
            actor_vc = {actor_key: 1}
            if task_num > 0:
                pending = self._pending_task_creator_vcs.get(_orig.orig_get_ident())
                if pending:
                    t_vc, a_vc = pending[-1]
                    if t_vc:
                        self._merge_vc(caller.vc, t_vc)
                        for tid_idx, val in enumerate(t_vc):
                            if val > 0:
                                k = (tid_idx, 0)
                                if val > actor_vc.get(k, 0):
                                    actor_vc[k] = val
                    if a_vc:
                        self._merge_actor_vc(actor_vc, a_vc)
                else:
                    for tid_idx, val in enumerate(caller.vc):
                        if val > 0:
                            actor_vc[(tid_idx, 0)] = val
            else:
                for tid_idx, val in enumerate(caller.vc):
                    if val > 0:
                        actor_vc[(tid_idx, 0)] = val
            self._actor_vcs[actor_key] = actor_vc
        return actor_vc

    @staticmethod
    def _merge_actor_vc(
        dst: dict[tuple[int, int], int],
        src: dict[tuple[int, int], int],
    ) -> None:
        for key, val in src.items():
            if val > dst.get(key, 0):
                dst[key] = val

    def _cleanup_asyncio_hb_res_id(self, key: int, res_id: str) -> None:
        if self._asyncio_hb_res_ids.get(key) == res_id:
            self._asyncio_hb_res_ids.pop(key, None)
        self._asyncio_sync_vcs.pop(res_id, None)
        self._asyncio_lock_owner.pop(res_id, None)

    def _get_asyncio_hb_res_id_locked(self, obj: Any, prefix: str) -> str:
        if obj is None:
            return f"ahb_{prefix}:none"
        key = id(obj)
        res_id = self._asyncio_hb_res_ids.get(key)
        if res_id is None:
            self._next_asyncio_hb_id += 1
            res_id = f"ahb_{prefix}:{self._next_asyncio_hb_id}"
            self._asyncio_hb_res_ids[key] = res_id
            try:
                _orig.orig_weakref_finalize(obj, self._cleanup_asyncio_hb_res_id, key, res_id)
            except TypeError:
                pass
        return res_id

    def _sync_caller_vc_into_actor_locked(
        self,
        caller: ManagedThread,
        actor_key: tuple[int, int],
        actor_vc: dict[tuple[int, int], int],
    ) -> None:
        for tid_idx, val in enumerate(caller.vc):
            if val > 0:
                k = (tid_idx, 0)
                if val > actor_vc.get(k, 0):
                    actor_vc[k] = val
        min_clk = (self._vc_get(caller.vc, caller.tid) or 1) if actor_key[1] == 0 else 1
        if actor_vc.get(actor_key, 0) < min_clk:
            actor_vc[actor_key] = min_clk

    def _snapshot_current_actor_vc_locked(
        self, caller: ManagedThread
    ) -> tuple[list[int], dict[tuple[int, int], int]]:
        task_num = self._current_asyncio_task_num_locked()
        actor_key = (caller.tid, task_num)
        actor_vc = self._get_actor_vc_locked(caller, task_num)
        self._sync_caller_vc_into_actor_locked(caller, actor_key, actor_vc)
        snap = (list(caller.vc), dict(actor_vc))
        actor_vc[actor_key] = actor_vc.get(actor_key, 0) + 1
        self._vc_inc(caller.vc, caller.tid)
        return snap

    def _merge_actor_vc_snapshot_locked(
        self,
        caller: ManagedThread,
        snap: (
            tuple[list[int], dict[tuple[int, int], int]]
            | tuple[int, list[int], dict[tuple[int, int], int]]
            | None
        ),
        *,
        task_num_override: int | None = None,
    ) -> None:
        if not snap:
            return
        if len(snap) == 3:
            snap_gen, t_vc, a_vc = snap
            if snap_gen != self._session_gen:
                return
        else:
            t_vc, a_vc = snap
        if t_vc:
            self._merge_vc(caller.vc, t_vc)
        task_num = (
            self._current_asyncio_task_num_locked()
            if task_num_override is None
            else task_num_override
        )
        actor_key = (caller.tid, task_num)
        actor_vc = self._get_actor_vc_locked(caller, task_num)
        self._sync_caller_vc_into_actor_locked(caller, actor_key, actor_vc)
        if a_vc:
            self._merge_actor_vc(actor_vc, a_vc)
            for (tid_idx, tnum), val in a_vc.items():
                if tnum == 0 and val > 0:
                    self._vc_ensure(caller.vc, tid_idx)
                    if val > caller.vc[tid_idx]:
                        caller.vc[tid_idx] = val

    def hb_snapshot_put(
        self,
    ) -> tuple[int, list[int], dict[tuple[int, int], int]] | None:
        if (
            (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return None
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return None
            caller = self.get_managed_thread()
            if caller is None:
                return None
            t_vc, a_vc = self._snapshot_current_actor_vc_locked(caller)
            return (self._session_gen, t_vc, a_vc)

    def hb_merge_get(self, snap: Any) -> None:
        if (
            snap is None
            or (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            if isinstance(snap, list):
                self._merge_actor_vc_snapshot_locked(caller, (snap, {}))
            else:
                self._merge_actor_vc_snapshot_locked(caller, snap)

    def record_asyncio_future_done_vc(self, fut: Any, snap: Any = None) -> None:
        if (
            fut is None
            or (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            if snap is None:
                caller = self.get_managed_thread()
                if caller is None:
                    return
                t_vc, a_vc = self._snapshot_current_actor_vc_locked(caller)
                snap = (self._session_gen, t_vc, a_vc)
            fut_id = id(fut)
            self._asyncio_future_done_vcs[fut_id] = snap
            try:
                _orig.orig_weakref_finalize(
                    fut, self._asyncio_future_done_vcs.pop, fut_id, None
                )
            except TypeError:
                pass

    def on_asyncio_task_completed(self, task: Any) -> None:
        if (
            task is None
            or (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            task_num = self._get_or_alloc_asyncio_task_num_locked(task)
            actor_key = (caller.tid, task_num)
            actor_vc = self._get_actor_vc_locked(caller, task_num)
            self._sync_caller_vc_into_actor_locked(caller, actor_key, actor_vc)
            snap = (list(caller.vc), dict(actor_vc))
            actor_vc[actor_key] = actor_vc.get(actor_key, 0) + 1
            task_id = id(task)
            self._asyncio_future_done_vcs[task_id] = snap
            try:
                _orig.orig_weakref_finalize(
                    task, self._asyncio_future_done_vcs.pop, task_id, None
                )
            except TypeError:
                pass

    def _merge_future_vc_tree_locked(
        self,
        caller: ManagedThread,
        fut: Any,
        *,
        task_num_override: int | None = None,
        seen: set[int] | None = None,
    ) -> None:
        if fut is None:
            return
        if seen is None:
            seen = set()
        fut_id = id(fut)
        if fut_id in seen:
            return
        seen.add(fut_id)
        snap = self._asyncio_future_done_vcs.get(fut_id)
        if snap is None:
            snap = getattr(fut, "_rewind_done_vc", None)
        if snap is not None:
            self._merge_actor_vc_snapshot_locked(
                caller, snap, task_num_override=task_num_override
            )
        children = getattr(fut, "_children", None)
        if children is not None:
            try:
                it = iter(children)
            except TypeError:
                it = None
            if it is not None:
                for child in it:
                    self._merge_future_vc_tree_locked(
                        caller,
                        child,
                        task_num_override=task_num_override,
                        seen=seen,
                    )

    def on_asyncio_task_wakeup_from_future(self, task: Any, fut: Any) -> None:
        if (
            task is None
            or fut is None
            or (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            task_num = self._get_or_alloc_asyncio_task_num_locked(task)
            self._merge_future_vc_tree_locked(caller, fut, task_num_override=task_num)

    def push_pending_task_creator_vc(self) -> bool:
        """Snapshot creator VC onto per-OS-thread stack for eager_task_factory task startup."""
        if (
            (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return False
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return False
            caller = self.get_managed_thread()
            if caller is None:
                return False
            snap = self._snapshot_current_actor_vc_locked(caller)
            self._pending_task_creator_vcs.setdefault(_orig.orig_get_ident(), []).append(snap)
            return True

    def pop_pending_task_creator_vc(self, pushed: bool = True) -> None:
        """Pop the creator VC snapshot pushed around create_task / eager_task_factory."""
        if not pushed:
            return
        with self._sched_lock:
            ident = _orig.orig_get_ident()
            stack = self._pending_task_creator_vcs.get(ident)
            if stack:
                stack.pop()
                if not stack:
                    self._pending_task_creator_vcs.pop(ident, None)

    def on_asyncio_cond_notify(self, cond_obj: Any, woken_futs: Sequence[Any]) -> None:
        """Issue per-waiter VC tickets for futures woken by asyncio.Condition.notify()."""
        if (
            cond_obj is None
            or not woken_futs
            or (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        import asyncio as _asyncio

        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            snap = self._snapshot_current_actor_vc_locked(caller)
            cond_id = id(cond_obj)
            for fut in woken_futs:
                owner_task: Any = None
                callbacks = getattr(fut, "_callbacks", ()) or ()
                for entry in callbacks:
                    cb = entry[0] if isinstance(entry, tuple) and entry else entry
                    owner = getattr(cb, "__self__", None)
                    if owner is not None and (
                        isinstance(owner, _asyncio.Task) or hasattr(owner, "get_coro")
                    ):
                        owner_task = owner
                        break
                if owner_task is not None:
                    self._asyncio_cond_waiter_tickets[(cond_id, id(owner_task))] = snap
                else:
                    self._asyncio_cond_fallback_tickets.setdefault(cond_id, deque()).append(snap)

    def on_asyncio_cond_wait_done(self, cond_obj: Any) -> None:
        """Merge the per-waiter VC ticket issued by the notifier that woke this waiter."""
        if (
            cond_obj is None
            or (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        import asyncio as _asyncio

        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            try:
                cur_task = _asyncio.current_task()
            except RuntimeError:
                cur_task = None
            cond_id = id(cond_obj)
            snap = (
                self._asyncio_cond_waiter_tickets.pop((cond_id, id(cur_task)), None)
                if cur_task is not None
                else None
            )
            if snap is None:
                fb_queue = self._asyncio_cond_fallback_tickets.get(cond_id)
                if fb_queue:
                    snap = fb_queue.popleft()
                    if not fb_queue:
                        self._asyncio_cond_fallback_tickets.pop(cond_id, None)
            if snap is not None:
                self._merge_actor_vc_snapshot_locked(caller, snap)

    def on_asyncio_future_observed(self, fut: Any) -> None:
        if (
            fut is None
            or (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            self._merge_future_vc_tree_locked(caller, fut)

    def on_asyncio_lock_acquire(
        self,
        lock_obj: Any,
        *,
        prefix: str = "alock",
        track_lockset: bool = True,
    ) -> None:
        if (
            (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            task_num = self._current_asyncio_task_num_locked()
            actor_key = (caller.tid, task_num)
            res_id = self._get_asyncio_hb_res_id_locked(lock_obj, prefix)
            if track_lockset:
                holds = self._actor_locks.setdefault(actor_key, [])
                holds.append(res_id)
                self._asyncio_lock_owner[res_id] = actor_key
            prim_vc = self._asyncio_sync_vcs.get(res_id)
            if prim_vc:
                actor_vc = self._get_actor_vc_locked(caller, task_num)
                self._sync_caller_vc_into_actor_locked(caller, actor_key, actor_vc)
                self._merge_actor_vc(actor_vc, prim_vc)
                if task_num == 0:
                    for (tid_idx, tnum), val in prim_vc.items():
                        if tnum == 0 and val > 0:
                            self._vc_ensure(caller.vc, tid_idx)
                            if val > caller.vc[tid_idx]:
                                caller.vc[tid_idx] = val

    def on_asyncio_lock_release(
        self,
        lock_obj: Any,
        *,
        prefix: str = "alock",
        track_lockset: bool = True,
    ) -> None:
        if (
            (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            task_num = self._current_asyncio_task_num_locked()
            actor_key = (caller.tid, task_num)
            res_id = self._get_asyncio_hb_res_id_locked(lock_obj, prefix)
            if track_lockset:
                holds = self._actor_locks.get(actor_key)
                if holds is not None and res_id in holds:
                    holds.remove(res_id)
                    if not holds:
                        self._actor_locks.pop(actor_key, None)
                owner = self._asyncio_lock_owner.pop(res_id, None)
                if owner is not None and owner != actor_key:
                    owner_holds = self._actor_locks.get(owner)
                    if owner_holds is not None and res_id in owner_holds:
                        owner_holds.remove(res_id)
                        if not owner_holds:
                            self._actor_locks.pop(owner, None)
                    self._actor_lock_release_epoch[owner] = (
                        self._actor_lock_release_epoch.get(owner, 0) + 1
                    )
                self._actor_lock_release_epoch[actor_key] = (
                    self._actor_lock_release_epoch.get(actor_key, 0) + 1
                )
            actor_vc = self._get_actor_vc_locked(caller, task_num)
            self._sync_caller_vc_into_actor_locked(caller, actor_key, actor_vc)
            prim_vc = self._asyncio_sync_vcs.setdefault(res_id, {})
            self._merge_actor_vc(prim_vc, actor_vc)
            actor_vc[actor_key] = actor_vc.get(actor_key, 0) + 1
            if task_num == 0:
                self._vc_inc(caller.vc, caller.tid)

    def on_asyncio_sync_acquire(self, prim_obj: Any, *, prefix: str = "asyncio") -> None:
        self.on_asyncio_lock_acquire(prim_obj, prefix=prefix, track_lockset=False)

    def on_asyncio_sync_release(self, prim_obj: Any, *, prefix: str = "asyncio") -> None:
        self.on_asyncio_lock_release(prim_obj, prefix=prefix, track_lockset=False)

    def on_asyncio_sync_clear(self, prim_obj: Any, *, prefix: str = "aevent") -> None:
        if (
            (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            res_id = self._get_asyncio_hb_res_id_locked(prim_obj, prefix)
            self._asyncio_sync_vcs.pop(res_id, None)

    @staticmethod
    def _actor_name(tid: int, task_num: int, tid_name: str | None = None) -> str:
        base = tid_name or f"T{tid}"
        return f"{base}:task:{task_num}" if task_num > 0 else base

    def _actor_vc_happens_before(
        self,
        curr_actor_vc: dict[tuple[int, int], int] | None,
        caller_vc: list[int],
        caller_tid: int,
        other_actor: tuple[int, int],
        prev_clk: int,
        prev_tid_clk: int = 0,
    ) -> bool:
        if other_actor[1] == 0:
            thread_clk = self._vc_get(caller_vc, other_actor[0])
            actor_clk = curr_actor_vc.get(other_actor, 0) if curr_actor_vc is not None else 0
            return prev_clk <= (thread_clk if thread_clk >= actor_clk else actor_clk)
        if curr_actor_vc is None:
            return False
        return prev_clk <= curr_actor_vc.get(other_actor, 0)

    def _can_skip_race_check_locked(self) -> bool:
        if self._in_turbo_prefix:
            return True
        has_multi_asyncio = self._active_asyncio_tasks > 1 or self._saw_multiple_asyncio_tasks
        if self._next_tid <= 1 and not has_multi_asyncio:
            return True
        return (
            self.live_thread_count <= 1
            and not self._has_unjoined_finished_threads
            and not has_multi_asyncio
        )

    def hb_queue_put(self, q_obj: Any) -> None:
        if (
            (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            q = self._queue_hb_vcs.setdefault(id(q_obj), deque())
            q.append(self._snapshot_current_actor_vc_locked(caller))

    def hb_queue_get(self, q_obj: Any) -> None:
        if (
            (not self.detect_races and not self.detect_check_then_act)
            or self._in_turbo_prefix
            or self._should_bypass_sync()
        ):
            return
        with self._sched_lock:
            if self._abort_requested or self._finished or self._in_turbo_prefix:
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            q = self._queue_hb_vcs.get(id(q_obj))
            if q:
                put_snap = q.popleft()
                if isinstance(put_snap, list):
                    self._merge_actor_vc_snapshot_locked(caller, (put_snap, {}))
                else:
                    self._merge_actor_vc_snapshot_locked(caller, put_snap)

    def alloc_race_obj_id(self, obj: Any, prefix: str = "obj") -> str:
        with self._sched_lock:
            raw_id = id(obj)
            existing = self._race_obj_ids.get(raw_id)
            if existing is not None:
                return existing
            n = self._race_obj_counter.get(prefix, 0) + 1
            self._race_obj_counter[prefix] = n
            logical_id = f"{prefix}:{n}"
            self._race_obj_ids[raw_id] = logical_id
            try:
                _orig.orig_weakref_finalize(obj, self._race_obj_ids.pop, raw_id, None)
            except TypeError:
                if len(self._race_obj_keepalive) < 50_000:
                    self._race_obj_keepalive.append(obj)
            return logical_id

    def _emit_data_race_locked(
        self,
        *,
        obj_key: Any,
        obj_label: str,
        caller: ManagedThread,
        actor_name: str,
        other_name: str,
        prev_op: str,
        prev_loc: str,
        curr_op: str,
        eff_loc: str,
    ) -> None:
        self._reported_races.add(obj_key)
        if ("diag.data_race", obj_label) in self._turbo_replayed_diag_res:
            return
        if eff_loc:
            self._add_dynamic_conflict_loc(eff_loc)
        if prev_loc:
            self._add_dynamic_conflict_loc(prev_loc)
        detail = (
            f"threads={other_name},{actor_name} "
            f"prev={prev_op}@{prev_loc} curr={curr_op}@{eff_loc}"
        )
        if self._in_prefix and self._has_turbo_parent_events and self.current_step <= self.turbo_prefix_until_step:
            self._turbo_emitted_diag.add((self.current_step, "diag.data_race", obj_label, detail))
        self.event_writer.emit(
            step=self.current_step,
            t=self.virtual_time_ns,
            tid=caller.name,
            kind="STEP",
            op="diag.data_race",
            loc=eff_loc,
            res=obj_label,
            detail=detail,
        )

    def _record_check_then_act_locked(
        self,
        *,
        caller: ManagedThread,
        actor_key: tuple[int, int],
        actor_name: str,
        obj_key: Any,
        obj_label: str,
        is_write: bool,
        eff_loc: str,
        curr_locks: frozenset[str],
        keys_to_check: list[Any],
        container_id: str | None,
        sub_key: Any,
    ) -> None:
        any_key: Any = ("cta_any", container_id) if container_id is not None else None
        curr_lock_epoch = caller.lock_release_epoch + self._actor_lock_release_epoch.get(actor_key, 0)
        if is_write:
            check_keys = list(keys_to_check)
            if any_key is not None:
                check_keys.append(any_key)
            for ck in check_keys:
                st = self._cta_state.get(ck)
                if st is None:
                    continue
                cur_write_seq, last_writer_actor, last_writer_loc, _last_writer_vc, pending_reads = st
                pending = pending_reads.pop(actor_key, None)
                if pending is None:
                    continue
                read_write_seq, read_loc, read_locks, read_lock_epoch, read_join_epoch = pending
                if cur_write_seq > read_write_seq and last_writer_actor is not None and last_writer_actor != actor_key:
                    if read_lock_epoch == curr_lock_epoch and (read_locks & curr_locks):
                        continue
                    if (
                        last_writer_actor[1] == 0
                        and caller.joined_epochs.get(last_writer_actor[0], -1) > read_join_epoch
                    ):
                        continue
                    dedup_key = (obj_key, read_loc, eff_loc)
                    if dedup_key not in self._reported_check_then_act:
                        self._reported_check_then_act.add(dedup_key)
                        if ("diag.check_then_act", obj_label) in self._turbo_replayed_diag_res:
                            continue
                        for cloc in (eff_loc, read_loc, last_writer_loc):
                            if cloc:
                                self._add_dynamic_conflict_loc(cloc)
                        writer_tid, writer_task_num = last_writer_actor
                        writer_mt = self._threads.get(writer_tid)
                        writer_name = self._actor_name(
                            writer_tid,
                            writer_task_num,
                            writer_mt.name if writer_mt is not None else None,
                        )
                        cta_detail = (
                            f"reader={actor_name}@{read_loc} "
                            f"writer={writer_name}@{last_writer_loc} "
                            f"act={actor_name}@{eff_loc}"
                        )
                        if (
                            self._in_prefix
                            and self._has_turbo_parent_events
                            and self.current_step <= self.turbo_prefix_until_step
                        ):
                            self._turbo_emitted_diag.add(
                                (self.current_step, "diag.check_then_act", obj_label, cta_detail)
                            )
                        self.event_writer.emit(
                            step=self.current_step,
                            t=self.virtual_time_ns,
                            tid=caller.name,
                            kind="STEP",
                            op="diag.check_then_act",
                            loc=eff_loc,
                            res=obj_label,
                            detail=cta_detail,
                        )

            write_keys = [obj_key]
            if any_key is not None:
                write_keys.append(any_key)
            vc_copy = list(caller.vc)
            for wk in write_keys:
                st = self._cta_state.get(wk)
                if st is None:
                    self._cta_state[wk] = [1, actor_key, eff_loc, vc_copy, {}]
                else:
                    st[0] += 1
                    st[1] = actor_key
                    st[2] = eff_loc
                    st[3] = vc_copy
        else:
            if container_id is not None and type(sub_key) is str and sub_key == "*":
                read_keys: list[Any] = [any_key, obj_key]
            elif container_id is not None:
                is_subscr_key = isinstance(obj_key, tuple) and len(obj_key) == 3 and obj_key[0] == "subscr"
                wildcard_key = ("subscr", container_id, "*") if is_subscr_key else (container_id, "*")
                read_keys = [obj_key] if wildcard_key == obj_key else [obj_key, wildcard_key]
            else:
                read_keys = [obj_key]
            for rk in read_keys:
                st = self._cta_state.get(rk)
                if st is None:
                    st = [0, None, "", [], {}]
                    self._cta_state[rk] = st
                st[4][actor_key] = (
                    st[0],
                    eff_loc,
                    curr_locks,
                    curr_lock_epoch,
                    caller.join_epoch,
                )

    def record_mem_access(
        self,
        obj_key: Any,
        obj_label: str,
        is_write: bool,
        loc: str,
        container_id: str | None = None,
        sub_key: Any = None,
        base_obj: Any = None,
    ) -> None:
        if (
            (not self.detect_races and not self.detect_check_then_act)
            or self._can_skip_race_check_locked()
            or self._should_bypass_sync()
        ):
            return
        is_subscr = (
            isinstance(obj_key, tuple)
            and len(obj_key) == 3
            and obj_key[0] == "subscr"
        )
        if is_subscr and not (type(obj_key[2]) is str and obj_key[2] == "*"):
            raw_k = obj_key[2]
            if base_obj is not None:
                norm_k = normalize_subscript_key(base_obj, raw_k)
                if norm_k is not raw_k:
                    raw_k = norm_k
                    obj_key = ("subscr", obj_key[1], norm_k)
                    sub_key = norm_k
                    obj_label = f"{obj_key[1]}[{norm_k!r}]"
            if not is_safe_race_key_primitive(raw_k):
                safe_k = resolve_nonprimitive_race_key(raw_k, self.alloc_race_obj_id)
                obj_key = ("subscr", obj_key[1], safe_k)
                sub_key = safe_k
                obj_label = (
                    f"{obj_key[1]}[*]"
                    if (type(safe_k) is str and safe_k == "*")
                    else f"{obj_key[1]}[{safe_k!r}]"
                )
        with self._sched_lock:
            if self._abort_requested or self._finished or self._can_skip_race_check_locked():
                return
            caller = self.get_managed_thread()
            if caller is None:
                return
            eff_loc = loc or caller.loc
            task_num = self._current_asyncio_task_num_locked()
            actor_key = (caller.tid, task_num)
            actor_locks = self._actor_locks.get(actor_key)
            if actor_locks:
                curr_locks = (
                    frozenset((*caller.holds, *actor_locks))
                    if caller.holds
                    else frozenset(actor_locks)
                )
            else:
                curr_locks = frozenset(caller.holds)
            actor_name = self._actor_name(caller.tid, task_num, caller.name)
            if self._vc_get(caller.vc, caller.tid) == 0:
                self._vc_inc(caller.vc, caller.tid)
            curr_tid_clk = self._vc_get(caller.vc, caller.tid) or 1
            if task_num == 0:
                curr_clk = curr_tid_clk
                curr_actor_vc = self._actor_vcs.get(actor_key)
            else:
                curr_actor_vc = self._get_actor_vc_locked(caller, task_num)
                curr_clk = curr_actor_vc.get(actor_key, 0)
                if curr_clk == 0:
                    curr_clk = 1
                    curr_actor_vc[actor_key] = 1
            curr_op = "write" if is_write else "read"

            keys_to_check: list[Any] = [obj_key]
            if container_id is not None:
                is_subscr_key = isinstance(obj_key, tuple) and len(obj_key) == 3 and obj_key[0] == "subscr"
                if type(sub_key) is str and sub_key == "*":
                    for k in sorted(self._container_keys.get(container_id, ()), key=repr):
                        ck = ("subscr", container_id, k) if is_subscr_key else (container_id, k)
                        if ck != obj_key:
                            keys_to_check.append(ck)
                else:
                    self._container_keys.setdefault(container_id, set()).add(sub_key)
                    wildcard_key = ("subscr", container_id, "*") if is_subscr_key else (container_id, "*")
                    if wildcard_key != obj_key:
                        keys_to_check.append(wildcard_key)

            if self.detect_races:
                reported_now = obj_key in self._reported_races
                for check_key in keys_to_check:
                    if reported_now:
                        break
                    entry = self._race_accesses.get(check_key)
                    if entry is None:
                        continue
                    write_slot, read_slot = entry
                    slots_to_check: list[tuple[str, Any]] = [("write", write_slot)]
                    if is_write:
                        slots_to_check.append(("read", read_slot))
                    for prev_op, slot in slots_to_check:
                        if reported_now or slot is None:
                            continue
                        if isinstance(slot, tuple):
                            other_actor, prev_clk, prev_tid_clk, prev_locks, prev_loc = slot
                            if (
                                other_actor != actor_key
                                and not self._actor_vc_happens_before(
                                    curr_actor_vc, caller.vc, caller.tid, other_actor, prev_clk, prev_tid_clk
                                )
                                and not (prev_locks & curr_locks)
                            ):
                                other_mt = self._threads.get(other_actor[0])
                                other_name = self._actor_name(
                                    other_actor[0],
                                    other_actor[1],
                                    other_mt.name if other_mt is not None else None,
                                )
                                self._emit_data_race_locked(
                                    obj_key=obj_key,
                                    obj_label=obj_label,
                                    caller=caller,
                                    actor_name=actor_name,
                                    other_name=other_name,
                                    prev_op=prev_op,
                                    prev_loc=prev_loc,
                                    curr_op=curr_op,
                                    eff_loc=eff_loc,
                                )
                                reported_now = True
                                break
                        else:
                            for other_actor, item in slot.items():
                                if other_actor == actor_key:
                                    continue
                                prev_clk, prev_tid_clk, prev_locks, prev_loc = item
                                if (
                                    not self._actor_vc_happens_before(
                                        curr_actor_vc, caller.vc, caller.tid, other_actor, prev_clk, prev_tid_clk
                                    )
                                    and not (prev_locks & curr_locks)
                                ):
                                    other_mt = self._threads.get(other_actor[0])
                                    other_name = self._actor_name(
                                        other_actor[0],
                                        other_actor[1],
                                        other_mt.name if other_mt is not None else None,
                                    )
                                    self._emit_data_race_locked(
                                        obj_key=obj_key,
                                        obj_label=obj_label,
                                        caller=caller,
                                        actor_name=actor_name,
                                        other_name=other_name,
                                        prev_op=prev_op,
                                        prev_loc=prev_loc,
                                        curr_op=curr_op,
                                        eff_loc=eff_loc,
                                    )
                                    reported_now = True
                                    break

                race_entry = self._race_accesses.get(obj_key)
                if race_entry is None:
                    race_entry = [None, None]
                    self._race_accesses[obj_key] = race_entry
                slot_idx = 0 if is_write else 1
                cur_slot = race_entry[slot_idx]
                if cur_slot is None:
                    race_entry[slot_idx] = (actor_key, curr_clk, curr_tid_clk, curr_locks, eff_loc)
                elif isinstance(cur_slot, tuple):
                    prev_actor, prev_clk, prev_tid_clk, prev_locks, prev_loc = cur_slot
                    if prev_actor == actor_key or (
                        self._actor_vc_happens_before(
                            curr_actor_vc, caller.vc, caller.tid, prev_actor, prev_clk, prev_tid_clk
                        )
                        and curr_locks <= prev_locks
                    ):
                        race_entry[slot_idx] = (actor_key, curr_clk, curr_tid_clk, curr_locks, eff_loc)
                    else:
                        race_entry[slot_idx] = {
                            prev_actor: (prev_clk, prev_tid_clk, prev_locks, prev_loc),
                            actor_key: (curr_clk, curr_tid_clk, curr_locks, eff_loc),
                        }
                else:
                    cur_slot[actor_key] = (curr_clk, curr_tid_clk, curr_locks, eff_loc)

            if self.detect_check_then_act:
                self._record_check_then_act_locked(
                    caller=caller,
                    actor_key=actor_key,
                    actor_name=actor_name,
                    obj_key=obj_key,
                    obj_label=obj_label,
                    is_write=is_write,
                    eff_loc=eff_loc,
                    curr_locks=curr_locks,
                    keys_to_check=keys_to_check,
                    container_id=container_id,
                    sub_key=sub_key,
                )

    def emit_random_event(self, op: str, loc: str = "", detail: str = "") -> None:
        with self._sched_lock:
            caller = self.get_managed_thread()
            if caller is not None:
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="RANDOM",
                    op=op,
                    loc=self._turbo_eff_loc_locked(loc, caller.loc),
                    res="",
                    detail=detail,
                )

    # ------------------------------------------------------------------
    # Logical Resource Registry
    # ------------------------------------------------------------------

    def _alloc_res_id(self, prefix: str) -> str:
        n = self._res_counters.get(prefix, 0) + 1
        self._res_counters[prefix] = n
        return f"{prefix}:{n}"

    def _get_lock_state(self, lock_obj: Any, is_reentrant: bool) -> LockState:
        key = id(lock_obj)
        st = self._lock_states.get(key)
        if st is None:
            self._lock_objects.append(lock_obj)
            self._lock_objs_by_id[key] = lock_obj
            st = LockState(res_id=self._alloc_res_id("lock"), is_reentrant=is_reentrant)
            if not is_reentrant:
                fb = getattr(lock_obj, "_fallback", None)
                if fb is not None and fb.locked():
                    owner_ident = getattr(lock_obj, "_fallback_owner_ident", None)
                    mt = self._os_to_managed.get(owner_ident) if owner_ident is not None else None
                    st.owner = mt.tid if mt is not None else -1
                    st.count = 1
                    st.preactivated_fallback = True
                    st.preactivated_fallback_count = 1
                    if mt is not None and st.res_id not in mt.holds:
                        mt.holds.append(st.res_id)
            else:
                fb_count = int(getattr(lock_obj, "_detached_count", 0) or 0)
                owner_ident = getattr(lock_obj, "_detached_owner_ident", None) if fb_count > 0 else None
                if fb_count <= 0:
                    fb_count = int(getattr(lock_obj, "_fallback_count", 0) or 0)
                    owner_ident = getattr(lock_obj, "_fallback_owner_ident", None) if fb_count > 0 else None
                if fb_count <= 0:
                    fb = getattr(lock_obj, "_fallback", None)
                    if fb is not None:
                        try:
                            if fb._is_owned():
                                fb_count = int(fb._recursion_count() or 1)
                                owner_ident = getattr(lock_obj, "_fallback_owner_ident", None)
                        except Exception:
                            pass
                if fb_count > 0:
                    mt = self._os_to_managed.get(owner_ident) if owner_ident is not None else None
                    st.owner = mt.tid if mt is not None else -1
                    st.count = fb_count
                    st.preactivated_fallback = True
                    st.preactivated_fallback_count = fb_count
                    if mt is not None and st.res_id not in mt.holds:
                        mt.holds.append(st.res_id)
            self._lock_states[key] = st
        return st

    def _sync_outstanding_locks_to_fallback_locked(self) -> None:
        """Preserve held lock ownership/recursion onto underlying fallback primitives on session exit."""
        for key, st in self._lock_states.items():
            if st.owner is None or st.synced_to_fallback:
                continue
            lock_obj = self._lock_objs_by_id.get(key)
            if lock_obj is None:
                continue
            sync_fn = getattr(lock_obj, "_sync_from_scheduler", None)
            if sync_fn is None:
                continue
            owner_mt = self._threads.get(st.owner)
            if owner_mt is not None and owner_mt.os_thread_ident is not None:
                owner_ident: int | None = owner_mt.os_thread_ident
            else:
                owner_ident = getattr(lock_obj, "_fallback_owner_ident", None)
            if st.is_reentrant:
                sync_fn(
                    count=max(1, int(st.count or 1)),
                    owner_ident=owner_ident,
                    preactivated_count=(
                        st.preactivated_fallback_count if st.preactivated_fallback else 0
                    ),
                )
            else:
                sync_fn(
                    locked=True,
                    owner_ident=owner_ident,
                    preactivated=st.preactivated_fallback,
                )
            st.synced_to_fallback = True

    def _release_preactivated_fallback_locked(self, lock_obj: Any, st: LockState) -> None:
        if not st.preactivated_fallback:
            return
        if st.is_reentrant:
            rel_count = getattr(lock_obj, "_release_fallback_count", None)
            if rel_count is not None:
                rel_count(st.preactivated_fallback_count)
            else:
                fb = getattr(lock_obj, "_fallback", None)
                if fb is not None:
                    for _ in range(st.preactivated_fallback_count):
                        try:
                            fb.release()
                        except RuntimeError:
                            break
        else:
            rel_if_locked = getattr(lock_obj, "_release_fallback_if_locked", None)
            if rel_if_locked is not None:
                rel_if_locked()
            else:
                fb = getattr(lock_obj, "_fallback", None)
                if fb is not None and fb.locked():
                    try:
                        fb.release()
                    except RuntimeError:
                        pass
                if hasattr(lock_obj, "_fallback_owner_ident"):
                    lock_obj._fallback_owner_ident = None
        st.preactivated_fallback = False
        st.preactivated_fallback_count = 0

    def _get_cond_state(self, cond_obj: Any) -> ConditionState:
        key = id(cond_obj)
        st = self._cond_states.get(key)
        if st is None:
            self._lock_objects.append(cond_obj)
            st = ConditionState(res_id=self._alloc_res_id("cond"))
            self._cond_states[key] = st
        return st

    def _get_event_state(self, event_obj: Any) -> EventState:
        key = id(event_obj)
        st = self._event_states.get(key)
        if st is None:
            self._lock_objects.append(event_obj)
            fb = getattr(event_obj, "_fallback", None)
            initial_flag = (
                bool(fb.is_set())
                if fb is not None
                else bool(getattr(event_obj, "_committed_flag", False))
            )
            st = EventState(res_id=self._alloc_res_id("event"), flag=initial_flag)
            self._event_states[key] = st
        return st

    def _get_sem_state(self, sem_obj: Any, initial_value: int, bounded: bool) -> SemaphoreState:
        key = id(sem_obj)
        st = self._sem_states.get(key)
        if st is None:
            self._lock_objects.append(sem_obj)
            val = initial_value
            fb = getattr(sem_obj, "_fallback", None)
            if fb is not None:
                fb_val = getattr(sem_obj, "_fallback_value", None)
                if fb_val is not None:
                    val = int(fb_val)
                else:
                    raw_fb_val = getattr(fb, "_value", None)
                    if raw_fb_val is not None:
                        val = int(raw_fb_val)
            st = SemaphoreState(
                res_id=self._alloc_res_id("sem"),
                value=val,
                initial_value=initial_value,
                bounded=bounded,
            )
            self._sem_states[key] = st
        return st

    def _get_barrier_state(
        self,
        barrier_obj: Any,
        parties: int,
        action: Callable[[], Any] | None,
        timeout: float | None,
    ) -> BarrierState:
        key = id(barrier_obj)
        st = self._barrier_states.get(key)
        if st is None:
            self._lock_objects.append(barrier_obj)
            fb = getattr(barrier_obj, "_fallback", None)
            initial_broken = (
                bool(fb.broken)
                if fb is not None
                else bool(getattr(barrier_obj, "_committed_broken", False))
            )
            st = BarrierState(
                res_id=self._alloc_res_id("barrier"),
                parties=parties,
                action=action,
                timeout=timeout,
                broken=initial_broken,
            )
            self._barrier_states[key] = st
        return st

    @staticmethod
    def _sync_barrier_broken_locked(barrier_obj: Any, broken: bool) -> None:
        sync_fn = getattr(barrier_obj, "_sync_broken", None)
        if sync_fn is not None:
            sync_fn(broken)

    # ------------------------------------------------------------------
    # Cooperative Lock / RLock
    # ------------------------------------------------------------------

    def lock_acquire(
        self,
        lock_obj: Any,
        *,
        is_reentrant: bool,
        blocking: bool = True,
        timeout: float = -1,
        loc: str = "",
    ) -> bool:
        _validate_lock_acquire_args(blocking, timeout)
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(lock_obj) in self._lock_states:
                st = self._lock_states[id(lock_obj)]
                caller = self.get_managed_thread()
                caller_tid = caller.tid if caller is not None else -1
                if is_reentrant and st.owner == caller_tid:
                    st.count += 1
                    return True
                if st.owner is None:
                    st.owner = caller_tid
                    st.count = 1
                    if caller is not None and st.res_id not in caller.holds:
                        caller.holds.append(st.res_id)
                    return True
                if not blocking:
                    return False
                raise RuntimeError("cannot block on held lock during scheduler reentrant bypass")
            fb_getter = getattr(lock_obj, "_get_fallback", None)
            if fb_getter is None:
                return False
            acquired = bool(fb_getter().acquire(blocking=blocking, timeout=timeout))
            if acquired:
                if hasattr(lock_obj, "_fallback_owner_ident"):
                    lock_obj._fallback_owner_ident = _orig.orig_get_ident()
                if is_reentrant and hasattr(lock_obj, "_fallback_count"):
                    lock_obj._fallback_count = int(getattr(lock_obj, "_fallback_count", 0) or 0) + 1
            return acquired
        acquired = self._lock_acquire_impl(
            lock_obj,
            is_reentrant=is_reentrant,
            blocking=blocking,
            timeout=timeout,
            loc=loc,
        )
        self.maybe_run_gc_chaos(loc=loc)
        return acquired

    def _record_lock_order_edge_locked(
        self, src: str, dst: str, tid_name: str, loc: str,
        held_gate_locks: frozenset[str] = frozenset(),
    ) -> None:
        observations = self._lock_order_graph.setdefault(src, {}).setdefault(dst, [])
        gates = frozenset(held_gate_locks) - {src, dst}
        if any(t == tid_name and g <= gates for t, _, g in observations):
            return
        edge = (tid_name, loc, gates)
        observations.append(edge)
        if len(observations) > 8:
            observations.pop(0)

        # Keep alternative witnesses when the shortest path is serialized.
        pending = deque([([src, dst], [edge], gates, False)])
        seen = set()
        while pending:
            path, edges, common, mixed = pending.popleft()
            cur = path[-1]
            if cur == src:
                if mixed and not common:
                    break
                continue
            state = (cur, common, mixed)
            if state in seen:
                continue
            seen.add(state)
            for nxt, variants in sorted(self._lock_order_graph.get(cur, {}).items()):
                if nxt != src and nxt in path:
                    continue
                for variant in variants:
                    tid, _, locks = variant
                    pending.append((path + [nxt], edges + [variant], common & locks, mixed or tid != tid_name))
        else:
            return

        loop = path[:-1]
        min_idx = loop.index(min(loop))
        rotated = loop[min_idx:] + loop[:min_idx]
        canon = tuple(rotated)
        if canon in self._reported_lock_cycles:
            return
        self._reported_lock_cycles.add(canon)

        cycle_seq = list(rotated) + [rotated[0]]
        res_str = "->".join(cycle_seq)
        edge_parts: list[str] = []
        rotated_edges = edges[min_idx:] + edges[:min_idx]
        for u, v, (edge_tid, edge_loc, _) in zip(cycle_seq, cycle_seq[1:], rotated_edges):
            edge_parts.append(f"{u}->{v}({edge_tid}@{edge_loc})")
        detail = "; ".join(edge_parts)
        if ("diag.lock_cycle", res_str) in self._turbo_replayed_diag_res:
            return
        if self._in_prefix and self._has_turbo_parent_events and self.current_step <= self.turbo_prefix_until_step:
            self._turbo_emitted_diag.add((self.current_step, "diag.lock_cycle", res_str, detail))
        self.event_writer.emit(
            step=self.current_step,
            t=self.virtual_time_ns,
            tid=tid_name,
            kind="STEP",
            op="diag.lock_cycle",
            loc=loc,
            res=res_str,
            detail=detail,
        )

    def _lock_acquire_impl(
        self,
        lock_obj: Any,
        *,
        is_reentrant: bool,
        blocking: bool = True,
        timeout: float = -1,
        loc: str = "",
    ) -> bool:
        with self._sched_lock:
            caller = self._require_caller_locked()
            st = self._get_lock_state(lock_obj, is_reentrant)
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)

            eff_loc = self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_TRY",
                op="lock.acquire",
                loc=eff_loc,
                res=st.res_id,
                detail="",
            )

            # Preemption point on sync attempt
            self._schedule_decision_locked(
                caller=caller,
                decision_kind=DECISION_YIELD,
                op="lock.try",
                loc=eff_loc,
                res=st.res_id,
            )

            if is_reentrant and st.owner == caller.tid:
                st.count += 1
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SYNC_ACQUIRE",
                    op="rlock.reenter",
                    loc=eff_loc,
                    res=st.res_id,
                    detail=f"count={st.count}",
                )
                return True

            if (
                blocking
                and timeout is not None
                and timeout > 0
                and self._should_timeout_chaos_locked(
                    caller, op="lock.acquire", res=st.res_id, loc=eff_loc
                )
            ):
                return False

            if (
                self.detect_lock_cycles
                and blocking
                and (timeout is None or timeout == -1 or timeout > 0)
                and not self._in_turbo_prefix
            ):
                for held_res in caller.holds:
                    if held_res != st.res_id:
                        self._record_lock_order_edge_locked(
                            held_res, st.res_id, caller.name, eff_loc, frozenset(caller.holds)
                        )

            if st.owner is None:
                st.owner = caller.tid
                st.count = 1
                caller.holds.append(st.res_id)
                if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix and st.release_vc:
                    self._merge_vc(caller.vc, st.release_vc)
                self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SYNC_ACQUIRE",
                    op="lock.acquire",
                    loc=eff_loc,
                    res=st.res_id,
                    detail="",
                )
                return True

            if not blocking:
                if timeout is not None and timeout != -1:
                    raise ValueError("can't specify a timeout for a non-blocking call")
                return False

            if timeout is not None and timeout < 0 and timeout != -1:
                raise ValueError("timeout value must be a non-negative number")

            deadline_ns: int | None = None
            if timeout is not None and timeout >= 0:
                deadline_ns = self._deadline_ns(timeout)

            while st.owner is not None:
                if deadline_ns is not None and self.virtual_time_ns >= deadline_ns:
                    if caller.tid in st.waiters:
                        st.waiters.remove(caller.tid)
                    return False

                caller.state = "blocked"
                caller.blocked_res = st.res_id
                caller.deadline_ns = deadline_ns
                caller.timed_out = False
                if caller.tid not in st.waiters:
                    st.waiters.append(caller.tid)

                eff_loc = self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SYNC_BLOCK",
                    op="lock.block",
                    loc=eff_loc,
                    res=st.res_id,
                    detail=f"owner=T{st.owner}",
                )
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_YIELD,
                    op="lock.block",
                    loc=eff_loc,
                    res=st.res_id,
                )
                if caller.timed_out:
                    caller.timed_out = False
                    if caller.tid in st.waiters:
                        st.waiters.remove(caller.tid)
                    return False

            if caller.tid in st.waiters:
                st.waiters.remove(caller.tid)
            st.owner = caller.tid
            st.count = 1
            caller.holds.append(st.res_id)
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix and st.release_vc:
                self._merge_vc(caller.vc, st.release_vc)
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_ACQUIRE",
                op="lock.acquire",
                loc=eff_loc,
                res=st.res_id,
                detail="",
            )
            return True

    def lock_release(self, lock_obj: Any, *, is_reentrant: bool, loc: str = "") -> None:
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(lock_obj) in self._lock_states:
                st = self._lock_states[id(lock_obj)]
                if st.owner is None:
                    raise RuntimeError("release unlocked lock")
                if is_reentrant:
                    caller = self.get_managed_thread()
                    caller_tid = caller.tid if caller is not None else -1
                    if st.owner != caller_tid:
                        raise RuntimeError("cannot release un-acquired lock")
                st.count -= 1
                if st.count <= 0:
                    owner_mt = self._threads.get(st.owner)
                    if owner_mt is not None and st.res_id in owner_mt.holds:
                        owner_mt.holds.remove(st.res_id)
                    st.owner = None
                    st.count = 0
                    self._release_preactivated_fallback_locked(lock_obj, st)
                return
            fb_getter = getattr(lock_obj, "_get_fallback", None)
            if fb_getter is not None:
                fb_getter().release()
                if not is_reentrant:
                    if hasattr(lock_obj, "_fallback_owner_ident"):
                        lock_obj._fallback_owner_ident = None
                elif hasattr(lock_obj, "_fallback_count"):
                    new_c = max(0, int(getattr(lock_obj, "_fallback_count", 0) or 0) - 1)
                    lock_obj._fallback_count = new_c
                    if new_c == 0 and hasattr(lock_obj, "_fallback_owner_ident"):
                        lock_obj._fallback_owner_ident = None
            return
        did_yield = False
        with self._sched_lock:
            caller = self._require_caller_locked()
            st = self._get_lock_state(lock_obj, is_reentrant)
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)

            if st.owner is None:
                raise RuntimeError("release unlocked lock")
            if is_reentrant and st.owner != caller.tid:
                raise RuntimeError("cannot release un-acquired lock")

            st.count -= 1
            if st.count > 0:
                return

            owner_mt = self._threads.get(st.owner)
            if owner_mt is not None and st.res_id in owner_mt.holds:
                owner_mt.holds.remove(st.res_id)
            if owner_mt is not None:
                owner_mt.lock_release_epoch += 1
            if caller is not owner_mt:
                caller.lock_release_epoch += 1
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                self._merge_vc(st.release_vc, caller.vc)
                self._vc_inc(caller.vc, caller.tid)
            st.owner = None
            self._release_preactivated_fallback_locked(lock_obj, st)

            woke_tid: int | None = None
            while st.waiters:
                cand_tid = st.waiters.popleft()
                cand = self._threads.get(cand_tid)
                if cand is not None and cand.state == "blocked" and cand.blocked_res == st.res_id:
                    cand.state = "runnable"
                    cand.blocked_res = ""
                    cand.deadline_ns = None
                    woke_tid = cand_tid
                    break

            eff_loc = self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_RELEASE",
                op="lock.release",
                loc=eff_loc,
                res=st.res_id,
                detail=f"woke=T{woke_tid}" if woke_tid is not None else "",
            )
            if woke_tid is not None:
                self._record_wakeup_locked([woke_tid])
            did_yield = True
            self._schedule_decision_locked(
                caller=caller,
                decision_kind=DECISION_UNBLOCK if woke_tid is not None else DECISION_YIELD,
                op="lock.release",
                loc=eff_loc,
                res=st.res_id,
            )
        if did_yield:
            self.maybe_run_gc_chaos(loc=loc)

    def lock_locked(self, lock_obj: Any, is_reentrant: bool) -> bool:
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(lock_obj) in self._lock_states:
                st = self._lock_states[id(lock_obj)]
                return st.owner is not None
            fb = getattr(lock_obj, "_fallback", None)
            return bool(fb.locked()) if fb is not None else False
        with self._sched_lock:
            st = self._get_lock_state(lock_obj, is_reentrant)
            return st.owner is not None

    def rlock_is_owned(self, lock_obj: Any) -> bool:
        return self.lock_is_owned(lock_obj, is_reentrant=True)

    def lock_is_owned(self, lock_obj: Any, is_reentrant: bool = False) -> bool:
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(lock_obj) in self._lock_states:
                caller = self.get_managed_thread()
                st = self._lock_states[id(lock_obj)]
                return caller is not None and st.owner == caller.tid
            if not is_reentrant:
                return getattr(lock_obj, "_fallback_owner_ident", None) == _orig.orig_get_ident()
            fb = getattr(lock_obj, "_fallback", None)
            return bool(fb._is_owned()) if fb is not None else False
        with self._sched_lock:
            caller = self.get_managed_thread()
            if caller is None:
                return False
            st = self._get_lock_state(lock_obj, is_reentrant)
            return st.owner == caller.tid

    def rlock_recursion_count(self, lock_obj: Any) -> int:
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(lock_obj) in self._lock_states:
                caller = self.get_managed_thread()
                st = self._lock_states[id(lock_obj)]
                if caller is not None and st.owner == caller.tid:
                    return st.count
                return 0
            fb = getattr(lock_obj, "_fallback", None)
            return int(fb._recursion_count()) if fb is not None else 0
        with self._sched_lock:
            caller = self.get_managed_thread()
            if caller is None:
                return 0
            st = self._get_lock_state(lock_obj, True)
            if st.owner != caller.tid:
                return 0
            return st.count

    def rlock_release_save(self, lock_obj: Any, loc: str = "") -> tuple[int, int]:
        if self._should_bypass_sync():
            return (0, 0)
        with self._sched_lock:
            caller = self._require_caller_locked()
            st = self._get_lock_state(lock_obj, True)
            if st.owner != caller.tid or st.count <= 0:
                raise RuntimeError("cannot release un-acquired lock")
            saved_count = st.count
            saved_owner = st.owner
            st.count = 0
            st.owner = None
            self._release_preactivated_fallback_locked(lock_obj, st)
            if st.res_id in caller.holds:
                caller.holds.remove(st.res_id)
            caller.lock_release_epoch += 1
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                self._merge_vc(st.release_vc, caller.vc)
                self._vc_inc(caller.vc, caller.tid)
            woke_tid: int | None = None
            while st.waiters:
                cand_tid = st.waiters.popleft()
                cand = self._threads.get(cand_tid)
                if cand is not None and cand.state == "blocked" and cand.blocked_res == st.res_id:
                    cand.state = "runnable"
                    cand.blocked_res = ""
                    cand.deadline_ns = None
                    woke_tid = cand_tid
                    break
            if woke_tid is not None:
                self._record_wakeup_locked([woke_tid])
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_RELEASE",
                op="rlock.release_save",
                loc=self._turbo_eff_loc_locked(loc, caller.loc),
                res=st.res_id,
                detail="",
            )
            return (saved_count, saved_owner)

    def rlock_acquire_restore(self, lock_obj: Any, state: tuple[int, int], loc: str = "") -> None:
        if self._should_bypass_sync():
            return
        saved_count, _ = state
        self.lock_acquire(lock_obj, is_reentrant=True, blocking=True, timeout=-1, loc=loc)
        with self._sched_lock:
            st = self._get_lock_state(lock_obj, True)
            st.count = saved_count

    # ------------------------------------------------------------------
    # Cooperative Condition / Event / Semaphore / Barrier
    # ------------------------------------------------------------------

    def cond_wait(
        self,
        cond_obj: Any,
        lock_obj: Any,
        timeout: float | None = None,
        loc: str = "",
        *,
        allow_spurious: bool = True,
    ) -> bool:
        if self._should_bypass_sync():
            return False
        has_release_save = hasattr(lock_obj, "_release_save")
        _unset = object()
        saved_state: Any = _unset
        inline_rewind_lock = False
        ticket: _CondWaitTicket | None = None

        with self._sched_lock:
            caller = self._require_caller_locked()
            cst = self._get_cond_state(cond_obj)
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            if not has_release_save and not (timeout is not None and timeout <= 0):
                st = self._lock_states.get(id(lock_obj))
                if st is not None and not st.is_reentrant:
                    inline_rewind_lock = True
                    if st.owner is None:
                        raise RuntimeError("release unlocked lock")
                    st.count = 0
                    owner_mt = self._threads.get(st.owner)
                    if owner_mt is not None and st.res_id in owner_mt.holds:
                        owner_mt.holds.remove(st.res_id)
                    if owner_mt is not None:
                        owner_mt.lock_release_epoch += 1
                    if caller is not owner_mt:
                        caller.lock_release_epoch += 1
                    if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                        self._merge_vc(st.release_vc, caller.vc)
                        self._vc_inc(caller.vc, caller.tid)
                    st.owner = None
                    self._release_preactivated_fallback_locked(lock_obj, st)
                    woke_tid: int | None = None
                    while st.waiters:
                        cand_tid = st.waiters.popleft()
                        cand = self._threads.get(cand_tid)
                        if cand is not None and cand.state == "blocked" and cand.blocked_res == st.res_id:
                            cand.state = "runnable"
                            cand.blocked_res = ""
                            cand.deadline_ns = None
                            woke_tid = cand_tid
                            break
                    if woke_tid is not None:
                        self._record_wakeup_locked([woke_tid])
                    eff_loc = self._emit_event_locked(
                        step=self.current_step,
                        t=self.virtual_time_ns,
                        tid=caller.name,
                        kind="SYNC_RELEASE",
                        op="lock.release",
                        loc=eff_loc,
                        res=st.res_id,
                        detail=f"woke=T{woke_tid}" if woke_tid is not None else "",
                    )
            ticket = _CondWaitTicket(tid=caller.tid)
            cst.waiters.append(ticket)

        if not inline_rewind_lock:
            try:
                if has_release_save:
                    saved_state = lock_obj._release_save()
                else:
                    lock_obj.release()
            except BaseException:
                with self._sched_lock:
                    ticket.active = False
                    try:
                        cst.waiters.remove(ticket)
                    except ValueError:
                        pass
                raise

        notified = False
        try:
            with self._sched_lock:
                caller = self._require_caller_locked()
                if ticket.notified:
                    ticket.active = False
                    try:
                        cst.waiters.remove(ticket)
                    except ValueError:
                        pass
                    self._spurious_streaks[(caller.tid, cst.res_id)] = 0
                    cst_vc = cst.wakeup_vcs.pop(caller.tid, None)
                    wvc = ticket.wakeup_vc if ticket.wakeup_vc is not None else cst_vc
                    if (
                        (self.detect_races or self.detect_check_then_act)
                        and not self._in_turbo_prefix
                        and wvc
                    ):
                        self._merge_vc(caller.vc, wvc)
                    notified = True
                elif timeout is not None and timeout <= 0:
                    ticket.active = False
                    try:
                        cst.waiters.remove(ticket)
                    except ValueError:
                        pass
                    notified = False
                elif (
                    timeout is not None
                    and timeout > 0
                    and self._should_timeout_chaos_locked(
                        caller, op="cond.wait", res=cst.res_id, loc=eff_loc
                    )
                ):
                    ticket.active = False
                    try:
                        cst.waiters.remove(ticket)
                    except ValueError:
                        pass
                    self._schedule_decision_locked(
                        caller=caller,
                        decision_kind=DECISION_YIELD,
                        op="chaos.timeout",
                        loc=eff_loc,
                        res=cst.res_id,
                    )
                    notified = False
                elif allow_spurious and self._should_spurious_wakeup_locked(caller.tid, cst.res_id):
                    ticket.active = False
                    try:
                        cst.waiters.remove(ticket)
                    except ValueError:
                        pass
                    eff_loc = self._emit_event_locked(
                        step=self.current_step,
                        t=self.virtual_time_ns,
                        tid=caller.name,
                        kind="STEP",
                        op="chaos.spurious_wakeup",
                        loc=eff_loc,
                        res=cst.res_id,
                        detail="cond.wait",
                    )
                    self._schedule_decision_locked(
                        caller=caller,
                        decision_kind=DECISION_YIELD,
                        op="chaos.spurious_wakeup",
                        loc=eff_loc,
                        res=cst.res_id,
                    )
                    notified = True
                else:
                    self._spurious_streaks[(caller.tid, cst.res_id)] = 0
                    deadline_ns = self._deadline_ns(timeout)
                    caller.state = "blocked"
                    caller.blocked_res = cst.res_id
                    caller.deadline_ns = deadline_ns
                    caller.timed_out = False
                    ticket.blocked = True
                    try:
                        eff_loc = self._emit_event_locked(
                            step=self.current_step,
                            t=self.virtual_time_ns,
                            tid=caller.name,
                            kind="SYNC_BLOCK",
                            op="cond.wait",
                            loc=eff_loc,
                            res=cst.res_id,
                            detail="",
                        )
                        self._schedule_decision_locked(
                            caller=caller,
                            decision_kind=DECISION_YIELD,
                            op="cond.wait",
                            loc=eff_loc,
                            res=cst.res_id,
                        )
                    finally:
                        ticket.active = False
                        ticket.blocked = False
                        try:
                            cst.waiters.remove(ticket)
                        except ValueError:
                            pass
                    if caller.timed_out:
                        caller.timed_out = False
                        cst.wakeup_vcs.pop(caller.tid, None)
                        notified = False
                    else:
                        notified = True
                        cst_vc = cst.wakeup_vcs.pop(caller.tid, None)
                        wvc = ticket.wakeup_vc if ticket.wakeup_vc is not None else cst_vc
                        if (
                            (self.detect_races or self.detect_check_then_act)
                            and not self._in_turbo_prefix
                            and wvc
                        ):
                            self._merge_vc(caller.vc, wvc)
        finally:
            if saved_state is not _unset and hasattr(lock_obj, "_acquire_restore"):
                lock_obj._acquire_restore(saved_state)
            else:
                lock_obj.acquire()
        self.maybe_run_gc_chaos(loc=loc)
        return notified

    def cond_notify(self, cond_obj: Any, n: int = 1, loc: str = "") -> None:
        if self._should_bypass_sync():
            return
        did_yield = False
        with self._sched_lock:
            caller = self._require_caller_locked()
            cst = self._get_cond_state(cond_obj)
            woke: list[str] = []
            woken_tids: list[int] = []
            notified_tickets: list[_CondWaitTicket] = []
            while n > 0 and cst.waiters:
                ticket = cst.waiters.popleft()
                if not ticket.active:
                    continue
                wtid = ticket.tid
                w = self._threads.get(wtid)
                if w is None or w.state == "finished":
                    ticket.active = False
                    continue
                if ticket.blocked:
                    if w.state == "blocked" and w.blocked_res == cst.res_id:
                        ticket.active = False
                        ticket.notified = True
                        w.state = "runnable"
                        w.blocked_res = ""
                        w.deadline_ns = None
                        woke.append(w.name)
                        woken_tids.append(wtid)
                        notified_tickets.append(ticket)
                        n -= 1
                else:
                    # Waiter registered ticket before releasing an external/wrapped lock and
                    # has not yet re-entered _sched_lock to block.
                    ticket.active = False
                    ticket.notified = True
                    woke.append(w.name)
                    woken_tids.append(wtid)
                    notified_tickets.append(ticket)
                    n -= 1
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            eff_loc = self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_RELEASE",
                op="cond.notify",
                loc=eff_loc,
                res=cst.res_id,
                detail=f"woke={','.join(woke)}" if woke else "",
            )
            if woke:
                if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                    snap = list(caller.vc)
                    for t in notified_tickets:
                        t.wakeup_vc = list(snap)
                        cst.wakeup_vcs[t.tid] = list(snap)
                    self._vc_inc(caller.vc, caller.tid)
                self._record_wakeup_locked(woken_tids)
                did_yield = True
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_UNBLOCK,
                    op="cond.notify",
                    loc=eff_loc,
                    res=cst.res_id,
                )
        if did_yield:
            self.maybe_run_gc_chaos(loc=loc)

    def event_is_set(self, event_obj: Any, loc: str = "") -> bool:
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(event_obj) in self._event_states:
                return self._event_states[id(event_obj)].flag
            fb = getattr(event_obj, "_fallback", None)
            if fb is not None:
                return bool(fb.is_set())
            return bool(getattr(event_obj, "_committed_flag", False))
        did_yield = False
        with self._sched_lock:
            est = self._get_event_state(event_obj)
            if self.live_thread_count > 1 and not self._abort_requested and not self._finished:
                caller = self._require_caller_locked()
                turbo_skip_loc = not loc and self._in_turbo_prefix and self._has_turbo_parent_events
                if loc:
                    caller.loc = loc
                elif turbo_skip_loc:
                    caller.loc = ""
                did_yield = True
                emitted_loc = self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_YIELD,
                    op="event.is_set",
                    loc="" if turbo_skip_loc else caller.loc,
                    res=est.res_id,
                )
                if turbo_skip_loc and emitted_loc and self._active_tid == caller.tid:
                    caller.loc = emitted_loc
            flag = est.flag
            if flag and (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix and est.set_vc:
                caller = self.get_managed_thread()
                if caller is not None:
                    self._merge_vc(caller.vc, est.set_vc)
        if did_yield:
            self.maybe_run_gc_chaos(loc=loc)
        return flag

    def event_set(self, event_obj: Any, loc: str = "") -> None:
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(event_obj) in self._event_states:
                self._event_states[id(event_obj)].flag = True
                sync_fn = getattr(event_obj, "_sync_flag", None)
                if sync_fn is not None:
                    sync_fn(True)
                return
            fb_getter = getattr(event_obj, "_get_fallback", None)
            if fb_getter is not None:
                fb_getter().set()
            sync_fn = getattr(event_obj, "_sync_flag", None)
            if sync_fn is not None:
                sync_fn(True)
            return
        with self._sched_lock:
            caller = self._require_caller_locked()
            est = self._get_event_state(event_obj)
            est.flag = True
            est.generation += 1
            sync_fn = getattr(event_obj, "_sync_flag", None)
            if sync_fn is not None:
                sync_fn(True)
            track_vc = (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix
            if track_vc:
                self._merge_vc(est.set_vc, caller.vc)
                self._vc_inc(caller.vc, caller.tid)
            snap_vc = list(est.set_vc) if track_vc and est.set_vc else []
            woken_tids: list[int] = []
            while est.waiters:
                wtid = est.waiters.popleft()
                w = self._threads.get(wtid)
                if w is not None and w.state == "blocked" and w.blocked_res == est.res_id:
                    w.state = "runnable"
                    w.blocked_res = ""
                    w.deadline_ns = None
                    est.notified_generations[wtid] = est.generation
                    if snap_vc:
                        est.wakeup_vcs[wtid] = list(snap_vc)
                    woken_tids.append(wtid)
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            eff_loc = self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_RELEASE",
                op="event.set",
                loc=eff_loc,
                res=est.res_id,
                detail="",
            )
            if woken_tids:
                self._record_wakeup_locked(woken_tids)
            self._schedule_decision_locked(
                caller=caller,
                decision_kind=DECISION_UNBLOCK if woken_tids else DECISION_YIELD,
                op="event.set",
                loc=eff_loc,
                res=est.res_id,
            )
        self.maybe_run_gc_chaos(loc=loc)

    def event_clear(self, event_obj: Any) -> None:
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(event_obj) in self._event_states:
                self._event_states[id(event_obj)].flag = False
                sync_fn = getattr(event_obj, "_sync_flag", None)
                if sync_fn is not None:
                    sync_fn(False)
                return
            fb_getter = getattr(event_obj, "_get_fallback", None)
            if fb_getter is not None:
                fb_getter().clear()
            sync_fn = getattr(event_obj, "_sync_flag", None)
            if sync_fn is not None:
                sync_fn(False)
            return
        with self._sched_lock:
            est = self._get_event_state(event_obj)
            est.flag = False
            sync_fn = getattr(event_obj, "_sync_flag", None)
            if sync_fn is not None:
                sync_fn(False)
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                est.set_vc.clear()

    def event_wait(self, event_obj: Any, timeout: float | None = None, loc: str = "") -> bool:
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(event_obj) in self._event_states:
                est = self._event_states[id(event_obj)]
                if est.flag:
                    return True
                if timeout is not None and timeout <= 0:
                    return False
                raise RuntimeError("cannot block on unset event during scheduler reentrant bypass")
            fb_getter = getattr(event_obj, "_get_fallback", None)
            if fb_getter is not None:
                return bool(fb_getter().wait(timeout=timeout))
            return bool(getattr(event_obj, "_committed_flag", False))
        res = self._event_wait_impl(event_obj, timeout=timeout, loc=loc)
        self.maybe_run_gc_chaos(loc=loc)
        return res

    def _event_wait_impl(self, event_obj: Any, timeout: float | None = None, loc: str = "") -> bool:
        with self._sched_lock:
            caller = self._require_caller_locked()
            est = self._get_event_state(event_obj)
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            track_vc = (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix
            if est.flag:
                est.notified_generations.pop(caller.tid, None)
                est.wakeup_vcs.pop(caller.tid, None)
                if track_vc and est.set_vc:
                    self._merge_vc(caller.vc, est.set_vc)
                return True
            if (
                timeout is not None
                and timeout > 0
                and self._should_timeout_chaos_locked(
                    caller, op="event.wait", res=est.res_id, loc=eff_loc
                )
            ):
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_YIELD,
                    op="chaos.timeout",
                    loc=eff_loc,
                    res=est.res_id,
                )
                return False
            est.notified_generations.pop(caller.tid, None)
            est.wakeup_vcs.pop(caller.tid, None)
            deadline_ns = self._deadline_ns(timeout)
            wait_gen = est.generation
            while not est.flag:
                notified_gen = est.notified_generations.get(caller.tid)
                if notified_gen is not None and notified_gen > wait_gen:
                    est.notified_generations.pop(caller.tid, None)
                    grant_vc = est.wakeup_vcs.pop(caller.tid, None)
                    if track_vc and grant_vc:
                        self._merge_vc(caller.vc, grant_vc)
                    return True
                if deadline_ns is not None and self.virtual_time_ns >= deadline_ns:
                    if caller.tid in est.waiters:
                        est.waiters.remove(caller.tid)
                    est.notified_generations.pop(caller.tid, None)
                    est.wakeup_vcs.pop(caller.tid, None)
                    return False
                caller.state = "blocked"
                caller.blocked_res = est.res_id
                caller.deadline_ns = deadline_ns
                caller.timed_out = False
                if caller.tid not in est.waiters:
                    est.waiters.append(caller.tid)
                eff_loc = self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SYNC_BLOCK",
                    op="event.wait",
                    loc=eff_loc,
                    res=est.res_id,
                    detail="",
                )
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_YIELD,
                    op="event.wait",
                    loc=eff_loc,
                    res=est.res_id,
                )
                if caller.timed_out:
                    caller.timed_out = False
                    if caller.tid in est.waiters:
                        est.waiters.remove(caller.tid)
                    notified_gen = est.notified_generations.pop(caller.tid, None)
                    grant_vc = est.wakeup_vcs.pop(caller.tid, None)
                    if notified_gen is not None and notified_gen > wait_gen:
                        if track_vc and grant_vc:
                            self._merge_vc(caller.vc, grant_vc)
                        return True
                    return False
            est.notified_generations.pop(caller.tid, None)
            grant_vc = est.wakeup_vcs.pop(caller.tid, None)
            if track_vc:
                if grant_vc:
                    self._merge_vc(caller.vc, grant_vc)
                if est.set_vc:
                    self._merge_vc(caller.vc, est.set_vc)
            return True

    def sem_acquire(
        self,
        sem_obj: Any,
        *,
        initial_value: int,
        bounded: bool,
        blocking: bool = True,
        timeout: float | None = None,
        loc: str = "",
    ) -> bool:
        if not blocking and timeout is not None:
            raise ValueError("can't specify a timeout for a non-blocking acquire")
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(sem_obj) in self._sem_states:
                sst = self._sem_states[id(sem_obj)]
                if sst.value > 0:
                    sst.value -= 1
                    sync_fn = getattr(sem_obj, "_sync_fallback_value", None)
                    if sync_fn is not None:
                        sync_fn(sst.value)
                    return True
                if not blocking:
                    return False
                raise RuntimeError("cannot block on empty semaphore during scheduler reentrant bypass")
            fb_getter = getattr(sem_obj, "_get_fallback", None)
            if fb_getter is None:
                return False
            acquired = bool(fb_getter().acquire(blocking=blocking, timeout=timeout))
            if acquired and hasattr(sem_obj, "_fallback_value"):
                cur_v = getattr(sem_obj, "_fallback_value", None)
                if cur_v is not None:
                    sem_obj._fallback_value = int(cur_v) - 1
            return acquired
        res = self._sem_acquire_impl(
            sem_obj,
            initial_value=initial_value,
            bounded=bounded,
            blocking=blocking,
            timeout=timeout,
            loc=loc,
        )
        self.maybe_run_gc_chaos(loc=loc)
        return res

    def _sem_acquire_impl(
        self,
        sem_obj: Any,
        *,
        initial_value: int,
        bounded: bool,
        blocking: bool = True,
        timeout: float | None = None,
        loc: str = "",
    ) -> bool:
        with self._sched_lock:
            caller = self._require_caller_locked()
            sst = self._get_sem_state(sem_obj, initial_value, bounded)
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)

            if not blocking and timeout is not None:
                raise ValueError("can't specify a timeout for a non-blocking acquire")

            if (
                blocking
                and timeout is not None
                and timeout > 0
                and self._should_timeout_chaos_locked(
                    caller, op="sem.acquire", res=sst.res_id, loc=eff_loc
                )
            ):
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_YIELD,
                    op="chaos.timeout",
                    loc=eff_loc,
                    res=sst.res_id,
                )
                return False

            if sst.value > 0:
                sst.value -= 1
                sync_fn = getattr(sem_obj, "_sync_fallback_value", None)
                if sync_fn is not None:
                    sync_fn(sst.value)
                if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix and sst.release_vc:
                    self._merge_vc(caller.vc, sst.release_vc)
                eff_loc = self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SYNC_ACQUIRE",
                    op="sem.acquire",
                    loc=eff_loc,
                    res=sst.res_id,
                    detail=f"value={sst.value}",
                )
                return True

            if not blocking:
                return False

            deadline_ns = self._deadline_ns(timeout)

            while sst.value <= 0:
                if deadline_ns is not None and self.virtual_time_ns >= deadline_ns:
                    if caller.tid in sst.waiters:
                        sst.waiters.remove(caller.tid)
                    return False
                caller.state = "blocked"
                caller.blocked_res = sst.res_id
                caller.deadline_ns = deadline_ns
                caller.timed_out = False
                if caller.tid not in sst.waiters:
                    sst.waiters.append(caller.tid)
                eff_loc = self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SYNC_BLOCK",
                    op="sem.block",
                    loc=eff_loc,
                    res=sst.res_id,
                    detail="",
                )
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_YIELD,
                    op="sem.block",
                    loc=eff_loc,
                    res=sst.res_id,
                )
                if caller.timed_out:
                    caller.timed_out = False
                    if caller.tid in sst.waiters:
                        sst.waiters.remove(caller.tid)
                    return False

            if caller.tid in sst.waiters:
                sst.waiters.remove(caller.tid)
            sst.value -= 1
            sync_fn = getattr(sem_obj, "_sync_fallback_value", None)
            if sync_fn is not None:
                sync_fn(sst.value)
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix and sst.release_vc:
                self._merge_vc(caller.vc, sst.release_vc)
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_ACQUIRE",
                op="sem.acquire",
                loc=eff_loc,
                res=sst.res_id,
                detail=f"value={sst.value}",
            )
            return True

    def sem_release(self, sem_obj: Any, *, initial_value: int, bounded: bool, n: int = 1, loc: str = "") -> None:
        if n < 1:
            raise ValueError("can't release less than 1")
        if self._should_bypass_sync():
            if self._sched_lock_owner_tid == _orig.orig_get_ident() and id(sem_obj) in self._sem_states:
                sst = self._sem_states[id(sem_obj)]
                if sst.bounded and sst.value + n > sst.initial_value:
                    raise ValueError("Semaphore released too many times")
                sst.value += n
                sync_fn = getattr(sem_obj, "_sync_fallback_value", None)
                if sync_fn is not None:
                    sync_fn(sst.value)
                return
            fb_getter = getattr(sem_obj, "_get_fallback", None)
            if fb_getter is not None:
                fb_getter().release(n)
                if hasattr(sem_obj, "_fallback_value"):
                    cur_v = getattr(sem_obj, "_fallback_value", None)
                    if cur_v is not None:
                        sem_obj._fallback_value = int(cur_v) + n
            return
        did_yield = False
        with self._sched_lock:
            caller = self._require_caller_locked()
            sst = self._get_sem_state(sem_obj, initial_value, bounded)
            if sst.bounded and sst.value + n > sst.initial_value:
                raise ValueError("Semaphore released too many times")
            sst.value += n
            sync_fn = getattr(sem_obj, "_sync_fallback_value", None)
            if sync_fn is not None:
                sync_fn(sst.value)
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                self._merge_vc(sst.release_vc, caller.vc)
                self._vc_inc(caller.vc, caller.tid)
            woken_tids: list[int] = []
            to_wake = n
            while to_wake > 0 and sst.waiters:
                wtid = sst.waiters.popleft()
                w = self._threads.get(wtid)
                if w is not None and w.state == "blocked" and w.blocked_res == sst.res_id:
                    w.state = "runnable"
                    w.blocked_res = ""
                    w.deadline_ns = None
                    woken_tids.append(wtid)
                    to_wake -= 1
            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            eff_loc = self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_RELEASE",
                op="sem.release",
                loc=eff_loc,
                res=sst.res_id,
                detail=f"value={sst.value}",
            )
            if woken_tids:
                self._record_wakeup_locked(woken_tids)
                did_yield = True
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_UNBLOCK,
                    op="sem.release",
                    loc=eff_loc,
                    res=sst.res_id,
                )
        if did_yield:
            self.maybe_run_gc_chaos(loc=loc)

    def _wake_barrier_releasing_waiters_locked(self, bst: BarrierState) -> list[int]:
        woken: list[int] = []
        while bst.releasing_waiters:
            wtid = bst.releasing_waiters.popleft()
            w = self._threads.get(wtid)
            if w is not None and w.state == "blocked" and w.blocked_res == bst.res_id:
                w.state = "runnable"
                w.blocked_res = ""
                w.deadline_ns = None
                woken.append(wtid)
        return woken

    def _wake_barrier_waiters_locked(self, bst: BarrierState) -> list[int]:
        woken: list[int] = []
        for q in (bst.waiters, bst.releasing_waiters):
            while q:
                wtid = q.popleft()
                w = self._threads.get(wtid)
                if w is not None and w.state == "blocked" and w.blocked_res == bst.res_id:
                    w.state = "runnable"
                    w.blocked_res = ""
                    w.deadline_ns = None
                    woken.append(wtid)
        return woken

    def _finish_barrier_drain_locked(self, bst: BarrierState, tid: int, gen: int) -> list[int]:
        if bst.draining_gen == gen and tid in bst.draining_waiters:
            bst.draining_waiters.discard(tid)
            if not bst.draining_waiters:
                bst.draining_gen = None
                bst.gen_last_vc.pop(gen, None)
                return self._wake_barrier_releasing_waiters_locked(bst)
        return []

    def barrier_wait(
        self,
        barrier_obj: Any,
        *,
        parties: int,
        action: Callable[[], Any] | None,
        timeout: float | None,
        call_timeout: float | None = None,
        loc: str = "",
    ) -> int:
        if self._should_bypass_sync():
            return 0
        import threading as _t
        with self._sched_lock:
            caller = self._require_caller_locked()
            bst = self._get_barrier_state(barrier_obj, parties, action, timeout)
            eff_timeout = bst.timeout if call_timeout is None else call_timeout

            eff_loc = self._turbo_eff_loc_locked(loc, caller.loc)
            while (bst.releasing or bst.draining_waiters) and not bst.broken:
                caller.state = "blocked"
                caller.blocked_res = bst.res_id
                caller.deadline_ns = None
                caller.timed_out = False
                if caller.tid not in bst.releasing_waiters:
                    bst.releasing_waiters.append(caller.tid)
                try:
                    self._schedule_decision_locked(
                        caller=caller,
                        decision_kind=DECISION_YIELD,
                        op="barrier.wait",
                        loc=eff_loc,
                        res=bst.res_id,
                    )
                except BaseException:
                    if caller.tid in bst.releasing_waiters:
                        bst.releasing_waiters.remove(caller.tid)
                    raise
            if caller.tid in bst.releasing_waiters:
                bst.releasing_waiters.remove(caller.tid)

            if bst.broken:
                raise _t.BrokenBarrierError()
            deadline_ns = self._deadline_ns(eff_timeout)
            gen = bst.generation
            idx = bst.count
            bst.count += 1
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                self._merge_vc(bst.gen_vc, caller.vc)
            if bst.count == bst.parties:
                # Final party arrived: generation is draining/releasing, so report n_waiting == 0
                # and suspend arrival deadlines on waiting parties while the barrier action runs.
                bst.count = 0
                for wtid in bst.waiters:
                    w = self._threads.get(wtid)
                    if w is not None and w.state == "blocked" and w.blocked_res == bst.res_id:
                        w.deadline_ns = None
                        w.timed_out = False
                act = bst.action
                if act is not None:
                    if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                        self._merge_vc(caller.vc, bst.gen_vc)
                    bst.releasing = True
                    self._sched_lock.release()
                    try:
                        act()
                    except BaseException:
                        self._sched_lock.acquire()
                        bst.releasing = False
                        bst.broken = True
                        bst.count = 0
                        bst.broken_gens.add(gen)
                        self._sync_barrier_broken_locked(barrier_obj, True)
                        self._wake_barrier_waiters_locked(bst)
                        raise
                    self._sched_lock.acquire()
                    bst.releasing = False

                if gen in bst.broken_gens or (bst.generation == gen and bst.broken):
                    bst.count = 0
                    self._wake_barrier_waiters_locked(bst)
                    raise _t.BrokenBarrierError()

                if bst.generation == gen:
                    bst.count = 0
                    bst.generation += 1
                    if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                        self._merge_vc(bst.gen_vc, caller.vc)
                        snap_vc = list(bst.gen_vc)
                        bst.last_vc = snap_vc
                        bst.gen_vc.clear()
                        self._merge_vc(caller.vc, snap_vc)
                        self._vc_inc(caller.vc, caller.tid)
                        if bst.waiters:
                            bst.gen_last_vc[gen] = snap_vc
                    if bst.waiters:
                        bst.draining_gen = gen
                        bst.draining_waiters.update(bst.waiters)
                woken_tids = self._wake_barrier_waiters_locked(bst)
                if woken_tids:
                    self._record_wakeup_locked(woken_tids)
                eff_loc = self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SYNC_RELEASE",
                    op="barrier.release",
                    loc=eff_loc,
                    res=bst.res_id,
                    detail=f"gen={bst.generation}",
                )
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_UNBLOCK if woken_tids else DECISION_YIELD,
                    op="barrier.release",
                    loc=eff_loc,
                    res=bst.res_id,
                )
                return idx

            while bst.generation == gen and not bst.broken and gen not in bst.broken_gens:
                if deadline_ns is not None and self.virtual_time_ns >= deadline_ns:
                    bst.broken = True
                    bst.count = 0
                    bst.broken_gens.add(gen)
                    self._sync_barrier_broken_locked(barrier_obj, True)
                    self._wake_barrier_waiters_locked(bst)
                    raise _t.BrokenBarrierError()
                caller.state = "blocked"
                caller.blocked_res = bst.res_id
                caller.deadline_ns = deadline_ns
                caller.timed_out = False
                if caller.tid not in bst.waiters:
                    bst.waiters.append(caller.tid)
                eff_loc = self._emit_event_locked(
                    step=self.current_step,
                    t=self.virtual_time_ns,
                    tid=caller.name,
                    kind="SYNC_BLOCK",
                    op="barrier.wait",
                    loc=eff_loc,
                    res=bst.res_id,
                    detail=f"gen={gen}",
                )
                try:
                    self._schedule_decision_locked(
                        caller=caller,
                        decision_kind=DECISION_YIELD,
                        op="barrier.wait",
                        loc=eff_loc,
                        res=bst.res_id,
                    )
                except BaseException:
                    if caller.tid in bst.waiters:
                        bst.waiters.remove(caller.tid)
                    self._finish_barrier_drain_locked(bst, caller.tid, gen)
                    raise
                if gen in bst.broken_gens or (bst.generation == gen and bst.broken):
                    caller.timed_out = False
                    if caller.tid in bst.waiters:
                        bst.waiters.remove(caller.tid)
                    self._finish_barrier_drain_locked(bst, caller.tid, gen)
                    raise _t.BrokenBarrierError()
                if caller.timed_out:
                    caller.timed_out = False
                    if caller.tid in bst.waiters:
                        bst.waiters.remove(caller.tid)
                    if bst.generation == gen:
                        bst.broken = True
                        bst.count = 0
                        bst.broken_gens.add(gen)
                        self._sync_barrier_broken_locked(barrier_obj, True)
                        self._wake_barrier_waiters_locked(bst)
                        raise _t.BrokenBarrierError()
            if gen in bst.broken_gens or (bst.generation == gen and bst.broken):
                self._finish_barrier_drain_locked(bst, caller.tid, gen)
                raise _t.BrokenBarrierError()
            drain_vc = bst.gen_last_vc.get(gen, bst.last_vc)
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix and drain_vc:
                self._merge_vc(caller.vc, drain_vc)
                self._vc_inc(caller.vc, caller.tid)
            drain_woken = self._finish_barrier_drain_locked(bst, caller.tid, gen)
            if drain_woken:
                self._record_wakeup_locked(drain_woken)
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_UNBLOCK,
                    op="barrier.release",
                    loc=eff_loc,
                    res=bst.res_id,
                )
            return idx

    def barrier_reset(self, barrier_obj: Any, parties: int, action: Callable[[], Any] | None, timeout: float | None) -> None:
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            caller = self._require_caller_locked()
            bst = self._get_barrier_state(barrier_obj, parties, action, timeout)
            if bst.waiters or bst.releasing_waiters or bst.count > 0 or bst.releasing:
                bst.broken_gens.add(bst.generation)
            bst.broken = False
            bst.count = 0
            bst.generation += 1
            self._sync_barrier_broken_locked(barrier_obj, False)
            if (self.detect_races or self.detect_check_then_act) and not self._in_turbo_prefix:
                bst.gen_vc.clear()
            woken_tids = self._wake_barrier_waiters_locked(bst)
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_RELEASE",
                op="barrier.reset",
                loc=caller.loc,
                res=bst.res_id,
                detail=f"gen={bst.generation}",
            )
            if woken_tids:
                self._record_wakeup_locked(woken_tids)
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_UNBLOCK,
                    op="barrier.reset",
                    loc=caller.loc,
                    res=bst.res_id,
                )

    def barrier_abort(self, barrier_obj: Any, parties: int, action: Callable[[], Any] | None, timeout: float | None) -> None:
        if self._should_bypass_sync():
            return
        with self._sched_lock:
            caller = self._require_caller_locked()
            bst = self._get_barrier_state(barrier_obj, parties, action, timeout)
            bst.broken = True
            bst.count = 0
            bst.broken_gens.add(bst.generation)
            self._sync_barrier_broken_locked(barrier_obj, True)
            woken_tids = self._wake_barrier_waiters_locked(bst)
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="SYNC_RELEASE",
                op="barrier.abort",
                loc=caller.loc,
                res=bst.res_id,
                detail=f"gen={bst.generation}",
            )
            if woken_tids:
                self._record_wakeup_locked(woken_tids)
                self._schedule_decision_locked(
                    caller=caller,
                    decision_kind=DECISION_UNBLOCK,
                    op="barrier.abort",
                    loc=caller.loc,
                    res=bst.res_id,
                )

    # ------------------------------------------------------------------
    # Core Scheduling Decision Engine (called with _sched_lock held!)
    # ------------------------------------------------------------------

    def _require_caller_locked(self) -> ManagedThread:
        if self._abort_requested:
            raise RewindAbortError()
        caller = self.get_managed_thread()
        if caller is None or caller.state == "finished":
            raise RewindAbortError()
        if caller.yielded_by_watchdog:
            caller.yielded_by_watchdog = False
            while self._active_tid != caller.tid and not self._abort_requested:
                caller.cond.wait()
            if self._abort_requested:
                raise RewindAbortError()
        caller.in_selector_yield = False
        return caller

    def _record_wakeup_locked(self, woken_tids: list[int]) -> None:
        if self.strategy != "wakeup" or self._in_prefix or self._replay_tiebreak or not woken_tids:
            return
        if len(woken_tids) == 1:
            target_tid = woken_tids[0]
        else:
            idx = self._sched_rng.next_bound(len(woken_tids))
            target_tid = woken_tids[idx]
        self._preferred_wakeup_tid = target_tid
        if self.seed == 0:
            self._wakeup_skip_steps = 0
        else:
            roll = self._sched_rng.next_bound(4)
            self._wakeup_skip_steps = 0 if roll == 0 else (1 + self._sched_rng.next_bound(8))

    def _init_pct_locked(self, base_step: int) -> None:
        if (
            self._cal_first_concurrent_step is not None
            and self._cal_last_concurrent_step is not None
            and self.strategy in ("pct", "guided", "exhaustive", "surgical")
        ):
            win_start = max(base_step + 1, self._cal_first_concurrent_step)
            win_end = max(win_start, self._cal_last_concurrent_step)
            if self.pct_horizon is not None:
                win_end = min(win_end, win_start + max(1, self.pct_horizon) - 1)
            span = (win_end - win_start) + 1
            self._pct_change_points = sorted(
                win_start + self._sched_rng.next_bound(span)
                for _ in range(self.depth - 1)
            )
        else:
            if self.pct_horizon is not None:
                h = min(self.max_steps, max(1, self.pct_horizon))
            else:
                if self.strategy == "conflict":
                    horizons = [4, 8, 16, 32, min(self.max_steps, 64)]
                elif self.strategy in ("pct-sync", "wakeup"):
                    horizons = [16, 32, 64, 128, min(self.max_steps, 512)]
                else:
                    horizons = [64, 256, 1024, 4096, min(self.max_steps, 16384)]
                idx = self._sched_rng.next_bound(len(horizons))
                h = min(self.max_steps, horizons[idx])
                if h < 4:
                    h = 4
            self._pct_change_points = sorted(
                base_step + 1 + self._sched_rng.next_bound(h)
                for _ in range(self.depth - 1)
            )
        self._pct_cursor = 0
        self._pct_lowest_band = 0
        self._pct_initialized = True

    def _should_spurious_wakeup_locked(self, tid: int, res_id: str) -> bool:
        if not self.spurious_wakeups or self._abort_requested or self._finished:
            return False
        key = (tid, res_id)
        if self._spurious_streaks.get(key, 0) >= 1:
            self._spurious_streaks[key] = 0
            return False
        if self._spurious_rng.next_bound(2) == 0:
            self._spurious_streaks[key] = self._spurious_streaks.get(key, 0) + 1
            return True
        return False

    def _should_timeout_chaos_locked(
        self,
        caller: ManagedThread,
        *,
        op: str,
        res: str,
        loc: str,
    ) -> bool:
        if not self.timeout_chaos or self._abort_requested or self._finished:
            return False
        if self._timeout_rng.next_bound(2) == 0:
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name,
                kind="STEP",
                op="chaos.timeout",
                loc=self._turbo_eff_loc_locked(loc, caller.loc),
                res=res,
                detail=op,
            )
            return True
        return False

    def should_timeout_chaos_asyncio(self, timeout: float, loc: str = "") -> bool:
        if not self.timeout_chaos or self._should_bypass_sync() or timeout <= 0:
            return False
        with self._sched_lock:
            caller = self.get_managed_thread()
            if caller is None:
                return False
            return self._should_timeout_chaos_locked(
                caller,
                op="asyncio.wait_for",
                res="asyncio.wait_for",
                loc=loc,
            )

    def _perform_fork_handoff_locked(self, k: int) -> None:
        if (
            self.mode == "fork"
            and self.fork_from_step is not None
            and k < self.fork_from_step
            and self._turbo_diverge_step is None
        ):
            self._turbo_diverge_step = k
        self._in_prefix = False
        self._in_turbo_prefix = False
        self.seed = self._target_seed
        self._reset_rngs_locked(self.seed)
        self._sync_sota_seed_locked(self.seed)
        self._record_reseed_event_locked(k, self.seed)
        self._spurious_streaks.clear()
        self._starve_victim_tid = None
        self._starve_remaining = 0
        self._starve_epoch = 0
        if self.strategy in ("pct", "pct-sync", "wakeup", "conflict", "starve", "guided", "exhaustive", "surgical"):
            for tid in sorted(self._threads.keys()):
                t = self._threads[tid]
                if t.state != "finished":
                    t.prio = (0, self._sched_rng.next_u64())
            if self.strategy in ("pct", "guided", "exhaustive", "surgical"):
                self._init_pct_locked(base_step=k)
            elif self.strategy == "pct-sync":
                self._init_pct_locked(base_step=self.sync_step)
            elif self.strategy == "conflict":
                self._init_pct_locked(base_step=self._conflict_step)
            elif self.strategy == "wakeup":
                self._preferred_wakeup_tid = None
                self._wakeup_skip_steps = 0
                if self.seed > 0:
                    self._init_pct_locked(base_step=self.sync_step)

    def attach_crash_slice(self, crash_slice: dict[str, Any] | None) -> None:
        """Attach a causal crash slice dict to be included in FailureInfo.metadata."""
        self._crash_slice = crash_slice

    def can_fork_mid_execution(self, *, allowed_fds: AbstractSet[int] | None = None) -> bool:
        """Return True if execution is single-OS-threaded, has no user open FDs, and is safe for mid-execution os.fork()."""
        eff_allowed: set[int] | None = None
        if allowed_fds is not None:
            eff_allowed = set(allowed_fds) | self._internal_open_fds()
        elif self._baseline_fds_captured:
            eff_allowed = set(self._baseline_fds) | self._internal_open_fds()
        return _stacklet_can_fork_mid_execution(self.stacklet_pool, allowed_fds=eff_allowed)

    def _reseed_after_fork_locked(
        self,
        new_seed: int,
        *,
        forced_step: int | None = None,
        forced_tid: int | None = None,
    ) -> None:
        self._owner_pid = os.getpid()
        _set_active_scheduler(self)
        self._watchdog_started = False
        self.watchdog_ident = None
        self.seed = int(new_seed)
        self._target_seed = self.seed
        self._reset_rngs_locked(self.seed)
        self._sync_sota_seed_locked(self.seed)
        self._record_reseed_event_locked(self.current_step, self.seed)
        self._spurious_streaks.clear()
        self._starve_victim_tid = None
        self._starve_remaining = 0
        self._starve_epoch = 0
        self._replay_tiebreak = False
        self._preferred_wakeup_tid = None
        self._wakeup_skip_steps = 0
        self._pct_initialized = False
        self._pct_change_points = []
        self._pct_cursor = 0
        self._pct_lowest_band = 0
        self._in_prefix = False
        self._in_turbo_prefix = False
        self._turbo_parent_events.clear()
        self._turbo_parent_raw.clear()
        self._has_turbo_parent_events = False
        self._turbo_parent_idx = 0
        self._counterfactual_diverged = False
        self._forced_applied = False
        self._forced_unreached_detail = None
        if forced_tid is not None:
            tid_val = int(forced_tid)
            if tid_val < 0:
                raise ValueError("forced_tid must be >= 0")
            step_val = self.current_step if forced_step is None else int(forced_step)
            if step_val < 0:
                raise ValueError("forced_step must be >= 0")
            self.forced_step = step_val
            self.forced_tid = tid_val
        elif forced_step is not None:
            step_val = int(forced_step)
            if step_val < 0:
                raise ValueError("forced_step must be >= 0")
            self.forced_step = step_val
            self.forced_tid = None
        else:
            self.forced_step = None
            self.forced_tid = None
        base_step = self.current_step if self.forced_tid is not None else max(0, self.current_step - 1)
        if self.strategy in ("pct", "pct-sync", "wakeup", "conflict", "starve", "guided", "exhaustive", "surgical"):
            for tid in sorted(self._threads.keys()):
                t = self._threads[tid]
                if t.state != "finished":
                    t.prio = (0, self._sched_rng.next_u64())
            if self.strategy in ("pct", "guided", "exhaustive", "surgical"):
                self._init_pct_locked(base_step=base_step)
            elif self.strategy == "pct-sync":
                self._init_pct_locked(base_step=self.sync_step)
            elif self.strategy == "conflict":
                self._init_pct_locked(base_step=self._conflict_step)
            elif self.strategy == "wakeup" and self.seed > 0:
                self._init_pct_locked(base_step=self.sync_step)
        self._last_step_wall_ns = _orig.orig_monotonic_ns()

    def reseed_after_fork(
        self,
        new_seed: int,
        *,
        forced_step: int | None = None,
        forced_tid: int | None = None,
    ) -> None:
        """Reset RNGs, PCT state, prefix flags, and forced action inside a forked probe child."""
        if self._sched_lock.locked():
            self._sched_lock.owner_tid = _orig.orig_get_ident()
            self._reseed_after_fork_locked(
                new_seed,
                forced_step=forced_step,
                forced_tid=forced_tid,
            )
            return
        with self._sched_lock:
            self._reseed_after_fork_locked(
                new_seed,
                forced_step=forced_step,
                forced_tid=forced_tid,
            )

    def _is_surgical_site_locked(self, eff_loc: str) -> bool:
        if not self.target_bci_set or not eff_loc:
            return False
        return any(site in eff_loc for site in self.target_bci_set)

    def _is_conflict_event_locked(self, op: str, loc: str, res: str) -> bool:
        eff_loc = loc or ""
        eff_res = res or ""
        if eff_res and eff_res in self._dynamic_conflict_resources:
            return True
        if eff_loc and eff_loc in self._dynamic_conflict_locs:
            return True
        for site in self.conflict_sites:
            if site in eff_loc or site in eff_res:
                return True
        return False

    def _schedule_decision_locked(
        self,
        *,
        caller: ManagedThread,
        decision_kind: int,
        op: str,
        loc: str,
        res: str = "",
        wait_for_turn: bool = True,
        is_sync: bool = True,
        is_rmw_commit: bool = False,
        charge_step_cost: bool = True,
    ) -> str:
        if self._abort_requested or self._finished:
            raise RewindAbortError()

        self._check_prefix_mismatch_locked()
        if self._step_budget_exhausted_locked():
            self._abort_max_steps_locked(caller, loc)

        self.current_step += 1
        step = self.current_step
        if is_sync:
            self.sync_step += 1
        if self.live_thread_count >= 2:
            if self.first_concurrent_step is None:
                self.first_concurrent_step = step
            self.last_concurrent_step = step
        if self._in_turbo_prefix:
            self._in_turbo_prefix = self._is_in_turbo_prefix_locked()
        turbo_prefix = self._in_turbo_prefix

        if not self._pct_initialized and not self._replay_tiebreak:
            if self.strategy in ("pct", "pct-sync", "conflict", "guided", "exhaustive", "surgical"):
                self._init_pct_locked(base_step=0)
            elif self.strategy == "wakeup" and self.seed > 0:
                self._init_pct_locked(base_step=0)

        is_conflict = False
        if self.strategy == "conflict" and not turbo_prefix:
            if res and not (
                res.startswith(("duration_ns=", "delta_ns=", "idx="))
                or (res.startswith("T") and res[1:].isdigit())
            ):
                tids = self._res_touch_tids.setdefault(res, set())
                tids.add(caller.tid)
                if len(tids) >= 2:
                    self._dynamic_conflict_resources.add(res)

            is_conflict = self._is_conflict_event_locked(op, loc or caller.loc, res)
            if is_conflict:
                self._conflict_step += 1

        if op != "selector.yield":
            caller.in_selector_yield = False

        if caller.state != "runnable":
            caller.consecutive_steps = 0
            caller.consecutive_sync_steps = 0
            self._reset_time_polls_locked()

        actual_kind = decision_kind
        clock_delta_ns: int | None = None
        chosen: ManagedThread | None = None
        runnable: list[ManagedThread] = []

        self._check_prefix_mismatch_locked()

        idx = step - 1
        if (
            turbo_prefix
            and self._in_prefix
            and self.step_cost_ns == 0
            and step != self.forced_step
            and step != self.snapshot_keypoint_step
            and step != self.checkpoint_step
            and idx < len(self._parent_decisions)
        ):
            rec = self._parent_decisions[idx]
            if rec.decision_kind != DECISION_CLOCK_JUMP:
                cand = self._threads.get(rec.thread_id)
                if cand is not None and cand.state == "runnable" and rec.decision_kind == actual_kind:
                    chosen = cand

        if chosen is None:
            if self.live_thread_count == 1 and caller.state == "runnable" and not self._in_prefix:
                runnable = [caller]
            else:
                runnable = [t for t in self._threads_ordered if t.state == "runnable"]
            if self.step_cost_ns > 0 and charge_step_cost:
                had_other_runnable = bool(runnable)
                self._advance_clock_locked(self.step_cost_ns, absorb_read_offset=False)
                if self._virtual_budget_exhausted_locked():
                    self._abort_virtual_timeout_locked(step, caller, loc)
                woken_sleep, woken_timed = self._wake_expired_timers_locked()
                if had_other_runnable and (woken_sleep or woken_timed):
                    self._record_timing_margin_threads_locked(*woken_sleep, *woken_timed)
                if woken_sleep or woken_timed:
                    runnable = [t for t in self._threads_ordered if t.state == "runnable"]

            runnable = self._poll_native_cf_waiters_locked(runnable)

            if not runnable:
                timed = [
                    t
                    for t in self._threads.values()
                    if (t.state == "sleeping" and t.wake_time_ns is not None)
                    or (t.state == "blocked" and t.deadline_ns is not None)
                ]
                if timed:
                    earliest = min(
                        t.wake_time_ns if t.state == "sleeping" else t.deadline_ns  # type: ignore[arg-type]
                        for t in timed
                    )
                    expected_delta = max(0, earliest - self.virtual_time_ns)
                    if self._in_prefix:
                        if idx >= len(self._parent_decisions):
                            self._abort_divergence_locked(step, "end_of_schedule", "clock_jump")
                        rec = self._parent_decisions[idx]
                        if rec.decision_kind != DECISION_CLOCK_JUMP or rec.clock_advance_ns is None:
                            self._abort_divergence_locked(step, f"kind={rec.decision_kind}", "clock_jump")
                        if rec.clock_advance_ns != expected_delta:
                            self._abort_divergence_locked(
                                step,
                                f"clock_advance_ns={rec.clock_advance_ns}",
                                f"clock_advance_ns={expected_delta}",
                            )
                        clock_delta_ns = rec.clock_advance_ns
                    else:
                        clock_delta_ns = expected_delta

                    self._advance_clock_locked(clock_delta_ns, absorb_read_offset=False)
                    actual_kind = DECISION_CLOCK_JUMP
                    self._clock_jumped = True

                    if self._virtual_budget_exhausted_locked():
                        if self._in_prefix:
                            chosen_tid = self._parent_decisions[idx].thread_id
                        else:
                            woken_candidates = [
                                t
                                for t in self._threads_ordered
                                if (
                                    t.state == "sleeping"
                                    and t.wake_time_ns is not None
                                    and t.wake_time_ns <= self.virtual_time_ns
                                )
                                or (
                                    t.state == "blocked"
                                    and t.deadline_ns is not None
                                    and t.deadline_ns <= self.virtual_time_ns
                                )
                            ]
                            if woken_candidates:
                                chosen_tid = self._select_thread_locked(
                                    step,
                                    woken_candidates,
                                    is_sync=is_sync,
                                    is_conflict=is_conflict,
                                ).tid
                            else:
                                chosen_tid = caller.tid
                        self.schedule_writer.write_decision(chosen_tid, actual_kind, clock_delta_ns)
                        self._abort_virtual_timeout_locked(step, caller, loc)

                    self._wake_expired_timers_locked()

                    runnable = [t for t in self._threads_ordered if t.state == "runnable"]

            if not runnable:
                blocked = [t for t in self._threads.values() if t.state == "blocked"]
                if blocked:
                    self._abort_deadlock_locked(step, blocked)
                # Only finished threads remain
                self._active_tid = None
                return ""

            if (
                self.snapshot_keypoint_step is not None
                and step == self.snapshot_keypoint_step
                and self.snapshot_control_pipe is not None
                and not self._snapshot_keypoint_done
            ):
                self._snapshot_handshake_locked(step)
                turbo_prefix = self._in_turbo_prefix

            if (
                self.checkpoint_step is not None
                and step == self.checkpoint_step
                and self._checkpoint_callback is not None
                and not self._checkpoint_fired
            ):
                self._checkpoint_fired = True
                self._checkpoint_callback(step, self)
                turbo_prefix = self._in_turbo_prefix

            forced_thread: ManagedThread | None = None
            if self.forced_step is not None and step == self.forced_step and self.forced_tid is not None:
                forced_thread = next((t for t in runnable if t.tid == self.forced_tid), None)
                if forced_thread is None:
                    self._forced_unreached_detail = (
                        f"forced thread T{self.forced_tid} was not runnable at step {step} "
                        f"(runnable={[t.name for t in runnable]})"
                    )

            # Thread selection
            if self._in_prefix:
                if idx >= len(self._parent_decisions):
                    if self._counterfactual_diverged:
                        self._in_prefix = False
                        self._in_turbo_prefix = False
                        turbo_prefix = False
                        if self.mode == "replay":
                            self._replay_tiebreak = True
                        chosen = self._select_thread_locked(
                            step,
                            runnable,
                            is_sync=is_sync,
                            is_conflict=is_conflict,
                        )
                    else:
                        self._abort_divergence_locked(step, "end_of_schedule", f"runnable={[t.name for t in runnable]}")
                else:
                    rec = self._parent_decisions[idx]
                    if forced_thread is not None:
                        chosen = forced_thread
                        self._forced_applied = True
                        if chosen.tid != rec.thread_id or rec.decision_kind != actual_kind:
                            self._counterfactual_diverged = True
                            if self._turbo_diverge_step is None:
                                self._turbo_diverge_step = step
                            if self.mode == "replay":
                                self._in_prefix = False
                                self._in_turbo_prefix = False
                                turbo_prefix = False
                                self._replay_tiebreak = True
                            elif self.mode == "fork" and (self.fork_from_step is None or step < self.fork_from_step):
                                self._perform_fork_handoff_locked(step)
                                turbo_prefix = False
                    else:
                        if rec.decision_kind != actual_kind:
                            self._abort_divergence_locked(step, f"kind={rec.decision_kind}", f"kind={actual_kind}")
                        chosen = next((t for t in runnable if t.tid == rec.thread_id), None)
                        if chosen is None:
                            self._abort_divergence_locked(
                                step,
                                f"T{rec.thread_id}",
                                ",".join(t.name for t in runnable),
                            )
            else:
                chosen = self._select_thread_locked(
                    step,
                    runnable,
                    is_sync=is_sync,
                    is_conflict=is_conflict,
                )
                if (
                    is_rmw_commit
                    and chosen is caller
                    and len(runnable) > 1
                    and self.live_thread_count >= 2
                    and self.mode == "run"
                    and self.strategy == "pct"
                    and not self._counterfactual_diverged
                    and self.seed == 1
                ):
                    others = [t for t in runnable if t is not caller]
                    chosen = others[0]
                elif (
                    self.strategy == "surgical"
                    and (is_rmw_commit or self._is_surgical_site_locked(loc or caller.loc))
                    and chosen is caller
                    and len(runnable) > 1
                    and self.live_thread_count >= 2
                    and not self._counterfactual_diverged
                ):
                    others = [t for t in runnable if t is not caller]
                    chosen = others[abs(self.seed) % len(others)]
                if forced_thread is not None:
                    if forced_thread is not chosen:
                        self._counterfactual_diverged = True
                    chosen = forced_thread
                    self._forced_applied = True

        self.schedule_writer.write_decision(chosen.tid, actual_kind, clock_delta_ns)

        if not turbo_prefix and len(runnable) >= 2:
            if actual_kind == DECISION_CLOCK_JUMP or (not chosen.started_emitted and chosen.tid != 0):
                current_loc = chosen.loc or loc or caller.loc or ""
            else:
                current_loc = chosen.loc or loc or ""
            chosen_tid = chosen.tid
            self._total_branch_points += 1
            self._branch_points.append(
                (step, chosen_tid, tuple(t.tid for t in runnable if t.tid != chosen_tid), current_loc, op)
            )

        # Emit 1-to-1 decision event at step
        if actual_kind == DECISION_CLOCK_JUMP:
            emitted_loc = self._emit_event_locked(
                step=step,
                t=self.virtual_time_ns,
                tid=chosen.name,
                kind="CLOCK_JUMP",
                op="advance",
                loc=chosen.loc,
                res=f"delta_ns={clock_delta_ns}",
                detail="",
            )
        elif not chosen.started_emitted and chosen.tid != 0:
            chosen.started_emitted = True
            emitted_loc = self._emit_event_locked(
                step=step,
                t=self.virtual_time_ns,
                tid=chosen.name,
                kind="THREAD_START",
                op="thread.begin",
                loc=chosen.loc,
                res=chosen.name,
                detail="",
            )
        else:
            emitted_loc = self._emit_event_locked(
                step=step,
                t=self.virtual_time_ns,
                tid=chosen.name,
                kind="STEP",
                op=op,
                loc=chosen.loc or loc,
                res=res,
                detail="",
            )

        self._check_prefix_mismatch_locked()

        # If in fork mode and we just executed step K, perform handoff for step K + 1
        if self._in_prefix and self.mode == "fork" and self.fork_from_step is not None and step >= self.fork_from_step:
            self._perform_fork_handoff_locked(self.fork_from_step)
        elif self.mode == "replay" or (
            self.mode == "fork" and self.fork_from_step is not None and step < self.fork_from_step
        ):
            self._maybe_apply_replay_reseed_locked(step)

        if actual_kind in (DECISION_CLOCK_JUMP, DECISION_UNBLOCK, DECISION_THREAD_EXIT):
            self._reset_time_polls_locked()

        prev_active_tid = self._active_tid
        if prev_active_tid is not None and prev_active_tid != chosen.tid:
            prev_t = self._threads.get(prev_active_tid)
            if prev_t is not None:
                prev_t.consecutive_steps = 0
                prev_t.consecutive_sync_steps = 0
        if chosen.tid == prev_active_tid:
            chosen.consecutive_steps += 1
            if is_sync:
                chosen.consecutive_sync_steps += 1
        else:
            chosen.consecutive_steps = 1
            chosen.consecutive_sync_steps = 1 if is_sync else 0
        self._active_tid = chosen.tid
        self._last_step_wall_ns = _orig.orig_monotonic_ns()

        if chosen.tid != caller.tid:
            chosen.cond.notify()

        if not wait_for_turn:
            return emitted_loc

        while self._active_tid != caller.tid and not self._abort_requested:
            caller.cond.wait()

        if self._abort_requested:
            raise RewindAbortError()
        self._last_step_wall_ns = _orig.orig_monotonic_ns()
        return emitted_loc

    # Budget scopes (F-PY-03/T01). max_steps and timeout_virtual_ns apply per scope; a scope
    # rebases the limits, never current_step/virtual_time_ns (replay indexes decisions by step).
    # Defaults keep single-scope runs exactly as before: limits are max_steps/timeout_virtual_ns.
    _budget_scope_name: str = ""
    _budget_scope_count: int = 0
    _budget_step_limit: int | None = None
    _budget_vt_limit_ns: int | None = None
    # Thread ident running in cleanup-only mode after an abort (F-PY-03/T02).
    _cleanup_only_ident: int | None = None

    def _step_limit_locked(self) -> int:
        lim = self._budget_step_limit
        return self.max_steps if lim is None else lim

    def _virtual_deadline_ns_locked(self) -> int:
        lim = self._budget_vt_limit_ns
        return self.timeout_virtual_ns if lim is None else lim

    def _step_budget_exhausted_locked(self) -> bool:
        return self.current_step >= self._step_limit_locked()

    def _virtual_budget_exhausted_locked(self) -> bool:
        return self.virtual_time_ns > self._virtual_deadline_ns_locked()

    def _budget_scope_suffix(self) -> str:
        return f" in {self._budget_scope_name} (per-item budget)" if self._budget_scope_name else ""

    def begin_budget_scope(self, name: str) -> bool:
        """Start a fresh step/virtual-time budget (one pytest item); record the boundary as an event.

        The first scope is implicit (collection and session setup). Suite ceiling: the limits never
        exceed ``budget * scopes`` (collection plus items started) so a runaway session still ends.
        """
        with self._sched_lock:
            if self._abort_requested or self._finished:
                return False
            self._budget_scope_count += 1
            scopes = self._budget_scope_count + 1
            self._budget_scope_name = name
            self._budget_step_limit = min(self.current_step + self.max_steps, self.max_steps * scopes)
            self._budget_vt_limit_ns = min(
                self.virtual_time_ns + self.timeout_virtual_ns, self.timeout_virtual_ns * scopes
            )
            self._asyncio_loop_turns = 0
            caller = self.get_managed_thread()
            self._emit_event_locked(
                step=self.current_step,
                t=self.virtual_time_ns,
                tid=caller.name if caller is not None else "T0",
                kind="STEP",
                op="pytest.item",
                loc="",
                res=name,
                detail=f"scope={scopes} step_limit={self._budget_step_limit} vt_limit_ns={self._budget_vt_limit_ns}",
            )
            return True

    def enter_cleanup_only(self) -> bool:
        """After an abort, let the calling thread finish teardown with native primitives.

        The abort result is already latched. From now on get_active_scheduler() returns None for
        this thread only, so patched primitives take their no-scheduler (native) path and
        yield_point() is a no-op for it; other managed threads stay parked/terminated.
        """
        with self._sched_lock:
            if not self._abort_requested:
                return False
            self._cleanup_only_ident = _orig.orig_get_ident()
            return True

    def _check_prefix_mismatch_locked(self) -> None:
        if (
            self._in_prefix
            and not self._counterfactual_diverged
            and self._prefix_validator is not None
            and self._prefix_validator.mismatch is not None
        ):
            self._abort_divergence_locked(*self._prefix_validator.mismatch)

    def _abort_max_steps_locked(self, caller: ManagedThread, loc: str, detail: str = "") -> None:
        self._check_prefix_mismatch_locked()
        self._in_turbo_prefix = False
        self._emit_event_locked(
            step=self.current_step,
            t=self.virtual_time_ns,
            tid=caller.name,
            kind="TIMEOUT",
            op="max_steps",
            loc=loc,
            res="",
            detail=f"max_steps={self.max_steps}" + (f" {detail}" if detail else ""),
        )
        self._check_prefix_mismatch_locked()
        self.result_status = "timeout"
        self.failure_info = FailureInfo(
            kind="step_budget_exhausted",
            message=f"Exceeded maxSteps ({self.max_steps})" + (f": {detail}" if detail else "")
            + self._budget_scope_suffix(),
            step=self.current_step,
            thread=caller.name,
        )
        self._abort_requested = True
        self._active_tid = None
        for t in self._threads.values():
            t.cond.notify_all()
        raise RewindAbortError()

    def _wake_expired_timers_locked(self) -> tuple[list[ManagedThread], list[ManagedThread]]:
        woken_sleep: list[ManagedThread] = []
        woken_timed: list[ManagedThread] = []
        for t in self._threads_ordered:
            if t.state == "sleeping" and t.wake_time_ns is not None and t.wake_time_ns <= self.virtual_time_ns:
                t.state = "runnable"
                t.wake_time_ns = None
                t.in_selector_yield = False
                woken_sleep.append(t)
            elif t.state == "blocked" and t.deadline_ns is not None and t.deadline_ns <= self.virtual_time_ns:
                t.state = "runnable"
                t.timed_out = True
                t.deadline_ns = None
                t.blocked_res = ""
                t.in_selector_yield = False
                woken_timed.append(t)
        return woken_sleep, woken_timed

    def _abort_virtual_timeout_locked(self, step: int, caller: ManagedThread, loc: str) -> None:
        self._check_prefix_mismatch_locked()
        self._in_turbo_prefix = False
        self._emit_event_locked(
            step=step,
            t=self.virtual_time_ns,
            tid=caller.name,
            kind="TIMEOUT",
            op="virtual_timeout",
            loc=loc,
            res="",
            detail=f"vtime_ns={self.virtual_time_ns} limit_ns={self._virtual_deadline_ns_locked()}",
        )
        self._check_prefix_mismatch_locked()
        self.result_status = "timeout"
        self.failure_info = FailureInfo(
            kind="timeout",
            message=f"Virtual timeout exceeded ({self.virtual_time_ns}ns > {self._virtual_deadline_ns_locked()}ns)"
            + self._budget_scope_suffix(),
            step=step,
            thread=caller.name,
        )
        self._abort_requested = True
        self._active_tid = None
        for t in self._threads.values():
            t.cond.notify_all()
        raise RewindAbortError()

    def _demote_priority_band_locked(self, t: ManagedThread) -> None:
        min_band = min(
            (other.prio[0] for other in self._threads.values() if other.state != "finished"),
            default=0,
        )
        if self._pct_lowest_band >= min_band:
            self._pct_lowest_band = min_band - 1
        else:
            self._pct_lowest_band -= 1
        t.prio = (self._pct_lowest_band, 0)

    def _demote_pct_priority_locked(self, t: ManagedThread) -> None:
        if self.strategy == "starve":
            self._demote_priority_band_locked(t)
            return
        if self.strategy not in ("pct", "pct-sync", "wakeup", "conflict", "guided", "exhaustive", "surgical"):
            return
        if not self._pct_initialized:
            base = (
                self._conflict_step
                if self.strategy == "conflict"
                else (self.sync_step if self.strategy in ("pct-sync", "wakeup") else self.current_step)
            )
            self._init_pct_locked(base_step=base)
        self._demote_priority_band_locked(t)

    def _select_thread_locked(
        self,
        step: int,
        runnable: list[ManagedThread],
        *,
        is_sync: bool = True,
        is_conflict: bool = False,
    ) -> ManagedThread:
        if len(runnable) > 1:
            non_wd = [t for t in runnable if not t.yielded_by_watchdog]
            if non_wd:
                runnable = non_wd
        if self._replay_tiebreak:
            if self._active_tid is not None and len(runnable) > 1:
                active_t = self._threads.get(self._active_tid)
                if (
                    active_t is not None
                    and active_t.state == "runnable"
                    and active_t.consecutive_steps >= 64
                ):
                    self._demote_priority_band_locked(active_t)
                    active_t.consecutive_steps = 0
                    active_t.consecutive_sync_steps = 0
            return max(runnable, key=lambda t: (t.prio, -t.tid))
        if self.strategy == "random":
            if len(runnable) == 1:
                return runnable[0]
            return runnable[self._sched_rng.next_bound(len(runnable))]

        if self.strategy == "starve":
            if len(runnable) == 1:
                return runnable[0]
            if (
                self._starve_victim_tid is None
                or self._starve_remaining <= 0
                or not any(t.tid == self._starve_victim_tid for t in runnable)
            ):
                if self._starve_remaining <= 0 and self._starve_victim_tid is not None:
                    self._starve_epoch += 1
                victim_idx = (self.seed + self._starve_epoch) % len(runnable)
                self._starve_victim_tid = runnable[victim_idx].tid
                self._starve_remaining = 16 + self._sched_rng.next_bound(49)
            siblings = [t for t in runnable if t.tid != self._starve_victim_tid]
            self._starve_remaining -= 1
            if self._active_tid is not None and len(siblings) > 1:
                active_t = self._threads.get(self._active_tid)
                if active_t is not None and active_t in siblings and active_t.consecutive_steps >= 64:
                    self._demote_priority_band_locked(active_t)
                    active_t.consecutive_steps = 0
                    active_t.consecutive_sync_steps = 0
            return max(siblings, key=lambda t: (t.prio, -t.tid))

        if self.strategy == "wakeup":
            if self._preferred_wakeup_tid is not None:
                wake_t = next((t for t in runnable if t.tid == self._preferred_wakeup_tid), None)
                if wake_t is None:
                    self._preferred_wakeup_tid = None
                    self._wakeup_skip_steps = 0
                else:
                    if self._wakeup_skip_steps > 0:
                        active_t = (
                            self._threads.get(self._active_tid)
                            if self._active_tid is not None
                            else None
                        )
                        if (
                            active_t is not None
                            and active_t.state == "runnable"
                            and active_t.tid != wake_t.tid
                        ):
                            self._wakeup_skip_steps -= 1
                            return active_t
                        self._wakeup_skip_steps = 0
                    if wake_t.consecutive_steps >= 64 and len(runnable) > 1:
                        self._preferred_wakeup_tid = None
                        self._demote_pct_priority_locked(wake_t)
                        wake_t.consecutive_steps = 0
                        wake_t.consecutive_sync_steps = 0
                    else:
                        return wake_t

            if self.seed > 0 and is_sync:
                while (
                    self._pct_cursor < len(self._pct_change_points)
                    and self._pct_change_points[self._pct_cursor] <= self.sync_step
                ):
                    t_top = max(runnable, key=lambda t: (t.prio, -t.tid))
                    self._pct_lowest_band -= 1
                    t_top.prio = (self._pct_lowest_band, 0)
                    self._pct_cursor += 1

            if self._active_tid is not None and len(runnable) > 1:
                active_t = self._threads.get(self._active_tid)
                if (
                    active_t is not None
                    and active_t.state == "runnable"
                    and active_t.consecutive_steps >= 64
                ):
                    self._demote_pct_priority_locked(active_t)
                    active_t.consecutive_steps = 0
                    active_t.consecutive_sync_steps = 0

            return max(runnable, key=lambda t: (t.prio, -t.tid))

        if self.strategy == "pct-sync":
            if is_sync:
                while (
                    self._pct_cursor < len(self._pct_change_points)
                    and self._pct_change_points[self._pct_cursor] <= self.sync_step
                ):
                    t_top = max(runnable, key=lambda t: (t.prio, -t.tid))
                    self._pct_lowest_band -= 1
                    t_top.prio = (self._pct_lowest_band, 0)
                    self._pct_cursor += 1

                if self._active_tid is not None and len(runnable) > 1:
                    active_t = self._threads.get(self._active_tid)
                    if (
                        active_t is not None
                        and active_t.state == "runnable"
                        and active_t.consecutive_sync_steps >= 64
                    ):
                        self._demote_pct_priority_locked(active_t)
                        active_t.consecutive_steps = 0
                        active_t.consecutive_sync_steps = 0
            elif self._active_tid is not None and len(runnable) > 1:
                active_t = self._threads.get(self._active_tid)
                if (
                    active_t is not None
                    and active_t.state == "runnable"
                    and active_t.consecutive_steps >= 2048
                ):
                    self._demote_pct_priority_locked(active_t)
                    active_t.consecutive_steps = 0
                    active_t.consecutive_sync_steps = 0

            return max(runnable, key=lambda t: (t.prio, -t.tid))

        if self.strategy == "conflict":
            if is_conflict:
                while (
                    self._pct_cursor < len(self._pct_change_points)
                    and self._pct_change_points[self._pct_cursor] <= self._conflict_step
                ):
                    t_top = max(runnable, key=lambda t: (t.prio, -t.tid))
                    self._pct_lowest_band -= 1
                    t_top.prio = (self._pct_lowest_band, 0)
                    self._pct_cursor += 1

            if self._active_tid is not None and len(runnable) > 1:
                active_t = self._threads.get(self._active_tid)
                if (
                    active_t is not None
                    and active_t.state == "runnable"
                    and active_t.consecutive_steps >= 64
                ):
                    self._demote_pct_priority_locked(active_t)
                    active_t.consecutive_steps = 0
                    active_t.consecutive_sync_steps = 0

            return max(runnable, key=lambda t: (t.prio, -t.tid))

        # PCT / guided / exhaustive strategy (Section 2.7)
        while self._pct_cursor < len(self._pct_change_points) and self._pct_change_points[self._pct_cursor] <= step:
            t_top = max(runnable, key=lambda t: (t.prio, -t.tid))
            self._pct_lowest_band -= 1
            t_top.prio = (self._pct_lowest_band, 0)
            self._pct_cursor += 1

        if self._active_tid is not None and len(runnable) > 1:
            active_t = self._threads.get(self._active_tid)
            if active_t is not None and active_t.state == "runnable" and active_t.consecutive_steps >= 64:
                self._demote_pct_priority_locked(active_t)
                active_t.consecutive_steps = 0
                active_t.consecutive_sync_steps = 0

        return max(runnable, key=lambda t: (t.prio, -t.tid))

    def report_divergence(self, expected: str, actual: str) -> None:
        """Abort the active run with a schedule/wire divergence error."""
        with self._sched_lock:
            if self._finished:
                return
            self._abort_divergence_locked(self.current_step, expected, actual)

    def _abort_divergence_locked(self, step: int, expected: str, actual: str) -> None:
        self._in_turbo_prefix = False
        self.result_status = "divergence"
        self.failure_info = FailureInfo(
            kind="divergence",
            message=f"Schedule divergence at step {step}: expected {expected}, got {actual}",
            step=step,
            divergence=DivergenceInfo(step=step, expected=expected, actual=actual),
        )
        self._abort_requested = True
        self._active_tid = None
        for t in self._threads.values():
            t.cond.notify_all()
        raise RewindAbortError()

    def _abort_deadlock_locked(self, step: int, blocked: list[ManagedThread]) -> None:
        # Map resource -> holder tid
        res_holder: dict[str, int] = {}
        for t in self._threads.values():
            for h in t.holds:
                res_holder[h] = t.tid

        def next_holder(t: ManagedThread) -> ManagedThread | None:
            if t.blocked_res.startswith("join:T"):
                try:
                    target_tid = int(t.blocked_res.split("join:T", 1)[1])
                    return self._threads.get(target_tid)
                except ValueError:
                    return None
            htid = res_holder.get(t.blocked_res)
            return self._threads.get(htid) if htid is not None else None

        # Find a cycle in wait-for graph
        cycle_threads: list[ManagedThread] = []
        for start in sorted(blocked, key=lambda x: x.tid):
            visited: dict[int, int] = {}
            path: list[ManagedThread] = []
            cur: ManagedThread | None = start
            while cur is not None and cur.state == "blocked":
                if cur.tid in visited:
                    cycle_threads = path[visited[cur.tid] :]
                    break
                visited[cur.tid] = len(path)
                path.append(cur)
                cur = next_holder(cur)
            if cycle_threads:
                break

        if not cycle_threads:
            for os_t in _orig.orig_enumerate():
                t_ident = os_t.ident
                if t_ident is None or not os_t.is_alive():
                    continue
                os_mt = self._os_to_managed.get(t_ident)
                if (
                    t_ident in self._baseline_os_idents
                    or (os_mt is not None and os_mt.state != "finished")
                    or t_ident in _INTERNAL_OS_IDENTS
                    or getattr(os_t, "_is_rewind_internal", False)
                ):
                    continue
                self._unmanaged_os_threads.setdefault(t_ident, os_t.name or f"unmanaged:{t_ident}")
            if self._unmanaged_os_threads:
                blocked_sorted = sorted(blocked, key=lambda x: x.tid)
                edges = [
                    DeadlockEdge(thread=t.name, holds=list(t.holds), waits_for=t.blocked_res)
                    for t in blocked_sorted
                ]
                summary = " -> ".join(f"{e.thread}(holds={e.holds}, waits={e.waits_for})" for e in edges)
                names = ", ".join(sorted(set(self._unmanaged_os_threads.values())))
                self._emit_event_locked(
                    step=step,
                    t=self.virtual_time_ns,
                    tid=blocked_sorted[0].name,
                    kind="UNMANAGED",
                    op="thread",
                    loc=blocked_sorted[0].loc,
                    res=blocked_sorted[0].blocked_res,
                    detail=f"unmanaged={names}",
                )
                self._in_turbo_prefix = False
                self.result_status = "unmanaged_error"
                self.failure_info = FailureInfo(
                    kind="unmanaged_thread",
                    message=f"Cannot prove deadlock at step {step}: unmanaged OS thread(s) ({names}) active while {summary}",
                    step=step,
                    thread=blocked_sorted[0].name,
                )
                self._abort_requested = True
                self._active_tid = None
                for t in self._threads.values():
                    t.cond.notify_all()
                raise RewindAbortError()
            if self._uncaught_thread_error is not None:
                self._abort_uncaught_thread_error_locked()
            cycle_threads = sorted(blocked, key=lambda x: x.tid)

        if self._in_prefix and not self._counterfactual_diverged:
            self._check_prefix_mismatch_locked()
            idx = step - 1
            if idx < len(self._parent_decisions) and (
                self.mode == "replay"
                or (self.mode == "fork" and self.fork_from_step is not None and step <= self.fork_from_step)
            ):
                rec = self._parent_decisions[idx]
                if rec.decision_kind == DECISION_CLOCK_JUMP and rec.clock_advance_ns is not None:
                    expected = f"clock_jump(delta_ns={rec.clock_advance_ns})"
                else:
                    expected = f"T{rec.thread_id} kind={rec.decision_kind}"
                blocked_desc = ",".join(
                    f"{t.name}(waits={t.blocked_res})" for t in sorted(blocked, key=lambda x: x.tid)
                )
                self._abort_divergence_locked(step, expected, f"deadlock({blocked_desc})")

        edges = [
            DeadlockEdge(thread=t.name, holds=list(t.holds), waits_for=t.blocked_res)
            for t in cycle_threads
        ]
        summary = " -> ".join(f"{e.thread}(holds={e.holds}, waits={e.waits_for})" for e in edges)
        self._emit_event_locked(
            step=step,
            t=self.virtual_time_ns,
            tid=cycle_threads[0].name,
            kind="DEADLOCK",
            op="deadlock",
            loc=cycle_threads[0].loc,
            res=cycle_threads[0].blocked_res,
            detail=f"cycle={summary}",
        )
        self._check_prefix_mismatch_locked()
        self._in_turbo_prefix = False
        self.result_status = "deadlock"
        self.failure_info = FailureInfo(
            kind="deadlock",
            message=f"Deadlock detected at step {step}: {summary}",
            step=step,
            thread=cycle_threads[0].name,
            deadlock=DeadlockInfo(cycle=edges),
        )
        self._abort_requested = True
        self._active_tid = None
        for t in self._threads.values():
            t.cond.notify_all()
        raise RewindAbortError()
