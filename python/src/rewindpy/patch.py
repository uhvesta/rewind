"""Cooperative & deterministic monkey-patches for threading, queue, concurrent.futures, time, random, uuid, secrets."""

from __future__ import annotations

import _thread
import asyncio
import concurrent.futures.process
import functools
import ssl
import asyncio.base_events
import asyncio.events
import asyncio.futures
import asyncio.locks
import asyncio.queues
import asyncio.runners
import asyncio.tasks
import base64
import builtins
import collections
import collections.abc
import concurrent.futures
import concurrent.futures._base
import concurrent.futures.thread
import contextlib
import contextvars
import datetime
import errno
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX
    fcntl = None  # type: ignore[assignment]
import gc
import glob
import hashlib
import heapq
import importlib.util
import inspect
import io
import math
import multiprocessing.connection as mp_connection
import multiprocessing.pool as mp_pool
import multiprocessing.process as mp_process
import multiprocessing.queues as mp_queues
import multiprocessing.util as mp_util
import operator
import os
import pathlib
import queue
import random
import secrets
import select
import selectors
import socket
import stat
import subprocess
import sys
import sysconfig
import tempfile
import threading
import time
import types
import uuid
import warnings
import weakref
from typing import Any, Callable, Iterable, Iterator

from . import _orig
from .capsule_v2 import WireDirection, WireProtocol, get_active_capsule_recorder
from .detectors_sota import (
    SqlRowShuffler,
    deterministic_uuid7,
    get_active_async_detectors,
    get_active_dns_chaos,
    get_active_fs_case_detector,
    get_active_fs_chaos,
    get_active_wal_detector,
    get_active_wire_controller,
    get_sota_config,
    is_sota_enabled,
    validate_recv_into_args,
)
from .protocol import normalize_loc
from .scheduler import (
    _UNREADABLE_ATTR_SENTINEL,
    _UNSET_SLOT_SENTINEL,
    ManagedThread,
    RewindAbortError,
    _InternalCfWaiterCallback,
    _extract_instance_attrs,
    _safe_attr_key_str,
    get_active_scheduler,
    is_internal_cf_waiter,
    register_internal_os_thread,
    register_tracked_child_pid,
    unregister_internal_os_thread,
    unregister_tracked_child_pid,
)

_PATCHED = False
_PATCHED_DATE = False
_PATCHED_DATETIME = False
_IN_CREATE_CONNECTION: set[int] = set()
_IN_HERMETIC_FS_HOOK: set[int] = set()
_IN_MANIFEST_HOOK: set[int] = set()
_IN_ENV_HOOK: set[int] = set()
_IN_ENTROPY_HOOK: set[int] = set()
_IN_COLLECTION_HOOK: set[int] = set()
_IN_ASYNCIO_SLEEP_HOOK: set[int] = set()
_IN_MAKE_SELF_PIPE: set[int] = set()
_SHIELDED_TASKS: weakref.WeakSet[Any] = weakref.WeakSet()
_IN_REAL_WAIT_THREADS: dict[int, int] = {}
_REAL_WAIT_DEADLINES: dict[int, list[tuple[Any, float | None]]] = {}
_EVENT_FALLBACK_LOCK = _orig.orig_Lock()
_MP_POOL_INIT_LOCK = _orig.orig_Lock()
_TRACKED_FD_LOCK = _orig.orig_Lock()
_TRACKED_OPEN_FD_PATHS: dict[int, str] = {}
_INTERNAL_WIRE_SOCKETS_LOCK = _orig.orig_Lock()
_INTERNAL_WIRE_SOCKETS: dict[int, Any] = {}
_LISTENING_SOCKETS_LOCK = _orig.orig_Lock()
_LISTENING_SOCKETS: dict[int, Any] = {}
_CONNECTED_ENDPOINT_SOCKETS_LOCK = _orig.orig_Lock()
_CONNECTED_ENDPOINT_SOCKETS: dict[int, Any] = {}
_PRIO_HB_LOCK = _orig.orig_Lock()
_TRACKED_PRIO_HB_QUEUES: dict[int, weakref.ref[Any]] = {}
_AT_FDCWD: int | None = getattr(os, "AT_FDCWD", None)
_WALL_CLOCK_IDS: frozenset[int] = frozenset(
    val
    for name in ("CLOCK_REALTIME", "CLOCK_REALTIME_COARSE", "CLOCK_REALTIME_ALARM", "CLOCK_TAI")
    for val in (getattr(time, name, None),)
    if isinstance(val, int)
)
_MONOTONIC_CLOCK_IDS: frozenset[int] = frozenset(
    val
    for name in (
        "CLOCK_MONOTONIC",
        "CLOCK_MONOTONIC_RAW",
        "CLOCK_MONOTONIC_RAW_APPROX",
        "CLOCK_MONOTONIC_COARSE",
        "CLOCK_BOOTTIME",
        "CLOCK_BOOTTIME_ALARM",
        "CLOCK_UPTIME",
        "CLOCK_UPTIME_RAW",
        "CLOCK_UPTIME_RAW_APPROX",
    )
    for val in (getattr(time, name, None),)
    if isinstance(val, int)
)
_ZERO_DELAY_TIMER_REFS: dict[int, weakref.ref[Any]] = {}
_SENTINEL = object()
_SAVED_TEMPFILE_NAME_SEQUENCE: Any = _SENTINEL
_SAVED_UUID_LAST_TIMESTAMP: Any = _SENTINEL
_UUID1_LOCK = _orig.orig_Lock()
_ORIG_UUID7 = getattr(uuid, "uuid7", None)
_ORIG_RANDOM_SEED = _orig.orig_Random.seed
_ORIG_RANDOM_URANDOM = getattr(random, "_urandom", None)
_ORIG_SECRETS_RANDBITS = getattr(secrets, "randbits", None)
_ORIG_SOCKET_SEND = socket.socket.send
_ORIG_SOCKET_SENDALL = socket.socket.sendall
_ORIG_SOCKET_GETADDRINFO = socket.getaddrinfo
_ORIG_OS_WRITE = os.write
_SOTA_FS_INTERNAL_PREFIXES = (
    "rewindpy",
    "_pytest",
    "pytest",
    "pluggy",
    "importlib",
    "_frozen_importlib",
    "_frozen_importlib_external",
)
_FS_INTERNAL_SKIP_PREFIXES = (
    "importlib",
    "_frozen_importlib",
    "pkgutil",
    "zipimport",
    "_pytest",
    "pytest",
    "pluggy",
)
_FS_WRAPPER_MODULES = ("pathlib", "glob", "os", "posixpath", "ntpath", "genericpath")
_HERMETIC_INTERNAL_SKIP_PREFIXES = (
    "importlib",
    "_frozen_importlib",
    "zipimport",
    "pkgutil",
    "linecache",
    "traceback",
    "warnings",
    "logging",
    "_pytest",
    "pytest",
    "pluggy",
    "zoneinfo",
    "ssl",
    "locale",
    "encodings",
    "site",
    "sysconfig",
)
_HERMETIC_WRAPPER_MODULES = (
    "pathlib",
    "shutil",
    "io",
    "_io",
    "codecs",
    "json",
    "os",
    "posixpath",
    "ntpath",
    "genericpath",
)
_MANIFEST_INTERNAL_SKIP_PREFIXES = (
    "rewindpy",
    "_pytest",
    "pytest",
    "pluggy",
    "importlib",
    "_frozen_importlib",
    "pkgutil",
    "zipimport",
    "linecache",
    "traceback",
    "warnings",
    "logging",
    "encodings",
    "zoneinfo",
    "locale",
    "site",
    "sysconfig",
    "tempfile",
    "queue",
    "threading",
    "concurrent",
    "asyncio.base_events",
)
_STDLIB_DIRS = tuple(
    os.path.abspath(p)
    for p in (sysconfig.get_path("stdlib"), sysconfig.get_path("platstdlib"))
    if p
)
_STDLIB_CHECK_DIRS = tuple(
    dict.fromkeys(
        p
        for raw in (sysconfig.get_path("stdlib"), sysconfig.get_path("platstdlib"))
        if raw
        for p in (os.path.abspath(raw), os.path.realpath(raw))
    )
)
_IGNORED_TLS_MOD_PREFIXES = (
    "rewindpy",
    "_pytest",
    "pytest",
    "pluggy",
    "logging",
    "decimal",
    "fractions",
    "warnings",
    "asyncio",
    "concurrent",
)


def _snapshot_contextvars() -> dict[Any, Any]:
    ctx = contextvars.copy_context()
    return {var: val for var, val in ctx.items()}


def _snapshot_thread_locals() -> dict[int, tuple[Any, str, dict[str, Any]]]:
    snap: dict[int, tuple[Any, str, dict[str, Any]]] = {}
    for o in gc.get_objects():
        if not isinstance(o, _orig.orig_local):
            continue
        cls = type(o)
        mod = getattr(cls, "__module__", "") or ""
        if any(mod == p or mod.startswith(p + ".") for p in _IGNORED_TLS_MOD_PREFIXES):
            continue
        try:
            d = dict(o.__dict__)
        except Exception:
            continue
        if d:
            snap[id(o)] = (o, cls.__name__, d)
    return snap


_CALLER_LOC_CACHE_LIMIT = 16384
_STDLIB_FILE_CACHE: dict[str, bool] = {}


def _get_frame_at_depth(depth: int) -> Any:
    if hasattr(sys, "_getframe"):
        try:
            return sys._getframe(depth)
        except ValueError:
            return None
    frame = inspect.currentframe()
    for _ in range(depth):
        if frame is None:
            return None
        frame = frame.f_back
    return frame


def _is_stdlib_filename(fn: str) -> bool:
    if not fn or fn.startswith("<"):
        return False
    cached = _STDLIB_FILE_CACHE.get(fn)
    if cached is not None:
        return cached
    abs_fn = _orig.safe_abspath(fn)
    res = any(abs_fn == d or abs_fn.startswith(d + os.sep) for d in _STDLIB_DIRS)
    if len(_STDLIB_FILE_CACHE) < 4096:
        _STDLIB_FILE_CACHE[fn] = res
    return res


def _cached_frame_loc(sched: Any, frame: Any, *, is_external: bool) -> str:
    code = frame.f_code
    lineno = frame.f_lineno
    cache = getattr(sched, "_caller_loc_cache", None) if sched is not None else None
    # Key on co_filename rather than CodeType so structurally equal codes across files never collide.
    key = (code.co_filename, lineno, is_external)
    if cache is not None:
        cached = cache.get(key)
        if cached is not None:
            return cached
    loc = normalize_loc(code.co_filename, lineno, getattr(sched, "project_root", None))
    if cache is not None and len(cache) < _CALLER_LOC_CACHE_LIMIT:
        cache[key] = loc
    return loc


def _caller_loc(sched: Any, depth: int = 2) -> str:
    if (
        sched is not None
        and getattr(sched, "_in_turbo_prefix", False)
        and getattr(sched, "_has_turbo_parent_events", False)
    ):
        return ""
    frame: Any = None
    try:
        frame = _get_frame_at_depth(depth + 1)
        while frame is not None:
            fn = frame.f_code.co_filename
            if "rewindpy" not in fn:
                return _cached_frame_loc(sched, frame, is_external=False)
            frame = frame.f_back
    except Exception:
        pass
    finally:
        frame = None
    return ""


def _external_caller_loc(sched: Any, depth: int = 2) -> str:
    if (
        sched is not None
        and getattr(sched, "_in_turbo_prefix", False)
        and getattr(sched, "_has_turbo_parent_events", False)
    ):
        return ""
    frame: Any = None
    fallback_frame: Any = None
    try:
        frame = _get_frame_at_depth(depth + 1)
        while frame is not None:
            fn = frame.f_code.co_filename
            if "rewindpy" not in fn:
                if fallback_frame is None:
                    fallback_frame = frame
                if not _is_stdlib_filename(fn):
                    return _cached_frame_loc(sched, frame, is_external=True)
            frame = frame.f_back
        if fallback_frame is not None:
            return _cached_frame_loc(sched, fallback_frame, is_external=True)
    except Exception:
        pass
    finally:
        frame = None
        fallback_frame = None
    return ""


# ----------------------------------------------------------------------
# Cooperative Threading Primitives
# ----------------------------------------------------------------------


class RewindThread:
    """Cooperative replacement for threading.Thread."""

    def __init__(
        self,
        group: Any = None,
        target: Callable[..., Any] | None = None,
        name: str | None = None,
        args: tuple[Any, ...] = (),
        kwargs: dict[str, Any] | None = None,
        *,
        daemon: bool | None = None,
        context: contextvars.Context | None = None,
    ) -> None:
        if group is not None:
            raise AssertionError("group argument must be None for now")
        self._target = target
        self._args = tuple(args)
        self._kwargs = dict(kwargs) if kwargs is not None else {}
        self._name = str(name) if name is not None else "Thread-rewind"
        self._daemon = (
            bool(daemon)
            if daemon is not None
            else bool(threading.current_thread().daemon)
        )
        self._context: contextvars.Context | None = context
        self._managed: ManagedThread | None = None
        self._orig_thread: _orig.orig_Thread | None = None
        self._rewind_started = False
        self._started = _orig.orig_Event()
        sched = get_active_scheduler()
        self._rewind_hash = sched.next_thread_hash_id() if sched is not None else id(self)

    def __hash__(self) -> int:
        return self._rewind_hash

    @property
    def name(self) -> str:
        return self._name

    @name.setter
    def name(self, value: str) -> None:
        self._name = str(value)
        if self._orig_thread is not None:
            self._orig_thread.name = self._name

    def getName(self) -> str:
        return self.name

    def setName(self, name: str) -> None:
        self.name = name

    @property
    def daemon(self) -> bool:
        return self._daemon

    @daemon.setter
    def daemon(self, value: bool) -> None:
        if self._rewind_started:
            raise RuntimeError("cannot set daemon status of active thread")
        self._daemon = bool(value)

    def isDaemon(self) -> bool:
        return self.daemon

    def setDaemon(self, daemonic: bool) -> None:
        self.daemon = daemonic

    @property
    def ident(self) -> int | None:
        if self._managed is not None:
            return self._managed.os_thread_ident
        if self._orig_thread is not None:
            return self._orig_thread.ident
        return None

    @property
    def native_id(self) -> int | None:
        if self._managed is not None:
            return self._managed.os_native_id or self._managed.os_thread_ident
        if self._orig_thread is not None:
            return self._orig_thread.native_id
        return None

    def is_alive(self) -> bool:
        if self._managed is not None:
            return self._managed.state != "finished"
        if self._orig_thread is not None:
            return self._orig_thread.is_alive()
        return False

    def run(self) -> None:
        if self._target is not None:
            try:
                self._target(*self._args, **self._kwargs)
            finally:
                del self._target, self._args, self._kwargs

    def _rewind_run_body(self) -> None:
        ctx = getattr(self, "_context", None)
        if ctx is not None:
            ctx.run(self.run)
        else:
            self.run()

    def start(self) -> None:
        if self._rewind_started:
            raise RuntimeError("threads can only be started once")
        self._rewind_started = True
        self._started.set()
        sched = get_active_scheduler()
        if sched is not None:
            try:
                self._managed = sched.start_thread(self, caller_loc=_caller_loc(sched))
            except BaseException:
                self._managed = None
                self._rewind_started = False
                self._started.clear()
                raise
        else:
            orig_thread = _orig.orig_Thread(
                target=self._rewind_run_body,
                name=self._name,
                daemon=self._daemon,
            )
            self._orig_thread = orig_thread
            try:
                orig_thread.start()
            except BaseException:
                self._orig_thread = None
                self._rewind_started = False
                self._started.clear()
                raise

    def join(self, timeout: float | None = None) -> None:
        if not self._rewind_started:
            raise RuntimeError("cannot join thread before it is started")
        mt = self._managed
        if mt is not None:
            sched = get_active_scheduler()
            if (
                sched is not None
                and not sched._should_bypass_sync()
                and mt.session_gen == getattr(sched, "_session_gen", mt.session_gen)
            ):
                sched.join_thread(mt, timeout=timeout, loc=_caller_loc(sched))
            elif mt.state != "finished" and mt.os_done_event is not None:
                mt.os_done_event.wait(timeout=timeout)
            return
        if self._orig_thread is not None:
            self._orig_thread.join(timeout=timeout)


class RewindTimer(RewindThread):
    """Cooperative replacement for threading.Timer."""

    def __init__(
        self,
        interval: float,
        function: Callable[..., Any],
        args: Any = None,
        kwargs: Any = None,
    ) -> None:
        super().__init__()
        self.interval = interval
        self.function = function
        self.args = args if args is not None else []
        self.kwargs = kwargs if kwargs is not None else {}
        self.finished = RewindEvent()

    def cancel(self) -> None:
        self.finished.set()

    def run(self) -> None:
        self.finished.wait(self.interval)
        if not self.finished.is_set():
            self.function(*self.args, **self.kwargs)
        self.finished.set()


def _patched_orig_Thread_start(self: Any) -> None:
    if getattr(self, "_is_rewind_internal", False):
        _orig.orig_Thread_start(self)
        return
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_Thread_start(self)
        return
    if not getattr(self, "_initialized", False):
        raise RuntimeError("thread.__init__() not called")
    if getattr(self, "_rewind_managed", None) is not None or self._started.is_set():
        raise RuntimeError("threads can only be started once")
    prev_started = self._started
    replaced_started = False
    # Avoid emitting a spurious scheduler event.set if self._started is a RewindEvent.
    if isinstance(prev_started, RewindEvent):
        started_ev = _orig.orig_Event()
        started_ev.set()
        self._started = started_ev
        replaced_started = True
    else:
        prev_started.set()
    try:
        mt = sched.start_thread(self, caller_loc=_caller_loc(sched))
    except BaseException:
        if replaced_started:
            self._started = prev_started
        else:
            try:
                prev_started.clear()
            except Exception:
                pass
        if getattr(self, "_rewind_managed", None) is not None:
            self._rewind_managed = None
        raise
    if getattr(self, "_rewind_managed", None) is None:
        self._rewind_managed = mt


def _patched_orig_Thread_join(self: Any, timeout: float | None = None) -> None:
    mt = getattr(self, "_rewind_managed", None)
    if mt is not None:
        sched = get_active_scheduler()
        if (
            sched is not None
            and not sched._should_bypass_sync()
            and mt.session_gen == getattr(sched, "_session_gen", mt.session_gen)
        ):
            if self is _orig.orig_current_thread() or mt.os_thread_ident == _orig.orig_get_ident():
                raise RuntimeError("cannot join current thread")
            sched.join_thread(mt, timeout=timeout, loc=_caller_loc(sched))
            return
        if mt.state != "finished" and mt.os_done_event is not None:
            mt.os_done_event.wait(timeout=timeout)
        return
    _orig.orig_Thread_join(self, timeout=timeout)


def _patched_orig_Thread_is_alive(self: Any) -> bool:
    mt = getattr(self, "_rewind_managed", None)
    if mt is not None:
        return mt.state != "finished"
    return _orig.orig_Thread_is_alive(self)


def _raw_internal_caller(prefixes: tuple[str, ...]) -> bool:
    module = sys._getframe(2).f_globals.get("__name__", "")
    return any(module == p or module.startswith(p + ".") for p in prefixes)


_RAW_LOCK_INTERNAL = ("rewindpy", "threading", "importlib", "_frozen_importlib",
                      "_frozen_importlib_external", "logging", "io", "multiprocessing")


def _patched_allocate_lock() -> Any:
    return _orig.orig_Lock() if _raw_internal_caller(_RAW_LOCK_INTERNAL) else RewindLock()


def _patched_raw_RLock() -> Any:
    return _orig.orig_raw_RLock() if _raw_internal_caller(_RAW_LOCK_INTERNAL) else RewindRLock()


def _patched_start_new_thread(fn: Any, args: tuple, kwargs: dict | None = None) -> int:
    sched = get_active_scheduler()
    if (
        sched is None
        or sched._should_bypass_sync()
        or _raw_internal_caller(("rewindpy", "threading", "multiprocessing", "concurrent.futures"))
    ):
        return _orig.orig_start_new_thread(fn, args, kwargs or {})
    policy = getattr(sched, "unmanaged_policy", None)
    if policy != "adopt":
        if policy in ("fail", "ignore"):
            return _orig.orig_start_new_thread(fn, args, kwargs or {})
        mon = getattr(sched, "_monitor", None)
        if mon is not None:
            caller_file = ""
            try:
                caller_file = sys._getframe(1).f_code.co_filename
            except ValueError:
                pass
            fn_code = getattr(fn, "__code__", None)
            fn_file = getattr(fn_code, "co_filename", "") if fn_code is not None else ""
            if (caller_file and not mon._is_ignored_file(caller_file)) or (
                fn_file and not mon._is_ignored_file(fn_file)
            ):
                return _orig.orig_start_new_thread(fn, args, kwargs or {})
    thread = RewindThread(target=fn, args=args, kwargs=kwargs or {}, daemon=True)
    thread.start()
    assert thread.ident is not None
    return thread.ident


class RewindLock:
    """Cooperative replacement for threading.Lock."""

    __module__ = "_thread"

    def __init__(self) -> None:
        self._fallback: Any = None
        self._fallback_owner_ident: int | None = None

    def _get_fallback(self) -> Any:
        if self._fallback is None:
            self._fallback = _orig.orig_Lock()
        return self._fallback

    def acquire(self, blocking: bool = True, timeout: float = -1) -> bool:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.lock_acquire(
                self,
                is_reentrant=False,
                blocking=blocking,
                timeout=timeout,
                loc=_caller_loc(sched),
            )
        acquired = self._get_fallback().acquire(blocking=blocking, timeout=timeout)
        if acquired:
            self._fallback_owner_ident = _orig.orig_get_ident()
        return acquired

    def _is_owned(self) -> bool:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.lock_is_owned(self, is_reentrant=False)
        return self._fallback_owner_ident == _orig.orig_get_ident()

    def release(self) -> None:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            sched.lock_release(self, is_reentrant=False, loc=_caller_loc(sched))
            return
        self._fallback_owner_ident = None
        self._get_fallback().release()

    def locked(self) -> bool:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.lock_locked(self, is_reentrant=False)
        return self._get_fallback().locked()

    def _release_fallback_if_locked(self) -> None:
        if self._fallback is not None and self._fallback.locked():
            self._fallback_owner_ident = None
            try:
                self._fallback.release()
            except RuntimeError:
                pass

    def _sync_from_scheduler(
        self,
        *,
        locked: bool,
        owner_ident: int | None,
        preactivated: bool = False,
    ) -> None:
        if locked:
            if not preactivated:
                fb = self._get_fallback()
                if not fb.locked():
                    fb.acquire(blocking=False)
            self._fallback_owner_ident = owner_ident
        else:
            self._release_fallback_if_locked()

    def _at_fork_reinit(self) -> None:
        self._fallback = None
        self._fallback_owner_ident = None

    def __enter__(self, *args: Any) -> bool:
        return self.acquire()

    def __exit__(self, *args: Any) -> None:
        self.release()


class RewindRLock:
    """Cooperative replacement for threading.RLock."""

    __module__ = "_thread"

    def __init__(self) -> None:
        self._fallback: Any = None
        self._fallback_owner_ident: int | None = None
        self._fallback_count: int = 0
        self._detached_gate: Any = None
        self._detached_owner_ident: int | None = None
        self._detached_count: int = 0

    def _get_fallback(self) -> Any:
        if self._fallback is None:
            self._fallback = _orig.orig_RLock()
        return self._fallback

    def acquire(self, blocking: bool = True, timeout: float = -1) -> bool:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.lock_acquire(
                self,
                is_reentrant=True,
                blocking=blocking,
                timeout=timeout,
                loc=_caller_loc(sched),
            )
        cur_ident = _orig.orig_get_ident()
        while self._detached_owner_ident is not None:
            if self._detached_owner_ident == cur_ident:
                self._detached_count += 1
                return True
            gate = self._detached_gate
            if gate is None:
                break
            acquired_gate = gate.acquire(blocking=blocking, timeout=timeout)
            if not acquired_gate:
                return False
            if self._detached_owner_ident is None:
                gate.release()
                break
            gate.release()
            if not blocking or (timeout is not None and timeout == 0):
                return False
        acquired = self._get_fallback().acquire(blocking=blocking, timeout=timeout)
        if acquired:
            self._fallback_owner_ident = cur_ident
            self._fallback_count += 1
        return acquired

    def release(self) -> None:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            sched.lock_release(self, is_reentrant=True, loc=_caller_loc(sched))
            return
        if self._detached_owner_ident is not None:
            if self._detached_owner_ident != _orig.orig_get_ident():
                raise RuntimeError("cannot release un-acquired lock")
            self._detached_count = max(0, self._detached_count - 1)
            if self._detached_count == 0:
                self._detached_owner_ident = None
                gate = self._detached_gate
                self._detached_gate = None
                if gate is not None:
                    try:
                        gate.release()
                    except RuntimeError:
                        pass
            return
        self._get_fallback().release()
        self._fallback_count = max(0, self._fallback_count - 1)
        if self._fallback_count == 0:
            self._fallback_owner_ident = None

    def _is_owned(self) -> bool:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.rlock_is_owned(self)
        if self._detached_owner_ident is not None:
            return self._detached_owner_ident == _orig.orig_get_ident()
        return self._get_fallback()._is_owned()

    def _recursion_count(self) -> int:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.rlock_recursion_count(self)
        if self._detached_owner_ident is not None:
            return (
                self._detached_count
                if self._detached_owner_ident == _orig.orig_get_ident()
                else 0
            )
        return self._get_fallback()._recursion_count()

    def _release_save(self) -> Any:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.rlock_release_save(self, loc=_caller_loc(sched))
        if self._detached_owner_ident is not None:
            cur_ident = _orig.orig_get_ident()
            if self._detached_owner_ident != cur_ident or self._detached_count <= 0:
                raise RuntimeError("cannot release un-acquired lock")
            saved = (self._detached_count, cur_ident)
            self._detached_count = 0
            self._detached_owner_ident = None
            gate = self._detached_gate
            self._detached_gate = None
            if gate is not None:
                try:
                    gate.release()
                except RuntimeError:
                    pass
            return saved
        saved = self._get_fallback()._release_save()
        self._fallback_count = 0
        self._fallback_owner_ident = None
        return saved

    def _acquire_restore(self, state: Any) -> None:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            sched.rlock_acquire_restore(self, state, loc=_caller_loc(sched))
            return
        self._get_fallback()._acquire_restore(state)
        self._fallback_owner_ident = _orig.orig_get_ident()
        self._fallback_count = state[0] if isinstance(state, tuple) and state else 1

    def _release_fallback_count(self, count: int) -> None:
        if self._detached_owner_ident is not None:
            self._detached_count = 0
            self._detached_owner_ident = None
            gate = self._detached_gate
            self._detached_gate = None
            if gate is not None and gate.locked():
                try:
                    gate.release()
                except RuntimeError:
                    pass
            return
        if self._fallback is None or count <= 0:
            return
        to_release = min(count, self._fallback_count) if self._fallback_count > 0 else count
        for _ in range(to_release):
            try:
                self._fallback.release()
            except RuntimeError:
                break
            if self._fallback_count > 0:
                self._fallback_count -= 1
        if self._fallback_count == 0:
            self._fallback_owner_ident = None

    def _sync_from_scheduler(
        self,
        *,
        count: int,
        owner_ident: int | None,
        preactivated_count: int = 0,
    ) -> None:
        if count <= 0:
            return
        cur_ident = _orig.orig_get_ident()
        if owner_ident == cur_ident:
            fb = self._get_fallback()
            delta = count - preactivated_count
            if delta > 0:
                for _ in range(delta):
                    fb.acquire(blocking=False)
            elif delta < 0:
                for _ in range(-delta):
                    try:
                        fb.release()
                    except RuntimeError:
                        break
            self._fallback_owner_ident = owner_ident
            self._fallback_count = count
        else:
            if preactivated_count > 0:
                self._release_fallback_count(preactivated_count)
            gate = _orig.orig_Lock()
            gate.acquire(blocking=False)
            self._detached_gate = gate
            self._detached_owner_ident = owner_ident if owner_ident is not None else -1
            self._detached_count = count

    def _at_fork_reinit(self) -> None:
        self._fallback = None
        self._fallback_owner_ident = None
        self._fallback_count = 0
        self._detached_gate = None
        self._detached_owner_ident = None
        self._detached_count = 0

    def __enter__(self, *args: Any) -> bool:
        return self.acquire()

    def __exit__(self, *args: Any) -> None:
        self.release()


def _is_stdlib_condition_caller() -> bool:
    """Return True if the first non-rewindpy caller frame is in stdlib or concurrent.futures."""
    try:
        frame: Any = sys._getframe(1)
    except Exception:
        return False
    while frame is not None:
        fn = frame.f_code.co_filename
        f_globals = frame.f_globals
        mod_name = f_globals.get("__name__", "") if f_globals else ""
        if "rewindpy" in fn or _is_module_in(mod_name, ("rewindpy",)):
            frame = frame.f_back
            continue
        if mod_name == "concurrent.futures" or mod_name.startswith("concurrent.futures."):
            return True
        if fn and not fn.startswith("<"):
            abs_fn = _orig.safe_abspath(fn)
            real_fn = _orig.safe_realpath(fn)
            if "site-packages" not in abs_fn and "site-packages" not in real_fn:
                if any(
                    abs_fn == d
                    or abs_fn.startswith(d + os.sep)
                    or real_fn == d
                    or real_fn.startswith(d + os.sep)
                    for d in _STDLIB_CHECK_DIRS
                ):
                    return True
        return False
    return False


class RewindCondition:
    """Cooperative replacement for threading.Condition."""

    def __init__(self, lock: Any = None) -> None:
        if lock is None:
            lock = RewindRLock()
        self._lock = lock
        self.acquire = lock.acquire
        self.release = lock.release
        self._fallback_waiters: list[Any] = []

    def __enter__(self) -> Any:
        return self._lock.__enter__()

    def __exit__(self, *args: Any) -> Any:
        return self._lock.__exit__(*args)

    def _is_owned(self) -> bool:
        if hasattr(self._lock, "_is_owned"):
            return bool(self._lock._is_owned())
        if self._lock.acquire(False):
            self._lock.release()
            return False
        return True

    def wait(self, timeout: float | None = None) -> bool:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            if sched._should_bypass_sync():
                if sched._sched_lock_owner_tid == _orig.orig_get_ident():
                    if not self._is_owned():
                        raise RuntimeError("cannot wait on un-acquired lock")
                    raise RuntimeError("cannot wait on Condition during scheduler reentrant bypass")
            else:
                if not self._is_owned():
                    raise RuntimeError("cannot wait on un-acquired lock")
                return sched.cond_wait(
                    self,
                    self._lock,
                    timeout=timeout,
                    loc=_caller_loc(sched),
                    allow_spurious=not _is_stdlib_condition_caller(),
                )
        # Fallback outside active session or on unmanaged/internal bypass threads
        if not self._is_owned():
            raise RuntimeError("cannot wait on un-acquired lock")
        waiter = _orig.orig_Lock()
        waiter.acquire()
        self._fallback_waiters.append(waiter)
        _unset = object()
        saved: Any = _unset
        try:
            if hasattr(self._lock, "_release_save"):
                saved = self._lock._release_save()
            else:
                self._lock.release()
        except BaseException:
            try:
                self._fallback_waiters.remove(waiter)
            except ValueError:
                pass
            raise
        gotit = False
        try:
            try:
                if timeout is None:
                    waiter.acquire()
                    gotit = True
                elif timeout > 0:
                    gotit = waiter.acquire(True, timeout)
                else:
                    gotit = waiter.acquire(False)
                return gotit
            finally:
                if saved is not _unset and hasattr(self._lock, "_acquire_restore"):
                    self._lock._acquire_restore(saved)
                else:
                    self._lock.acquire()
        finally:
            if not gotit:
                try:
                    self._fallback_waiters.remove(waiter)
                except ValueError:
                    pass

    def wait_for(self, predicate: Callable[[], Any], timeout: float | None = None) -> Any:
        endtime = None
        waittime = timeout
        result = predicate()
        while not result:
            if waittime is not None:
                if endtime is None:
                    endtime = time.monotonic() + waittime
                else:
                    waittime = endtime - time.monotonic()
                    if waittime <= 0:
                        break
            if not self.wait(waittime):
                return predicate()
            result = predicate()
        return result

    def notify(self, n: int = 1) -> None:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            if sched._should_bypass_sync():
                if sched._sched_lock_owner_tid == _orig.orig_get_ident():
                    if not self._is_owned():
                        raise RuntimeError("cannot notify on un-acquired lock")
                    return
            else:
                if not self._is_owned():
                    raise RuntimeError("cannot notify on un-acquired lock")
                sched.cond_notify(self, n=n, loc=_caller_loc(sched))
                return
        if not self._is_owned():
            raise RuntimeError("cannot notify on un-acquired lock")
        for _ in range(n):
            if not self._fallback_waiters:
                break
            w = self._fallback_waiters.pop(0)
            w.release()

    def notify_all(self) -> None:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            if sched._should_bypass_sync():
                if sched._sched_lock_owner_tid == _orig.orig_get_ident():
                    if not self._is_owned():
                        raise RuntimeError("cannot notify on un-acquired lock")
                    return
            else:
                if not self._is_owned():
                    raise RuntimeError("cannot notify on un-acquired lock")
                sched.cond_notify(self, n=1_000_000_000, loc=_caller_loc(sched))
                return
        self.notify(len(self._fallback_waiters))

    notifyAll = notify_all


def _create_fallback_semaphore(initial_value: int, *, bounded: bool) -> Any:
    if bounded:
        # CPython 3.10's BoundedSemaphore.__init__ calls global threading.Semaphore.__init__,
        # which resolves to RewindSemaphore while patches are active.
        fb = _orig.orig_BoundedSemaphore.__new__(_orig.orig_BoundedSemaphore)
        _orig.orig_Semaphore.__init__(fb, initial_value)
        fb._initial_value = initial_value
        return fb
    return _orig.orig_Semaphore(initial_value)


class RewindSemaphore:
    """Cooperative replacement for threading.Semaphore."""

    _bounded = False

    def __init__(self, value: int = 1) -> None:
        if value < 0:
            raise ValueError("semaphore initial value must be >= 0")
        self._initial_value = value
        self._fallback_value: int = value
        self._fallback: Any = None
        self._fb_lock = _orig.orig_Lock()

    def _get_fallback(self) -> Any:
        fb = self._fallback
        if fb is None:
            with self._fb_lock:
                fb = self._fallback
                if fb is None:
                    fb = _create_fallback_semaphore(self._initial_value, bounded=self._bounded)
                    if hasattr(fb, "_value"):
                        fb._value = int(self._fallback_value)
                    self._fallback = fb
        return fb

    def acquire(self, blocking: bool = True, timeout: float | None = None) -> bool:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.sem_acquire(
                self,
                initial_value=self._initial_value,
                bounded=self._bounded,
                blocking=blocking,
                timeout=timeout,
                loc=_caller_loc(sched),
            )
        fb = self._get_fallback()
        acquired = fb.acquire(blocking=blocking, timeout=timeout)
        if acquired:
            with self._fb_lock:
                if hasattr(fb, "_value"):
                    self._fallback_value = int(fb._value)
                else:
                    self._fallback_value = max(0, self._fallback_value - 1)
        return acquired

    def release(self, n: int = 1) -> None:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            sched.sem_release(
                self,
                initial_value=self._initial_value,
                bounded=self._bounded,
                n=n,
                loc=_caller_loc(sched),
            )
            return
        fb = self._get_fallback()
        fb.release(n)
        with self._fb_lock:
            if hasattr(fb, "_value"):
                self._fallback_value = int(fb._value)
            else:
                self._fallback_value += n

    def _sync_fallback_value(self, new_value: int) -> None:
        val = int(new_value)
        with self._fb_lock:
            self._fallback_value = val
            fb = self._fallback
            if fb is None:
                fb = _create_fallback_semaphore(self._initial_value, bounded=self._bounded)
                self._fallback = fb
            if hasattr(fb, "_value"):
                fb._value = val

    def _at_fork_reinit(self) -> None:
        self._fb_lock = _orig.orig_Lock()
        self._fallback = None
        self._fallback_value = self._initial_value

    def __enter__(self, *args: Any) -> bool:
        return self.acquire()

    def __exit__(self, *args: Any) -> None:
        self.release()


class RewindBoundedSemaphore(RewindSemaphore):
    """Cooperative replacement for threading.BoundedSemaphore."""

    _bounded = True


class RewindEvent:
    """Cooperative replacement for threading.Event."""

    def __init__(self) -> None:
        self._fallback: Any = None
        self._committed_flag: bool = False

    def _get_fallback_locked(self) -> Any:
        fb = self._fallback
        if fb is None:
            fb = _orig.orig_Event()
            if self._committed_flag:
                fb.set()
            self._fallback = fb
        return fb

    def _get_fallback(self) -> Any:
        fb = self._fallback
        if fb is not None:
            return fb
        with _orig.suspend_blockbuster():
            with _EVENT_FALLBACK_LOCK:
                return self._get_fallback_locked()

    def is_set(self) -> bool:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.event_is_set(self, loc=_caller_loc(sched))
        fb = self._fallback
        if fb is not None:
            return bool(fb.is_set())
        return self._committed_flag

    isSet = is_set

    def set(self) -> None:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            sched.event_set(self, loc=_caller_loc(sched))
            return
        with _orig.suspend_blockbuster():
            with _EVENT_FALLBACK_LOCK:
                self._committed_flag = True
                self._get_fallback_locked().set()

    def clear(self) -> None:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            sched.event_clear(self)
            return
        with _orig.suspend_blockbuster():
            with _EVENT_FALLBACK_LOCK:
                self._committed_flag = False
                self._get_fallback_locked().clear()

    def wait(self, timeout: float | None = None) -> bool:
        sched = get_active_scheduler()
        if sched is not None and sched.active and not sched.finished:
            return sched.event_wait(self, timeout=timeout, loc=_caller_loc(sched))
        fb = self._get_fallback()
        return fb.wait(timeout=timeout)

    def _sync_flag(self, flag: bool) -> None:
        with _orig.suspend_blockbuster():
            with _EVENT_FALLBACK_LOCK:
                self._committed_flag = bool(flag)
                fb = self._fallback
                if fb is not None:
                    if self._committed_flag:
                        fb.set()
                    else:
                        fb.clear()


class RewindBarrier:
    """Cooperative replacement for threading.Barrier."""

    def __init__(
        self,
        parties: int,
        action: Callable[[], Any] | None = None,
        timeout: float | None = None,
    ) -> None:
        if parties < 1:
            raise ValueError("parties must be >= 1")
        self._parties = parties
        self._action = action
        self._timeout = timeout
        self._fallback: Any = None
        self._committed_broken: bool = False

    def _get_fallback(self) -> Any:
        if self._fallback is None:
            fb = _orig.orig_Barrier(self._parties, self._action, self._timeout)
            if self._committed_broken:
                fb.abort()
            self._fallback = fb
        return self._fallback

    @property
    def parties(self) -> int:
        return self._parties

    @property
    def n_waiting(self) -> int:
        sched = get_active_scheduler()
        if sched is not None:
            st = sched._barrier_states.get(id(self))
            return st.count if st is not None else 0
        if self._fallback is not None:
            return self._fallback.n_waiting
        return 0

    @property
    def broken(self) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            st = sched._barrier_states.get(id(self))
            if st is not None:
                return st.broken
            if self._fallback is not None:
                return bool(self._fallback.broken)
            return self._committed_broken
        if self._fallback is not None:
            return bool(self._fallback.broken)
        return self._committed_broken

    def wait(self, timeout: float | None = None) -> int:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.barrier_wait(
                self,
                parties=self._parties,
                action=self._action,
                timeout=self._timeout,
                call_timeout=timeout,
                loc=_caller_loc(sched),
            )
        fb = self._get_fallback()
        try:
            return fb.wait(timeout=timeout)
        finally:
            self._committed_broken = bool(fb.broken)

    def reset(self) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.barrier_reset(self, self._parties, self._action, self._timeout)
            return
        fb = self._get_fallback()
        try:
            fb.reset()
        finally:
            self._committed_broken = bool(fb.broken)

    def abort(self) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.barrier_abort(self, self._parties, self._action, self._timeout)
            return
        fb = self._get_fallback()
        try:
            fb.abort()
        finally:
            self._committed_broken = bool(fb.broken)

    def _sync_broken(self, broken: bool) -> None:
        self._committed_broken = bool(broken)
        if self._fallback is not None:
            try:
                if self._committed_broken:
                    if not self._fallback.broken:
                        self._fallback.abort()
                elif self._fallback.broken:
                    self._fallback.reset()
            except Exception:
                pass


def _rewind_current_thread() -> Any:
    sched = get_active_scheduler()
    if sched is not None:
        mt = sched.get_managed_thread()
        if mt is not None and getattr(mt, "os_thread", None) is not None:
            # Return the RewindThread object if stored
            pass
    return _orig.orig_current_thread()


# ----------------------------------------------------------------------
# Cooperative Queue Primitives
# ----------------------------------------------------------------------


class _PriorityHBEnvelope:
    __slots__ = ("item", "hb_vc")

    def __init__(self, item: Any, hb_vc: Any) -> None:
        self.item = item
        self.hb_vc = hb_vc

    def __lt__(self, other: Any) -> bool:
        other_item = other.item if isinstance(other, _PriorityHBEnvelope) else other
        return bool(self.item < other_item)

    def __gt__(self, other: Any) -> bool:
        other_item = other.item if isinstance(other, _PriorityHBEnvelope) else other
        return bool(self.item > other_item)

    def __eq__(self, other: Any) -> bool:
        other_item = other.item if isinstance(other, _PriorityHBEnvelope) else other
        return bool(self.item == other_item)


class RewindQueue:
    """Cooperative replacement for queue.Queue."""

    __class_getitem__ = classmethod(types.GenericAlias)

    def __init__(self, maxsize: int = 0) -> None:
        self.maxsize = maxsize
        self._init(maxsize)
        self.mutex = RewindLock()
        self.not_empty = RewindCondition(self.mutex)
        self.not_full = RewindCondition(self.mutex)
        self.all_tasks_done = RewindCondition(self.mutex)
        self.unfinished_tasks = 0
        self.is_shutdown = False

    def _init(self, maxsize: int) -> None:
        self.queue: Any = collections.deque()
        self._hb_vcs: Any = collections.deque()

    def _qsize(self) -> int:
        return len(self.queue)

    def _put(self, item: Any) -> None:
        self.queue.append(item)

    def _get(self) -> Any:
        return self.queue.popleft()

    def _put_with_hb(self, item: Any, hb_snap: Any) -> None:
        self._put(item)
        hb_vcs = getattr(self, "_hb_vcs", None)
        if hb_vcs is None:
            if hb_snap is None:
                return
            hb_vcs = collections.deque([None] * max(0, self._qsize() - 1))
            self._hb_vcs = hb_vcs
        if hb_snap is not None or hb_vcs:
            missing = (self._qsize() - 1) - len(hb_vcs)
            if missing > 0:
                hb_vcs.extend([None] * missing)
            hb_vcs.append(hb_snap)

    def _get_with_hb(self) -> tuple[Any, Any]:
        item = self._get()
        hb_vcs = getattr(self, "_hb_vcs", None)
        hb_snap = hb_vcs.popleft() if hb_vcs else None
        return item, hb_snap

    if hasattr(_orig.orig_Queue, "shutdown"):

        def shutdown(self, immediate: bool = False) -> None:
            with self.mutex:
                self.is_shutdown = True
                if immediate:
                    while self._qsize():
                        self._get()
                        if self.unfinished_tasks:
                            self.unfinished_tasks -= 1
                    hb_vcs = getattr(self, "_hb_vcs", None)
                    if hb_vcs:
                        hb_vcs.clear()
                    if not self.unfinished_tasks:
                        self.all_tasks_done.notify_all()
                self.not_empty.notify_all()
                self.not_full.notify_all()

    def task_done(self) -> None:
        with self.all_tasks_done:
            unfinished = self.unfinished_tasks - 1
            if unfinished <= 0:
                if unfinished < 0:
                    raise ValueError("task_done() called too many times")
                self.all_tasks_done.notify_all()
            self.unfinished_tasks = unfinished

    def join(self) -> None:
        with self.all_tasks_done:
            while self.unfinished_tasks:
                self.all_tasks_done.wait()

    def qsize(self) -> int:
        with self.mutex:
            return self._qsize()

    def empty(self) -> bool:
        with self.mutex:
            return not self._qsize()

    def full(self) -> bool:
        with self.mutex:
            return 0 < self.maxsize <= self._qsize()

    def put(self, item: Any, block: bool = True, timeout: float | None = None) -> None:
        with self.not_full:
            if self.is_shutdown:
                raise getattr(queue, "ShutDown", RuntimeError)()
            if self.maxsize > 0:
                if not block:
                    if self._qsize() >= self.maxsize:
                        raise queue.Full
                elif timeout is None:
                    while self._qsize() >= self.maxsize:
                        self.not_full.wait()
                        if self.is_shutdown:
                            raise getattr(queue, "ShutDown", RuntimeError)()
                elif timeout < 0:
                    raise ValueError("'timeout' must be a non-negative number")
                else:
                    endtime = queue.time() + timeout
                    while self._qsize() >= self.maxsize:
                        remaining = endtime - queue.time()
                        if remaining <= 0.0:
                            raise queue.Full
                        woke = self.not_full.wait(remaining)
                        if self.is_shutdown:
                            raise getattr(queue, "ShutDown", RuntimeError)()
                        if not woke and self._qsize() >= self.maxsize:
                            raise queue.Full
            sched = get_active_scheduler()
            hb_snap = (
                sched.hb_snapshot_put()
                if sched is not None
                and (sched.detect_races or sched.detect_check_then_act)
                and not sched._should_bypass_sync()
                else None
            )
            self._put_with_hb(item, hb_snap)
            self.unfinished_tasks += 1
            self.not_empty.notify()

    def get(self, block: bool = True, timeout: float | None = None) -> Any:
        with self.not_empty:
            if self.is_shutdown and not self._qsize():
                raise getattr(queue, "ShutDown", queue.Empty)()
            if not block:
                if not self._qsize():
                    raise queue.Empty
            elif timeout is None:
                while not self._qsize():
                    if self.is_shutdown:
                        raise getattr(queue, "ShutDown", queue.Empty)()
                    self.not_empty.wait()
            elif timeout < 0:
                raise ValueError("'timeout' must be a non-negative number")
            else:
                endtime = queue.time() + timeout
                while not self._qsize():
                    if self.is_shutdown:
                        raise getattr(queue, "ShutDown", queue.Empty)()
                    remaining = endtime - queue.time()
                    if remaining <= 0.0:
                        raise queue.Empty
                    woke = self.not_empty.wait(remaining)
                    if self.is_shutdown and not self._qsize():
                        raise getattr(queue, "ShutDown", queue.Empty)()
                    if not woke and not self._qsize():
                        raise queue.Empty
            item, hb_snap = self._get_with_hb()
            if hb_snap is not None:
                sched = get_active_scheduler()
                if (
                    sched is not None
                    and (sched.detect_races or sched.detect_check_then_act)
                    and not sched._should_bypass_sync()
                ):
                    sched.hb_merge_get(hb_snap)
            self.not_full.notify()
            return item

    def put_nowait(self, item: Any) -> None:
        self.put(item, block=False)

    def get_nowait(self) -> Any:
        return self.get(block=False)


class RewindLifoQueue(RewindQueue):
    def _init(self, maxsize: int) -> None:
        self.queue = []
        self._hb_vcs: list[Any] = []

    def _put(self, item: Any) -> None:
        self.queue.append(item)

    def _get(self) -> Any:
        return self.queue.pop()

    def _put_with_hb(self, item: Any, hb_snap: Any) -> None:
        self._put(item)
        hb_vcs = getattr(self, "_hb_vcs", None)
        if hb_vcs is None:
            if hb_snap is None:
                return
            hb_vcs = [None] * max(0, self._qsize() - 1)
            self._hb_vcs = hb_vcs
        if hb_snap is not None or hb_vcs:
            missing = (self._qsize() - 1) - len(hb_vcs)
            if missing > 0:
                hb_vcs.extend([None] * missing)
            hb_vcs.append(hb_snap)

    def _get_with_hb(self) -> tuple[Any, Any]:
        item = self._get()
        hb_vcs = getattr(self, "_hb_vcs", None)
        hb_snap = hb_vcs.pop() if hb_vcs else None
        return item, hb_snap


class RewindPriorityQueue(RewindQueue):
    def _init(self, maxsize: int) -> None:
        self.queue = []

    def _put(self, item: Any) -> None:
        heapq.heappush(self.queue, item)

    def _get(self) -> Any:
        return heapq.heappop(self.queue)

    def _put_with_hb(self, item: Any, hb_snap: Any) -> None:
        self._put(_PriorityHBEnvelope(item, hb_snap) if hb_snap is not None else item)

    def _get_with_hb(self) -> tuple[Any, Any]:
        raw = self._get()
        if isinstance(raw, _PriorityHBEnvelope):
            return raw.item, raw.hb_vc
        return raw, None


class RewindSimpleQueue:
    """Cooperative replacement for queue.SimpleQueue (avoiding C _queue blocking)."""

    __class_getitem__ = classmethod(types.GenericAlias)

    def __init__(self) -> None:
        self._queue: collections.deque[Any] = collections.deque()
        self._lock = RewindLock()
        self._not_empty = RewindCondition(self._lock)

    def put(self, item: Any, block: bool = True, timeout: float | None = None) -> None:
        with self._not_empty:
            sched = get_active_scheduler()
            if sched is not None:
                sched.hb_queue_put(self)
            self._queue.append(item)
            self._not_empty.notify()

    def put_nowait(self, item: Any) -> None:
        self.put(item, block=False)

    def get(self, block: bool = True, timeout: float | None = None) -> Any:
        with self._not_empty:
            if not block:
                if not self._queue:
                    raise queue.Empty
            elif timeout is None:
                while not self._queue:
                    self._not_empty.wait()
            elif timeout < 0:
                raise ValueError("'timeout' must be a non-negative number")
            else:
                endtime = queue.time() + timeout
                while not self._queue:
                    remaining = endtime - queue.time()
                    if remaining <= 0.0:
                        raise queue.Empty
                    if not self._not_empty.wait(remaining) and not self._queue:
                        raise queue.Empty
            item = self._queue.popleft()
            sched = get_active_scheduler()
            if sched is not None:
                sched.hb_queue_get(self)
            return item

    def get_nowait(self) -> Any:
        return self.get(block=False)

    def empty(self) -> bool:
        with self._lock:
            return len(self._queue) == 0

    def qsize(self) -> int:
        with self._lock:
            return len(self._queue)


# ----------------------------------------------------------------------
# Virtual Time Functions, Tracked Timing Subclasses & Datetime
# ----------------------------------------------------------------------


def _make_delegating_meta(orig_type: type[Any]) -> type[type]:
    """Create a metaclass delegating isinstance/issubclass checks to orig_type."""

    class _DelegatingMeta(type):
        def __instancecheck__(cls, instance: Any) -> bool:
            if cls.__module__ == __name__ and cls.__name__.startswith("_Rewind"):
                return isinstance(instance, orig_type)
            return super().__instancecheck__(instance)

        def __subclasscheck__(cls, subclass: type[Any]) -> bool:
            if cls.__module__ == __name__ and cls.__name__.startswith("_Rewind"):
                return issubclass(subclass, orig_type)
            return super().__subclasscheck__(subclass)

    _DelegatingMeta.__name__ = f"_Rewind{orig_type.__name__.capitalize()}Meta"
    return _DelegatingMeta


def _maybe_record_fragile_assert(
    elapsed: float | int,
    threshold: Any,
    *,
    start_depth: int = 3,
) -> None:
    if not isinstance(threshold, (int, float)) or isinstance(threshold, bool):
        return
    if threshold <= 0 or not math.isfinite(threshold) or not math.isfinite(elapsed):
        return
    ratio = abs(elapsed - threshold) / abs(threshold)
    if ratio >= 0.10:
        return
    sched = get_active_scheduler()
    if sched is None or not getattr(sched, "detect_fragile_asserts", False) or sched._should_bypass_sync():
        return
    rec = getattr(sched, "record_fragile_assert", None)
    if rec is None:
        return
    ident = _orig.orig_get_ident()
    if ident in _IN_MANIFEST_HOOK:
        return
    skip, loc = _inspect_user_caller(sched, start_depth=start_depth)
    if not skip:
        rec(elapsed, threshold, ratio * 100.0, loc=loc)


def _maybe_record_mtime_drift(
    mtime_val: float,
    virtual_val: float,
    *,
    start_depth: int = 3,
) -> None:
    sched = get_active_scheduler()
    if sched is None or not getattr(sched, "_clock_jumped", False) or sched._should_bypass_sync():
        return
    rec = getattr(sched, "record_mtime_drift", None)
    if rec is None:
        return
    ident = _orig.orig_get_ident()
    if ident in _IN_MANIFEST_HOOK:
        return
    skip, loc = _inspect_user_caller(sched, start_depth=start_depth)
    if not skip:
        rec(mtime_val, virtual_val, loc=loc)


class _TrackedDurationFloat(float):
    """Float duration produced by subtracting tracked clock values."""

    def __lt__(self, other: Any) -> Any:
        _maybe_record_fragile_assert(float(self), other, start_depth=3)
        return super().__lt__(other)

    def __le__(self, other: Any) -> Any:
        _maybe_record_fragile_assert(float(self), other, start_depth=3)
        return super().__le__(other)

    def __gt__(self, other: Any) -> Any:
        _maybe_record_fragile_assert(float(self), other, start_depth=3)
        return super().__gt__(other)

    def __ge__(self, other: Any) -> Any:
        _maybe_record_fragile_assert(float(self), other, start_depth=3)
        return super().__ge__(other)

    def __mul__(self, other: Any) -> Any:
        res = super().__mul__(other)
        if (
            res is not NotImplemented
            and isinstance(other, (int, float))
            and not isinstance(other, bool)
            and other > 0
        ):
            return _TrackedDurationFloat(res)
        return res

    def __rmul__(self, other: Any) -> Any:
        res = super().__rmul__(other)
        if (
            res is not NotImplemented
            and isinstance(other, (int, float))
            and not isinstance(other, bool)
            and other > 0
        ):
            return _TrackedDurationFloat(res)
        return res

    def __truediv__(self, other: Any) -> Any:
        res = super().__truediv__(other)
        if (
            res is not NotImplemented
            and isinstance(other, (int, float))
            and not isinstance(other, bool)
            and other > 0
        ):
            return _TrackedDurationFloat(res)
        return res


class _TrackedDurationInt(int):
    """Int nanosecond duration produced by subtracting tracked *_ns clock values."""

    def __lt__(self, other: Any) -> Any:
        _maybe_record_fragile_assert(int(self), other, start_depth=3)
        return super().__lt__(other)

    def __le__(self, other: Any) -> Any:
        _maybe_record_fragile_assert(int(self), other, start_depth=3)
        return super().__le__(other)

    def __gt__(self, other: Any) -> Any:
        _maybe_record_fragile_assert(int(self), other, start_depth=3)
        return super().__gt__(other)

    def __ge__(self, other: Any) -> Any:
        _maybe_record_fragile_assert(int(self), other, start_depth=3)
        return super().__ge__(other)

    def __mul__(self, other: Any) -> Any:
        res = super().__mul__(other)
        if res is not NotImplemented and isinstance(other, int) and not isinstance(other, bool) and other > 0:
            return _TrackedDurationInt(res)
        if res is not NotImplemented and isinstance(other, float) and other > 0:
            return _TrackedDurationFloat(res)
        return res

    def __rmul__(self, other: Any) -> Any:
        res = super().__rmul__(other)
        if res is not NotImplemented and isinstance(other, int) and not isinstance(other, bool) and other > 0:
            return _TrackedDurationInt(res)
        if res is not NotImplemented and isinstance(other, float) and other > 0:
            return _TrackedDurationFloat(res)
        return res

    def __truediv__(self, other: Any) -> Any:
        res = super().__truediv__(other)
        if (
            res is not NotImplemented
            and isinstance(other, (int, float))
            and not isinstance(other, bool)
            and other > 0
        ):
            return _TrackedDurationFloat(res)
        return res


class _TrackedClockFloat(float):
    """Float clock reading tracking duration subtractions and mtime comparisons."""

    __hash__ = float.__hash__

    def __sub__(self, other: Any) -> Any:
        if isinstance(other, _TrackedNativeMtimeFloat):
            _maybe_record_mtime_drift(float(other), float(self), start_depth=3)
            return super().__sub__(other)
        res = super().__sub__(other)
        if res is NotImplemented:
            return NotImplemented
        if isinstance(other, (int, float)) and not isinstance(other, bool):
            return _TrackedDurationFloat(res)
        return res

    def __rsub__(self, other: Any) -> Any:
        if isinstance(other, _TrackedNativeMtimeFloat):
            _maybe_record_mtime_drift(float(other), float(self), start_depth=3)
            return super().__rsub__(other)
        res = super().__rsub__(other)
        if res is NotImplemented:
            return NotImplemented
        if isinstance(other, (int, float)) and not isinstance(other, bool):
            return _TrackedDurationFloat(res)
        return res

    def __lt__(self, other: Any) -> Any:
        if isinstance(other, _TrackedNativeMtimeFloat):
            _maybe_record_mtime_drift(float(other), float(self), start_depth=3)
        return super().__lt__(other)

    def __le__(self, other: Any) -> Any:
        if isinstance(other, _TrackedNativeMtimeFloat):
            _maybe_record_mtime_drift(float(other), float(self), start_depth=3)
        return super().__le__(other)

    def __gt__(self, other: Any) -> Any:
        if isinstance(other, _TrackedNativeMtimeFloat):
            _maybe_record_mtime_drift(float(other), float(self), start_depth=3)
        return super().__gt__(other)

    def __ge__(self, other: Any) -> Any:
        if isinstance(other, _TrackedNativeMtimeFloat):
            _maybe_record_mtime_drift(float(other), float(self), start_depth=3)
        return super().__ge__(other)

    def __eq__(self, other: Any) -> Any:
        if isinstance(other, _TrackedNativeMtimeFloat):
            _maybe_record_mtime_drift(float(other), float(self), start_depth=3)
        return super().__eq__(other)

    def __ne__(self, other: Any) -> Any:
        if isinstance(other, _TrackedNativeMtimeFloat):
            _maybe_record_mtime_drift(float(other), float(self), start_depth=3)
        return super().__ne__(other)


class _TrackedClockInt(int):
    """Int nanosecond clock reading tracking duration subtractions."""

    def __sub__(self, other: Any) -> Any:
        res = super().__sub__(other)
        if res is NotImplemented:
            if isinstance(other, float):
                return _TrackedDurationFloat(float(self) - other)
            return NotImplemented
        if isinstance(other, int) and not isinstance(other, bool):
            return _TrackedDurationInt(res)
        return res

    def __rsub__(self, other: Any) -> Any:
        res = super().__rsub__(other)
        if res is NotImplemented:
            if isinstance(other, float):
                return _TrackedDurationFloat(other - float(self))
            return NotImplemented
        if isinstance(other, int) and not isinstance(other, bool):
            return _TrackedDurationInt(res)
        return res


class _TrackedNativeMtimeFloat(float):
    """Float native filesystem mtime detecting comparisons/diffs with virtual clock."""

    __hash__ = float.__hash__

    def __sub__(self, other: Any) -> Any:
        if isinstance(other, _TrackedClockFloat):
            _maybe_record_mtime_drift(float(self), float(other), start_depth=3)
        return super().__sub__(other)

    def __rsub__(self, other: Any) -> Any:
        if isinstance(other, _TrackedClockFloat):
            _maybe_record_mtime_drift(float(self), float(other), start_depth=3)
        return super().__rsub__(other)

    def __lt__(self, other: Any) -> Any:
        if isinstance(other, _TrackedClockFloat):
            _maybe_record_mtime_drift(float(self), float(other), start_depth=3)
        return super().__lt__(other)

    def __le__(self, other: Any) -> Any:
        if isinstance(other, _TrackedClockFloat):
            _maybe_record_mtime_drift(float(self), float(other), start_depth=3)
        return super().__le__(other)

    def __gt__(self, other: Any) -> Any:
        if isinstance(other, _TrackedClockFloat):
            _maybe_record_mtime_drift(float(self), float(other), start_depth=3)
        return super().__gt__(other)

    def __ge__(self, other: Any) -> Any:
        if isinstance(other, _TrackedClockFloat):
            _maybe_record_mtime_drift(float(self), float(other), start_depth=3)
        return super().__ge__(other)

    def __eq__(self, other: Any) -> Any:
        if isinstance(other, _TrackedClockFloat):
            _maybe_record_mtime_drift(float(self), float(other), start_depth=3)
        return super().__eq__(other)

    def __ne__(self, other: Any) -> Any:
        if isinstance(other, _TrackedClockFloat):
            _maybe_record_mtime_drift(float(self), float(other), start_depth=3)
        return super().__ne__(other)


class _TrackedTimedelta(_orig.orig_timedelta):  # type: ignore[misc]
    """Timedelta subclass detecting fragile timing-margin comparisons."""

    def __lt__(self, other: Any) -> Any:
        if isinstance(other, _orig.orig_timedelta):
            _maybe_record_fragile_assert(
                _orig.orig_timedelta.total_seconds(self),
                _orig.orig_timedelta.total_seconds(other),
                start_depth=3,
            )
        return super().__lt__(other)

    def __le__(self, other: Any) -> Any:
        if isinstance(other, _orig.orig_timedelta):
            _maybe_record_fragile_assert(
                _orig.orig_timedelta.total_seconds(self),
                _orig.orig_timedelta.total_seconds(other),
                start_depth=3,
            )
        return super().__le__(other)

    def __gt__(self, other: Any) -> Any:
        if isinstance(other, _orig.orig_timedelta):
            _maybe_record_fragile_assert(
                _orig.orig_timedelta.total_seconds(self),
                _orig.orig_timedelta.total_seconds(other),
                start_depth=3,
            )
        return super().__gt__(other)

    def __ge__(self, other: Any) -> Any:
        if isinstance(other, _orig.orig_timedelta):
            _maybe_record_fragile_assert(
                _orig.orig_timedelta.total_seconds(self),
                _orig.orig_timedelta.total_seconds(other),
                start_depth=3,
            )
        return super().__ge__(other)

    def total_seconds(self) -> float:
        return _TrackedDurationFloat(super().total_seconds())


class _StatProxy:
    """Proxy for os.stat_result wrapping st_mtime in _TrackedNativeMtimeFloat."""

    __slots__ = ("_raw", "_st_mtime")

    def __init__(self, raw: os.stat_result, tracked_mtime: _TrackedNativeMtimeFloat) -> None:
        self._raw = raw
        self._st_mtime = tracked_mtime

    @property
    def st_mtime(self) -> _TrackedNativeMtimeFloat:
        return self._st_mtime

    def __getattr__(self, name: str) -> Any:
        return getattr(self._raw, name)

    def __getitem__(self, idx: Any) -> Any:
        if isinstance(idx, int) and (idx == 8 or idx == -2):
            return self._st_mtime
        return self._raw[idx]

    def __len__(self) -> int:
        return len(self._raw)

    def __iter__(self) -> Iterator[Any]:
        for i in range(len(self._raw)):
            yield self[i]

    def __repr__(self) -> str:
        return repr(self._raw)

    def __eq__(self, other: object) -> bool:
        if isinstance(other, _StatProxy):
            return bool(self._raw == other._raw)
        return bool(self._raw == other)


_STAT_SEQUENCE_FIELDS = frozenset(
    ("st_mode", "st_ino", "st_dev", "st_nlink", "st_uid", "st_gid", "st_size", "st_atime", "st_mtime", "st_ctime")
)
_STAT_EXTRA_FIELDS: tuple[str, ...] = tuple(
    k for k in dir(os.stat_result) if k.startswith("st_") and k not in _STAT_SEQUENCE_FIELDS
)


def _wrap_stat_result(raw: os.stat_result, tracked_mtime: _TrackedNativeMtimeFloat) -> Any:
    try:
        seq = (
            raw[0],
            raw[1],
            raw[2],
            raw[3],
            raw[4],
            raw[5],
            raw[6],
            raw.st_atime,
            tracked_mtime,
            raw.st_ctime,
        )
        extra = {k: getattr(raw, k) for k in _STAT_EXTRA_FIELDS if hasattr(raw, k)}
        return os.stat_result(seq, extra)
    except Exception:
        return _StatProxy(raw, tracked_mtime)


def _record_clock_manifest_only(sched: Any, api_name: str, *, start_depth: int = 3) -> None:
    if not getattr(sched, "record_manifest", False) or sched._should_bypass_sync():
        return
    rec_clk = getattr(sched, "record_clock_read", None)
    if rec_clk is None:
        return
    ident = _orig.orig_get_ident()
    if ident in _IN_MANIFEST_HOOK:
        return
    skip, _ = _inspect_user_caller(sched, start_depth=start_depth)
    if skip:
        return
    _IN_MANIFEST_HOOK.add(ident)
    try:
        rec_clk(api_name)
    finally:
        _IN_MANIFEST_HOOK.discard(ident)


def _handle_clock_read(
    sched: Any,
    api_name: str,
    val: int | float,
    *,
    is_int: bool,
    start_depth: int = 3,
) -> int | float:
    need_manifest = bool(getattr(sched, "record_manifest", False))
    need_track = bool(
        getattr(sched, "detect_fragile_asserts", False) or getattr(sched, "_clock_jumped", False)
    )
    if not need_manifest and not need_track:
        return val
    ident = _orig.orig_get_ident()
    if ident in _IN_MANIFEST_HOOK or sched._should_bypass_sync():
        return val
    skip, _ = _inspect_user_caller(sched, start_depth=start_depth)
    if skip:
        return val
    if need_manifest:
        rec_clk = getattr(sched, "record_clock_read", None)
        if rec_clk is not None:
            _IN_MANIFEST_HOOK.add(ident)
            try:
                rec_clk(api_name)
            finally:
                _IN_MANIFEST_HOOK.discard(ident)
    if need_track:
        return _TrackedClockInt(val) if is_int else _TrackedClockFloat(val)
    return val


def _rewind_date_today(cls: type[Any], base_cls: type[Any]) -> Any:
    sched = get_active_scheduler()
    if sched is not None:
        loc = _caller_loc(sched) if sched.clock_chaos else ""
        wall_ns = sched.read_time_ns(loc=loc)
        _record_clock_manifest_only(sched, "datetime.date.today", start_depth=4)
        return cls.fromtimestamp(wall_ns // 1_000_000_000)
    if cls is base_cls and base_cls not in (_RewindDatePlain, _RewindDatetimePlain):
        return _orig.orig_date.today()
    if base_cls in getattr(cls, "__mro__", ()):
        return super(base_cls, cls).today()
    return _orig.orig_date.__dict__["today"].__get__(None, cls)()


def _rewind_datetime_now(cls: type[Any], base_cls: type[Any], tz: datetime.tzinfo | None = None) -> Any:
    sched = get_active_scheduler()
    if sched is not None:
        loc = _caller_loc(sched) if sched.clock_chaos else ""
        wall_ns = sched.read_time_ns(loc=loc)
        _record_clock_manifest_only(sched, "datetime.now", start_depth=4)
        sec, rem_ns = divmod(wall_ns, 1_000_000_000)
        return cls.fromtimestamp(sec, tz=tz) + _orig.orig_timedelta(microseconds=rem_ns // 1_000)
    if cls is base_cls and base_cls not in (_RewindDatePlain, _RewindDatetimePlain):
        return _orig.orig_datetime.now(tz)
    if base_cls in getattr(cls, "__mro__", ()):
        return super(base_cls, cls).now(tz)
    return _orig.orig_datetime.__dict__["now"].__get__(None, cls)(tz)


def _rewind_datetime_utcnow(cls: type[Any], base_cls: type[Any]) -> Any:
    sched = get_active_scheduler()
    if sched is not None:
        loc = _caller_loc(sched) if sched.clock_chaos else ""
        wall_ns = sched.read_time_ns(loc=loc)
        _record_clock_manifest_only(sched, "datetime.utcnow", start_depth=4)
        sec, rem_ns = divmod(wall_ns, 1_000_000_000)
        utc_dt = _orig.orig_datetime.fromtimestamp(sec, tz=datetime.timezone.utc)
        return cls(
            utc_dt.year,
            utc_dt.month,
            utc_dt.day,
            utc_dt.hour,
            utc_dt.minute,
            utc_dt.second,
            rem_ns // 1_000,
        )
    if cls is base_cls and base_cls not in (_RewindDatePlain, _RewindDatetimePlain):
        return _orig.orig_datetime.utcnow()
    if base_cls in getattr(cls, "__mro__", ()):
        return super(base_cls, cls).utcnow()
    return _orig.orig_datetime.__dict__["utcnow"].__get__(None, cls)()


def _rewind_datetime_today(cls: type[Any], base_cls: type[Any]) -> Any:
    sched = get_active_scheduler()
    if sched is not None:
        loc = _caller_loc(sched) if sched.clock_chaos else ""
        wall_ns = sched.read_time_ns(loc=loc)
        _record_clock_manifest_only(sched, "datetime.today", start_depth=4)
        sec, rem_ns = divmod(wall_ns, 1_000_000_000)
        return cls.fromtimestamp(sec) + _orig.orig_timedelta(microseconds=rem_ns // 1_000)
    if cls is base_cls and base_cls not in (_RewindDatePlain, _RewindDatetimePlain):
        return _orig.orig_datetime.today()
    if base_cls in getattr(cls, "__mro__", ()):
        return super(base_cls, cls).today()
    return _orig.orig_date.__dict__["today"].__get__(None, cls)()


def _wrap_fragile_timedelta(res: Any) -> Any:
    if type(res) is _orig.orig_timedelta:
        sched = get_active_scheduler()
        if (
            sched is not None
            and getattr(sched, "detect_fragile_asserts", False)
            and not sched._should_bypass_sync()
        ):
            return _TrackedTimedelta(
                days=res.days, seconds=res.seconds, microseconds=res.microseconds
            )
    return res


class _RewindDate(_orig.orig_date, metaclass=_make_delegating_meta(_orig.orig_date)):  # type: ignore[misc]
    """Deterministic replacement for datetime.date."""

    @classmethod
    def today(cls) -> Any:
        return _rewind_date_today(cls, _RewindDate)


class _RewindDatePlain(_orig.orig_date):  # type: ignore[misc]
    """Plain-metaclass deterministic replacement for datetime.date (freezegun-compatible)."""

    @classmethod
    def today(cls) -> Any:
        return _rewind_date_today(cls, _RewindDatePlain)


class _RewindDatetime(_orig.orig_datetime, metaclass=_make_delegating_meta(_orig.orig_datetime)):  # type: ignore[misc]
    """Deterministic replacement for datetime.datetime with fragile-assert tracking."""

    @classmethod
    def now(cls, tz: datetime.tzinfo | None = None) -> Any:
        return _rewind_datetime_now(cls, _RewindDatetime, tz)

    @classmethod
    def utcnow(cls) -> Any:
        return _rewind_datetime_utcnow(cls, _RewindDatetime)

    @classmethod
    def today(cls) -> Any:
        return _rewind_datetime_today(cls, _RewindDatetime)

    def __sub__(self, other: Any) -> Any:
        return _wrap_fragile_timedelta(_orig.orig_datetime.__sub__(self, other))

    def __rsub__(self, other: Any) -> Any:
        return _wrap_fragile_timedelta(_orig.orig_datetime.__rsub__(self, other))


class _RewindDatetimePlain(_orig.orig_datetime, _RewindDatePlain):  # type: ignore[misc]
    """Plain-metaclass deterministic replacement for datetime.datetime (freezegun-compatible)."""

    @classmethod
    def now(cls, tz: datetime.tzinfo | None = None) -> Any:
        return _rewind_datetime_now(cls, _RewindDatetimePlain, tz)

    @classmethod
    def utcnow(cls) -> Any:
        return _rewind_datetime_utcnow(cls, _RewindDatetimePlain)

    @classmethod
    def today(cls) -> Any:
        return _rewind_datetime_today(cls, _RewindDatetimePlain)

    def date(self) -> Any:
        d = super().date()
        return _RewindDatePlain(d.year, d.month, d.day)

    def __sub__(self, other: Any) -> Any:
        return _wrap_fragile_timedelta(_orig.orig_datetime.__sub__(self, other))

    def __rsub__(self, other: Any) -> Any:
        return _wrap_fragile_timedelta(_orig.orig_datetime.__rsub__(self, other))


_REWIND_DATE_CLASSES = (_RewindDate, _RewindDatePlain)
_REWIND_DATETIME_CLASSES = (_RewindDatetime, _RewindDatetimePlain)


def _should_use_plain_datetime() -> bool:
    """Return True when freezegun or pytest-freezer is loaded or importable."""
    if "freezegun" in sys.modules or "pytest_freezer" in sys.modules:
        return True
    try:
        return importlib.util.find_spec("freezegun") is not None
    except Exception:
        return False


def _rewind_sleep(seconds: float) -> None:
    sched = get_active_scheduler()
    if sched is not None:
        sched.sleep(seconds, loc=_caller_loc(sched))
        return
    _orig.orig_sleep(seconds)


def _rewind_monotonic_ns() -> int:
    sched = get_active_scheduler()
    if sched is not None:
        return _handle_clock_read(sched, "time.monotonic_ns", sched.read_monotonic_ns(), is_int=True)  # type: ignore[return-value]
    return _orig.orig_monotonic_ns()


def _rewind_monotonic() -> float:
    sched = get_active_scheduler()
    if sched is not None:
        return _handle_clock_read(
            sched, "time.monotonic", sched.read_monotonic_ns() / 1_000_000_000.0, is_int=False
        )
    return _orig.orig_monotonic()


def _rewind_perf_counter_ns() -> int:
    sched = get_active_scheduler()
    if sched is not None:
        return _handle_clock_read(
            sched, "time.perf_counter_ns", sched.read_monotonic_ns(), is_int=True
        )  # type: ignore[return-value]
    return _orig.orig_perf_counter_ns()


def _rewind_perf_counter() -> float:
    sched = get_active_scheduler()
    if sched is not None:
        return _handle_clock_read(
            sched, "time.perf_counter", sched.read_monotonic_ns() / 1_000_000_000.0, is_int=False
        )
    return _orig.orig_perf_counter()


def _rewind_time_ns() -> int:
    sched = get_active_scheduler()
    if sched is not None:
        loc = _caller_loc(sched) if sched.clock_chaos else ""
        return _handle_clock_read(
            sched, "time.time_ns", sched.read_time_ns(loc=loc), is_int=True
        )  # type: ignore[return-value]
    return _orig.orig_time_ns()


def _rewind_time() -> float:
    sched = get_active_scheduler()
    if sched is not None:
        loc = _caller_loc(sched) if sched.clock_chaos else ""
        return _handle_clock_read(
            sched, "time.time", sched.read_time_ns(loc=loc) / 1_000_000_000.0, is_int=False
        )
    return _orig.orig_time()


def _rewind_localtime(secs: float | None = None) -> time.struct_time:
    if secs is None:
        sched = get_active_scheduler()
        if sched is not None:
            loc = _caller_loc(sched) if sched.clock_chaos else ""
            _record_clock_manifest_only(sched, "time.localtime", start_depth=3)
            return _orig.orig_localtime(sched.read_time_ns(loc=loc) / 1_000_000_000.0)
    return _orig.orig_localtime(secs)


def _rewind_gmtime(secs: float | None = None) -> time.struct_time:
    if secs is None:
        sched = get_active_scheduler()
        if sched is not None:
            loc = _caller_loc(sched) if sched.clock_chaos else ""
            _record_clock_manifest_only(sched, "time.gmtime", start_depth=3)
            return _orig.orig_gmtime(sched.read_time_ns(loc=loc) / 1_000_000_000.0)
    return _orig.orig_gmtime(secs)


def _rewind_ctime(secs: float | None = None) -> str:
    if secs is None:
        sched = get_active_scheduler()
        if sched is not None:
            loc = _caller_loc(sched) if sched.clock_chaos else ""
            _record_clock_manifest_only(sched, "time.ctime", start_depth=3)
            return _orig.orig_ctime(sched.read_time_ns(loc=loc) / 1_000_000_000.0)
    return _orig.orig_ctime(secs)


def _rewind_clock_gettime_ns(clk_id: int, /) -> int:
    if isinstance(clk_id, int) and not isinstance(clk_id, bool):
        sched = get_active_scheduler()
        if sched is not None:
            if clk_id in _WALL_CLOCK_IDS:
                loc = _caller_loc(sched) if sched.clock_chaos else ""
                return _handle_clock_read(
                    sched, "time.clock_gettime_ns", sched.read_time_ns(loc=loc), is_int=True
                )  # type: ignore[return-value]
            if clk_id in _MONOTONIC_CLOCK_IDS:
                return _handle_clock_read(
                    sched, "time.clock_gettime_ns", sched.read_monotonic_ns(), is_int=True
                )  # type: ignore[return-value]
    assert _orig.orig_clock_gettime_ns is not None
    return _orig.orig_clock_gettime_ns(clk_id)


def _rewind_clock_gettime(clk_id: int, /) -> float:
    if isinstance(clk_id, int) and not isinstance(clk_id, bool):
        sched = get_active_scheduler()
        if sched is not None:
            if clk_id in _WALL_CLOCK_IDS:
                loc = _caller_loc(sched) if sched.clock_chaos else ""
                return _handle_clock_read(
                    sched,
                    "time.clock_gettime",
                    sched.read_time_ns(loc=loc) / 1_000_000_000.0,
                    is_int=False,
                )
            if clk_id in _MONOTONIC_CLOCK_IDS:
                return _handle_clock_read(
                    sched,
                    "time.clock_gettime",
                    sched.read_monotonic_ns() / 1_000_000_000.0,
                    is_int=False,
                )
    assert _orig.orig_clock_gettime is not None
    return _orig.orig_clock_gettime(clk_id)


def _rewind_strftime(format: str, t: Any = _SENTINEL, /) -> str:
    if t is _SENTINEL:
        sched = get_active_scheduler()
        if sched is not None and isinstance(format, str):
            loc = _caller_loc(sched) if sched.clock_chaos else ""
            _record_clock_manifest_only(sched, "time.strftime", start_depth=3)
            local_t = _orig.orig_localtime(sched.read_time_ns(loc=loc) / 1_000_000_000.0)
            return _orig.orig_strftime(format, local_t)
        return _orig.orig_strftime(format)
    return _orig.orig_strftime(format, t)


def _rewind_asctime(t: Any = _SENTINEL, /) -> str:
    if t is _SENTINEL:
        sched = get_active_scheduler()
        if sched is not None:
            loc = _caller_loc(sched) if sched.clock_chaos else ""
            _record_clock_manifest_only(sched, "time.asctime", start_depth=3)
            local_t = _orig.orig_localtime(sched.read_time_ns(loc=loc) / 1_000_000_000.0)
            return _orig.orig_asctime(local_t)
        return _orig.orig_asctime()
    return _orig.orig_asctime(t)


def _patched_os_stat(*args: Any, **kwargs: Any) -> Any:
    ident = _orig.orig_get_ident()
    if ident in _IN_MANIFEST_HOOK:
        return _orig.orig_os_stat(*args, **kwargs)
    raw = _orig.orig_os_stat(*args, **kwargs)
    sched = get_active_scheduler()
    if (
        sched is not None
        and not sched._should_bypass_sync()
        and (getattr(sched, "detect_fragile_asserts", False) or getattr(sched, "_clock_jumped", False))
    ):
        skip, _ = _inspect_user_caller(sched, wrapper_modules=("pathlib",), start_depth=2)
        if not skip:
            return _wrap_stat_result(raw, _TrackedNativeMtimeFloat(raw.st_mtime))
    return raw


def _patched_os_path_getmtime(filename: Any) -> float:
    ident = _orig.orig_get_ident()
    if ident in _IN_MANIFEST_HOOK:
        return _orig.orig_os_path_getmtime(filename)
    _IN_MANIFEST_HOOK.add(ident)
    try:
        raw_mtime = float(_orig.orig_os_path_getmtime(filename))
    finally:
        _IN_MANIFEST_HOOK.discard(ident)
    sched = get_active_scheduler()
    if (
        sched is not None
        and not sched._should_bypass_sync()
        and (getattr(sched, "detect_fragile_asserts", False) or getattr(sched, "_clock_jumped", False))
    ):
        skip, _ = _inspect_user_caller(sched, start_depth=2)
        if not skip:
            return _TrackedNativeMtimeFloat(raw_mtime)
    return raw_mtime


# ----------------------------------------------------------------------
# Deterministic Random, UUID, Secrets
# ----------------------------------------------------------------------


def _record_entropy_manifest(
    sched: Any,
    *,
    start_depth: int = 3,
    wrapper_modules: tuple[str, ...] = (),
) -> None:
    if sched is None or not getattr(sched, "record_manifest", False) or sched._should_bypass_sync():
        return
    rec = getattr(sched, "record_entropy_read", None)
    if rec is None:
        return
    ident = _orig.orig_get_ident()
    if ident in _IN_MANIFEST_HOOK:
        return
    skip, _ = _inspect_user_caller(
        sched, wrapper_modules=wrapper_modules, start_depth=start_depth
    )
    if skip:
        return
    _IN_MANIFEST_HOOK.add(ident)
    try:
        rec()
    finally:
        _IN_MANIFEST_HOOK.discard(ident)


def _make_global_random_wrapper(orig_method: Any) -> Any:
    def _wrapped(self: Any, *args: Any, **kwargs: Any) -> Any:
        ident = _orig.orig_get_ident()
        if ident in _IN_ENTROPY_HOOK:
            return orig_method(self, *args, **kwargs)
        _IN_ENTROPY_HOOK.add(ident)
        try:
            _record_entropy_manifest(
                get_active_scheduler(),
                start_depth=3,
                wrapper_modules=("random",),
            )
            return orig_method(self, *args, **kwargs)
        finally:
            _IN_ENTROPY_HOOK.discard(ident)

    return _wrapped


class _RewindGlobalRandom(_orig.orig_Random):
    """Routes random module calls through active scheduler user_rng when active."""

    def __init__(self) -> None:
        # Do not advance OS urandom or mutate _orig.orig_random_inst on import
        self._rewind_init_done = False
        _ORIG_RANDOM_SEED(self, 0)
        self._explicit_rng: _orig.orig_Random | None = None
        self._rewind_init_done = True

    @property
    def gauss_next(self) -> float | None:
        sched = get_active_scheduler()
        if sched is not None:
            exp = getattr(sched, "_explicit_random", None)
            if exp is not None:
                return exp.gauss_next
            return getattr(sched, "_user_gauss_next", None)
        return _orig.orig_random_inst.gauss_next

    @gauss_next.setter
    def gauss_next(self, value: float | None) -> None:
        if not getattr(self, "_rewind_init_done", False):
            return
        sched = get_active_scheduler()
        if sched is not None:
            exp = getattr(sched, "_explicit_random", None)
            if exp is not None:
                exp.gauss_next = value
            else:
                setattr(sched, "_user_gauss_next", value)
            return
        _orig.orig_random_inst.gauss_next = value

    def seed(self, a: Any = None, version: int = 2) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            if a is None:
                setattr(sched, "_explicit_random", None)
                setattr(sched, "_user_gauss_next", None)
                sched.emit_random_event("random.seed", loc=_caller_loc(sched), detail="seed=auto")
            else:
                r = _orig.orig_Random()
                r.seed(a, version=version)
                setattr(sched, "_explicit_random", r)
                sched.emit_random_event("random.seed", loc=_caller_loc(sched), detail="seed=explicit")
            return
        _orig.orig_random_inst.seed(a, version=version)

    def random(self) -> float:
        sched = get_active_scheduler()
        ident = _orig.orig_get_ident()
        already_guarded = ident in _IN_ENTROPY_HOOK
        if not already_guarded:
            _IN_ENTROPY_HOOK.add(ident)
        try:
            if sched is not None:
                if not already_guarded:
                    _record_entropy_manifest(sched, start_depth=3, wrapper_modules=("random",))
                exp = getattr(sched, "_explicit_random", None)
                if exp is not None:
                    return exp.random()
                val = sched.next_user_u64()
                return (val >> 11) * (1.0 / (1 << 53))
            return _orig.orig_random_inst.random()
        finally:
            if not already_guarded:
                _IN_ENTROPY_HOOK.discard(ident)

    def getrandbits(self, k: int) -> int:
        if k < 0:
            raise ValueError("number of bits must be non-negative")
        sched = get_active_scheduler()
        ident = _orig.orig_get_ident()
        already_guarded = ident in _IN_ENTROPY_HOOK
        if not already_guarded:
            _IN_ENTROPY_HOOK.add(ident)
        try:
            if sched is not None:
                if not already_guarded:
                    _record_entropy_manifest(sched, start_depth=3, wrapper_modules=("random",))
                exp = getattr(sched, "_explicit_random", None)
                if exp is not None:
                    return exp.getrandbits(k)
                if k == 0:
                    return 0
                words = (k + 63) // 64
                acc = 0
                for i in range(words):
                    acc |= sched.next_user_u64() << (64 * i)
                return acc & ((1 << k) - 1)
            return _orig.orig_random_inst.getrandbits(k)
        finally:
            if not already_guarded:
                _IN_ENTROPY_HOOK.discard(ident)

    def getstate(self) -> Any:
        sched = get_active_scheduler()
        if sched is not None:
            exp = getattr(sched, "_explicit_random", None)
            if exp is not None:
                return exp.getstate()
            return (3, sched._user_rng.state, getattr(sched, "_user_gauss_next", None))
        return _orig.orig_random_inst.getstate()

    def setstate(self, state: Any) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            if isinstance(state, tuple) and len(state) == 3 and isinstance(state[1], int):
                sched._user_rng.state = state[1]
                setattr(sched, "_user_gauss_next", state[2])
                setattr(sched, "_explicit_random", None)
            else:
                exp = getattr(sched, "_explicit_random", None)
                if exp is None:
                    exp = _orig.orig_Random(0)
                    setattr(sched, "_explicit_random", exp)
                exp.setstate(state)
            return
        _orig.orig_random_inst.setstate(state)


for _rand_name in _orig.orig_random_funcs:
    if _rand_name not in ("seed", "getstate", "setstate", "random", "getrandbits") and hasattr(
        _orig.orig_Random, _rand_name
    ):
        setattr(
            _RewindGlobalRandom,
            _rand_name,
            _make_global_random_wrapper(getattr(_orig.orig_Random, _rand_name)),
        )


_rewind_random_inst = _RewindGlobalRandom()
_REWIND_RANDOM_FUNCS: dict[str, Any] = {
    _name: getattr(_rewind_random_inst, _name)
    for _name in _orig.orig_random_funcs
    if hasattr(_rewind_random_inst, _name)
}


def snapshot_tempfile_state() -> tuple[Any, Any]:
    """Return current (tempfile._name_sequence, tempfile.tempdir) without mutating them."""
    return getattr(tempfile, "_name_sequence", None), getattr(tempfile, "tempdir", None)


def reset_tempfile_name_sequence() -> None:
    """Clear tempfile's cached _RandomNameSequence so the next call seeds deterministically."""
    if hasattr(tempfile, "_name_sequence"):
        tempfile._name_sequence = None


def restore_tempfile_state(state: tuple[Any, Any] | None) -> None:
    """Restore previously snapshotted (tempfile._name_sequence, tempfile.tempdir)."""
    if state is None:
        return
    prev_seq, prev_dir = state
    if hasattr(tempfile, "_name_sequence"):
        tempfile._name_sequence = prev_seq
    if hasattr(tempfile, "tempdir"):
        tempfile.tempdir = prev_dir


def snapshot_uuid_state() -> tuple[bool, Any]:
    """Return (has_last_timestamp, uuid._last_timestamp) without mutating it."""
    with _UUID1_LOCK:
        return hasattr(uuid, "_last_timestamp"), getattr(uuid, "_last_timestamp", None)


def reset_uuid_state() -> None:
    """Clear uuid._last_timestamp so virtual UUIDv1 timestamps start clean per session."""
    with _UUID1_LOCK:
        if hasattr(uuid, "_last_timestamp"):
            uuid._last_timestamp = None  # type: ignore[attr-defined]


def restore_uuid_state(state: tuple[bool, Any] | None) -> None:
    """Restore previously snapshotted uuid._last_timestamp."""
    global _SAVED_UUID_LAST_TIMESTAMP
    if state is None:
        return
    had_ts, prev_ts = state
    with _UUID1_LOCK:
        if had_ts:
            uuid._last_timestamp = prev_ts  # type: ignore[attr-defined]
            if _PATCHED and _SAVED_UUID_LAST_TIMESTAMP is not _SENTINEL:
                _SAVED_UUID_LAST_TIMESTAMP = prev_ts


def _patched_Random_init(self: Any, x: Any = None) -> None:
    if type(self) is _RewindGlobalRandom:
        return
    sched = get_active_scheduler()
    if (
        sched is not None
        and not sched._should_bypass_sync()
        and x is None
        and not isinstance(self, random.SystemRandom)
    ):
        ident = _orig.orig_get_ident()
        if ident not in _IN_ENTROPY_HOOK:
            _IN_ENTROPY_HOOK.add(ident)
            try:
                _record_entropy_manifest(sched, start_depth=3, wrapper_modules=("random",))
            finally:
                _IN_ENTROPY_HOOK.discard(ident)
        x = sched.next_user_seed(op="Random.__init__", loc=_caller_loc(sched))
    _orig.orig_Random_init(self, x)


def _patched_Random_seed(self: Any, a: Any = None, version: int = 2) -> None:
    if type(self) is _RewindGlobalRandom:
        _RewindGlobalRandom.seed(self, a, version=version)
        return
    if isinstance(self, random.SystemRandom):
        _ORIG_RANDOM_SEED(self, a, version=version)
        return
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync() and a is None:
        ident = _orig.orig_get_ident()
        if ident not in _IN_ENTROPY_HOOK:
            _IN_ENTROPY_HOOK.add(ident)
            try:
                _record_entropy_manifest(sched, start_depth=3, wrapper_modules=("random",))
            finally:
                _IN_ENTROPY_HOOK.discard(ident)
        if sched.seed_entropy:
            a = sched.next_entropy_u64()
            sched.emit_random_event("Random.seed", loc=_caller_loc(sched), detail="seed=auto")
        else:
            a = sched.next_user_seed(op="Random.seed", loc=_caller_loc(sched))
    _ORIG_RANDOM_SEED(self, a, version=version)


def _rewind_os_urandom(size: int) -> bytes:
    if not isinstance(size, int) or isinstance(size, bool):
        raise TypeError(f"an integer is required (got type {type(size).__name__})")
    if size < 0:
        raise ValueError("negative argument not allowed")
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        if _orig.orig_get_ident() not in _IN_ENTROPY_HOOK:
            _record_entropy_manifest(sched, start_depth=3)
        if sched.seed_entropy:
            data = sched.next_entropy_bytes(size)
            sched.emit_random_event("os.urandom", loc=_caller_loc(sched), detail=f"size={size}")
            return data
    return _orig.orig_os_urandom(size)


def _rewind_uuid1(node: int | None = None, clock_seq: int | None = None) -> uuid.UUID:
    sched = get_active_scheduler()
    if sched is not None:
        loc = _caller_loc(sched) if sched.clock_chaos else ""
        _record_clock_manifest_only(sched, "uuid.uuid1", start_depth=3)
        nanoseconds = sched.read_time_ns(loc=loc)
        timestamp = nanoseconds // 100 + 0x01B21DD213814000
        with _UUID1_LOCK:
            last_ts = getattr(uuid, "_last_timestamp", None)
            if last_ts is not None and timestamp <= last_ts:
                timestamp = last_ts + 1
            uuid._last_timestamp = timestamp  # type: ignore[attr-defined]
        if node is None or clock_seq is None:
            _record_entropy_manifest(sched, start_depth=3)
            draw_u64 = sched.next_entropy_u64 if sched.seed_entropy else sched.next_user_u64
            if clock_seq is None:
                clock_seq = draw_u64() & 0x3FFF
            if node is None:
                node = (draw_u64() & 0xFFFFFFFFFFFF) | (1 << 40)
            sched.emit_random_event("uuid.uuid1", loc=_caller_loc(sched))
        time_low = timestamp & 0xFFFFFFFF
        time_mid = (timestamp >> 32) & 0xFFFF
        time_hi_version = (timestamp >> 48) & 0x0FFF
        clock_seq_low = clock_seq & 0xFF
        clock_seq_hi_variant = (clock_seq >> 8) & 0x3F
        return uuid.UUID(
            fields=(time_low, time_mid, time_hi_version, clock_seq_hi_variant, clock_seq_low, node),
            version=1,
        )
    return _orig.orig_uuid1(node=node, clock_seq=clock_seq)


def _rewind_uuid4() -> uuid.UUID:
    sched = get_active_scheduler()
    if sched is not None:
        _record_entropy_manifest(sched, start_depth=3)
        if sched.seed_entropy:
            hi = sched.next_entropy_u64()
            lo = sched.next_entropy_u64()
        else:
            hi = sched.next_user_u64()
            lo = sched.next_user_u64()
        raw = hi.to_bytes(8, "big") + lo.to_bytes(8, "big")
        sched.emit_random_event("uuid.uuid4", loc=_caller_loc(sched))
        return uuid.UUID(bytes=raw, version=4)
    return _orig.orig_uuid4()


def _make_u64_bits_fn(draw_u64: Callable[[], int]) -> Callable[[int], int]:
    def _bits(k: int) -> int:
        if k <= 0:
            return 0
        if k <= 64:
            return draw_u64() & ((1 << k) - 1)
        acc = 0
        shift = 0
        while shift < k:
            acc |= draw_u64() << shift
            shift += 64
        return acc & ((1 << k) - 1)

    return _bits


def _rewind_uuid7() -> uuid.UUID:
    sched = get_active_scheduler()
    if sched is not None:
        _record_entropy_manifest(sched, start_depth=3)
        ts_ms = int(sched.read_time_ns(loc="") // 1_000_000)
        draw_u64 = sched.next_entropy_u64 if sched.seed_entropy else sched.next_user_u64
        rand_bits = _make_u64_bits_fn(draw_u64)
        sched.emit_random_event("uuid.uuid7", loc=_caller_loc(sched))
        return deterministic_uuid7(timestamp_ms=ts_ms, rand_bits_fn=rand_bits)
    if _ORIG_UUID7 is not None:
        return _ORIG_UUID7()
    return deterministic_uuid7(timestamp_ms=int(_orig.orig_time_ns() // 1_000_000))


rewind_uuid7 = _rewind_uuid7


def _secrets_token_bytes_impl(sched: Any, nbytes: int | None) -> bytes:
    n = 32 if nbytes is None else nbytes
    if n < 0:
        raise ValueError("negative argument not allowed")
    if sched.seed_entropy:
        out_bytes = sched.next_entropy_bytes(n)
    else:
        out = bytearray()
        while len(out) < n:
            out.extend(sched.next_user_u64().to_bytes(8, "little"))
        out_bytes = bytes(out[:n])
    sched.emit_random_event("secrets.token_bytes", loc=_caller_loc(sched))
    return out_bytes


def _rewind_secrets_token_bytes(nbytes: int | None = None) -> bytes:
    sched = get_active_scheduler()
    if sched is not None:
        out_bytes = _secrets_token_bytes_impl(sched, nbytes)
        _record_entropy_manifest(sched, start_depth=3)
        return out_bytes
    return _orig.orig_secrets_token_bytes(nbytes)


def _rewind_secrets_token_hex(nbytes: int | None = None) -> str:
    sched = get_active_scheduler()
    if sched is not None:
        out_bytes = _secrets_token_bytes_impl(sched, nbytes)
        _record_entropy_manifest(sched, start_depth=3)
        return out_bytes.hex()
    return _orig.orig_secrets_token_hex(nbytes)


def _rewind_secrets_token_urlsafe(nbytes: int | None = None) -> str:
    sched = get_active_scheduler()
    if sched is not None:
        out_bytes = _secrets_token_bytes_impl(sched, nbytes)
        _record_entropy_manifest(sched, start_depth=3)
        return base64.urlsafe_b64encode(out_bytes).rstrip(b"=").decode("ascii")
    return _orig.orig_secrets_token_urlsafe(nbytes)


def _rewind_secrets_randbelow(exclusive_upper_bound: int) -> int:
    sched = get_active_scheduler()
    if sched is not None:
        if exclusive_upper_bound <= 0:
            raise ValueError("Upper bound must be positive.")
        exclusive_upper_bound.bit_length()
        _record_entropy_manifest(sched, start_depth=3)
        sched.emit_random_event("secrets.randbelow", loc=_caller_loc(sched))
        if sched.seed_entropy:
            return sched.next_entropy_bound(exclusive_upper_bound)
        return sched.next_user_bound(exclusive_upper_bound)
    return _orig.orig_secrets_randbelow(exclusive_upper_bound)


def _rewind_secrets_choice(seq: Any) -> Any:
    sched = get_active_scheduler()
    if sched is not None:
        if not seq:
            raise IndexError("Cannot choose from an empty sequence")
        _record_entropy_manifest(sched, start_depth=3)
        sched.emit_random_event("secrets.choice", loc=_caller_loc(sched))
        if sched.seed_entropy:
            return seq[sched.next_entropy_bound(len(seq))]
        return seq[sched.next_user_bound(len(seq))]
    return _orig.orig_secrets_choice(seq)


def _rewind_secrets_randbits(k: int) -> int:
    sched = get_active_scheduler()
    if sched is not None:
        if k < 0:
            raise ValueError("number of bits must be non-negative")
        _record_entropy_manifest(sched, start_depth=3)
        sched.emit_random_event("secrets.randbits", loc=_caller_loc(sched))
        draw_u64 = sched.next_entropy_u64 if sched.seed_entropy else sched.next_user_u64
        return _make_u64_bits_fn(draw_u64)(k)
    if _ORIG_SECRETS_RANDBITS is not None:
        return _ORIG_SECRETS_RANDBITS(k)
    return random.SystemRandom().getrandbits(k)


class RewindThreadPoolExecutor(_orig.orig_ThreadPoolExecutor):  # type: ignore[misc]
    """Resource-leak-tracked wrapper for concurrent.futures.ThreadPoolExecutor."""

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            sched.register_thread_pool(self, loc=_caller_loc(sched))

    def submit(self, fn: Any, /, *args: Any, **kwargs: Any) -> Any:
        sched = get_active_scheduler()
        if sched is None or not sched.check_resource_leaks or sched._should_bypass_sync():
            return super().submit(fn, *args, **kwargs)
        submit_loc = _external_caller_loc(sched)

        def _rewind_wrapped_fn(*w_args: Any, **w_kwargs: Any) -> Any:
            if sched._should_bypass_sync() or not sched.check_resource_leaks:
                return fn(*w_args, **w_kwargs)
            worker_ident = _orig.orig_get_ident()
            ctx_before = _snapshot_contextvars()
            tls_before = _snapshot_thread_locals()
            sched.check_worker_context_before(
                worker_ident=worker_ident,
                ctx_before=ctx_before,
                tls_before=tls_before,
                loc=submit_loc,
            )

            def _invoke_inner() -> Any:
                return fn(*w_args, **w_kwargs)

            try:
                return _invoke_inner()
            finally:
                ctx_after = _snapshot_contextvars()
                tls_after = _snapshot_thread_locals()
                sched.record_worker_context_after(
                    worker_ident=worker_ident,
                    ctx_before=ctx_before,
                    ctx_after=ctx_after,
                    tls_before=tls_before,
                    tls_after=tls_after,
                    loc=submit_loc,
                )

        return super().submit(_rewind_wrapped_fn, *args, **kwargs)


def _external_call(fn: Any) -> Any:
    @functools.wraps(fn)
    def wrapped(*args: Any, **kwargs: Any) -> Any:
        sched = get_active_scheduler()
        if sched is None or sched._should_bypass_sync():
            return fn(*args, **kwargs)
        sched.enter_external_wait()
        try:
            return fn(*args, **kwargs)
        finally:
            sched.exit_external_wait()
    return wrapped


# Virtual back-off between cooperative retries (SQLite's own busy-handler delays, in ns). It only
# advances the clock when no other managed thread could run; otherwise the turn simply moves on.
_COOP_RETRY_BACKOFF_NS = (
    1_000_000, 2_000_000, 5_000_000, 10_000_000, 15_000_000, 20_000_000,
    25_000_000, 25_000_000, 25_000_000, 50_000_000, 50_000_000, 100_000_000,
)


def _coop_retry_yield(sched: Any, loc: str, attempt: int, deadline_ns: int | None) -> bool:
    """Hand the turn away before retrying a non-blocking native attempt.

    Returns True when virtual time advanced across the yield, i.e. no other managed thread was
    runnable and only something outside the process can still unblock the caller.
    """
    step_ns = _COOP_RETRY_BACKOFF_NS[min(attempt, len(_COOP_RETRY_BACKOFF_NS) - 1)]
    if deadline_ns is not None:
        step_ns = max(1, min(step_ns, deadline_ns - sched.virtual_time_ns))
    before_ns = sched.virtual_time_ns
    sched.selector_yield(loc=loc, step_ns=step_ns)
    return sched.virtual_time_ns > before_ns


_SSL_TIMEOUT_MESSAGES = {
    "do_handshake": "The handshake operation timed out",
    "write": "The write operation timed out",
    "send": "The write operation timed out",
}


def _cooperative_ssl_method(method: Any) -> Any:
    """Wrap a blocking ssl.SSLSocket method so it never blocks natively while holding the turn.

    With other managed threads alive (one of them may be the TLS peer), the call runs non-blocking;
    on SSLWantRead/SSLWantWrite the turn is handed away and the same call (same bytes for writes) is
    retried until it completes or the socket's own timeout expires in virtual time. Sockets the user
    made non-blocking, unwrapped sockets and single-thread sessions keep the native call.
    """
    external = _external_call(method)
    timeout_msg = _SSL_TIMEOUT_MESSAGES.get(method.__name__, "The read operation timed out")

    @functools.wraps(method)
    def wrapped(self: Any, *args: Any, **kwargs: Any) -> Any:
        sched = get_active_scheduler()
        if (
            sched is None
            or sched._should_bypass_sync()
            or sched.live_thread_count <= 1
            or getattr(self, "_sslobj", None) is None
            or sched.get_managed_thread() is None
        ):
            return external(self, *args, **kwargs)
        orig_timeout = self.gettimeout()
        if orig_timeout is not None and orig_timeout <= 0:
            return external(self, *args, **kwargs)
        deadline_ns: int | None = None
        if orig_timeout is not None and math.isfinite(orig_timeout):
            deadline_ns = sched.virtual_time_ns + max(1, math.ceil(orig_timeout * 1_000_000_000))
        loc = _caller_loc(sched)
        attempt = 0
        try:
            self.settimeout(0.0)
            while True:
                want_write = False
                sched.enter_external_wait()
                try:
                    return method(self, *args, **kwargs)
                except ssl.SSLWantReadError:
                    pass
                except ssl.SSLWantWriteError:
                    want_write = True
                finally:
                    sched.exit_external_wait()
                if sched.live_thread_count <= 1:
                    # Nothing in-process is left to unblock us: wait natively for the remaining budget.
                    if deadline_ns is None:
                        self.settimeout(None)
                    else:
                        remaining_s = (deadline_ns - sched.virtual_time_ns) / 1_000_000_000.0
                        if remaining_s <= 0:
                            raise TimeoutError(timeout_msg)
                        self.settimeout(remaining_s)
                    return external(self, *args, **kwargs)
                if deadline_ns is not None and sched.virtual_time_ns >= deadline_ns:
                    raise TimeoutError(timeout_msg)
                if _coop_retry_yield(sched, loc, attempt, deadline_ns):
                    attempt += 1
                    # Only an out-of-process peer can make progress: give it a short real window.
                    try:
                        if want_write:
                            _orig.orig_select_select([], [self], [], 0.001)
                        else:
                            _orig.orig_select_select([self], [], [], 0.001)
                    except (OSError, ValueError):
                        pass
                else:
                    attempt = 0
        finally:
            try:
                self.settimeout(orig_timeout)
            except OSError:
                pass

    return wrapped


class _ProcessManager(_orig.orig_ExecutorManagerThread):
    _is_rewind_internal = True

    def __init__(self, executor: Any) -> None:
        super().__init__(executor)
        self._started = _orig.orig_Event()

    def run(self) -> None:
        ident = _orig.orig_get_ident()
        register_internal_os_thread(ident)
        try:
            super().run()
        finally:
            unregister_internal_os_thread(ident)


class RewindProcessPoolExecutor(_orig.orig_ProcessPoolExecutor):
    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        # The manager runs outside the scheduler and must use native synchronization.
        self._work_ids = _orig.orig_SimpleQueue()
        self._idle_worker_semaphore._cond = _orig.orig_Condition(_orig.orig_Lock())

    shutdown = _external_call(_orig.orig_ProcessPoolExecutor.shutdown)


_COOP_SQLITE_CONN_CLASSES: dict[type, type] = {}
_COOP_SQLITE_CURSOR_CLASSES: dict[type, type] = {}


# Calls that fail with SQLITE_BUSY before changing anything, so re-issuing the same call is exactly
# what SQLite's own busy handler would have done. executescript (earlier statements already ran) and
# backup (retries natively itself) are not in this set; executemany is decided per connection below.
_SQLITE_RETRY_SAFE_CALLS = frozenset(("execute", "commit", "rollback"))


def _sqlite_busy_ms(timeout_s: float) -> int:
    if not math.isfinite(timeout_s):
        return 2**31 - 1 if timeout_s > 0 else 0
    return max(0, min(2**31 - 1, int(timeout_s * 1000)))


def _sqlite_owner_conn(fn: Any) -> Any:
    """The cooperative connection behind a bound Connection/Cursor method, or None."""
    obj = getattr(fn, "__self__", None)
    if obj is not None and _orig._sqlite3 is not None and isinstance(obj, _orig._sqlite3.Cursor):
        obj = getattr(obj, "connection", None)
    if obj is None or getattr(obj, "_rewind_busy_timeout_s", None) is None:
        return None
    return obj


def _sqlite_set_native_busy_ms(conn: Any, ms: int) -> None:
    if getattr(conn, "_rewind_native_busy_ms", None) == ms:
        return
    try:
        cur = _orig._sqlite3.Connection.cursor(conn, _orig._sqlite3.Cursor)
        try:
            _orig._sqlite3.Cursor.execute(cur, f"PRAGMA busy_timeout = {int(ms)}")
        finally:
            cur.close()
        conn._rewind_native_busy_ms = ms
    except Exception:
        pass  # closed connection or wrong thread: the real call reports it


def _sqlite_is_busy(exc: BaseException) -> bool:
    code = getattr(exc, "sqlite_errorcode", None)  # 3.11+
    if isinstance(code, int):
        return (code & 0xFF) in (5, 6)  # SQLITE_BUSY, SQLITE_LOCKED
    msg = str(exc)
    return "database is locked" in msg or "database table is locked" in msg


def _sqlite_retry_safe(conn: Any, name: str) -> bool:
    if name in _SQLITE_RETRY_SAFE_CALLS:
        return True
    if name != "executemany":
        return False
    # Inside one transaction the first row takes the write lock, so BUSY means nothing was applied.
    # In autocommit mode each row commits on its own and a retry would duplicate rows.
    try:
        if conn.in_transaction:
            return True
        autocommit = getattr(conn, "autocommit", None)  # 3.12+; -1 means legacy control
        if autocommit is True:
            return False
        if autocommit is False:
            return True
        return conn.isolation_level is not None
    except Exception:
        return False


def _sqlite_cooperative_call(fn: Any, *args: Any, **kwargs: Any) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return fn(*args, **kwargs)
    conn = _sqlite_owner_conn(fn)
    if conn is not None:
        timeout_s = conn._rewind_busy_timeout_s
        coop = (
            sched.live_thread_count > 1
            and sched.get_managed_thread() is not None
            and _sqlite_retry_safe(conn, getattr(fn, "__name__", ""))
        )
        # Never wait natively on a lock another managed thread may hold: busy timeout 0 while cooperating.
        _sqlite_set_native_busy_ms(conn, 0 if coop else _sqlite_busy_ms(timeout_s))
        if coop:
            return _sqlite_retry_until_deadline(sched, conn, timeout_s, fn, args, kwargs)
    if getattr(sched, "live_thread_count", 0) <= 1:
        return fn(*args, **kwargs)
    sched.enter_external_wait()
    try:
        return fn(*args, **kwargs)
    finally:
        sched.exit_external_wait()


def _sqlite_retry_until_deadline(
    sched: Any, conn: Any, timeout_s: float, fn: Any, args: tuple[Any, ...], kwargs: dict[str, Any]
) -> Any:
    """Retry a BUSY SQLite call, handing the turn away between attempts, until the connection's
    timeout expires in virtual time; then raise SQLite's own "database is locked" error."""
    deadline_ns: int | None = None
    if math.isfinite(timeout_s):
        deadline_ns = sched.virtual_time_ns + max(0, math.ceil(timeout_s * 1_000_000_000))
    loc = _caller_loc(sched)
    attempt = 0
    while True:
        sched.enter_external_wait()
        try:
            return fn(*args, **kwargs)
        except _orig._sqlite3.OperationalError as exc:
            if not _sqlite_is_busy(exc) or (deadline_ns is not None and sched.virtual_time_ns >= deadline_ns):
                raise
        finally:
            sched.exit_external_wait()
        if sched.live_thread_count <= 1:
            # Nobody in-process is left to release the lock: wait natively for the remaining budget.
            remaining_s = math.inf if deadline_ns is None else (deadline_ns - sched.virtual_time_ns) / 1e9
            _sqlite_set_native_busy_ms(conn, _sqlite_busy_ms(remaining_s))
            return fn(*args, **kwargs)
        if _coop_retry_yield(sched, loc, attempt, deadline_ns):
            attempt += 1
            _orig.orig_sleep(0.001)  # only an out-of-process lock holder can progress: give it real time
        else:
            attempt = 0


def _get_coop_sqlite_cursor_cls(base_cls: type) -> type:
    cached = _COOP_SQLITE_CURSOR_CLASSES.get(base_cls)
    if cached is not None:
        return cached

    class _CoopSqliteCursor(base_cls):  # type: ignore[valid-type, misc]
        def execute(self, *args: Any, **kwargs: Any) -> Any:
            return _sqlite_cooperative_call(super().execute, *args, **kwargs)

        def executemany(self, *args: Any, **kwargs: Any) -> Any:
            return _sqlite_cooperative_call(super().executemany, *args, **kwargs)

        def executescript(self, *args: Any, **kwargs: Any) -> Any:
            return _sqlite_cooperative_call(super().executescript, *args, **kwargs)

    _CoopSqliteCursor.__name__ = f"_RewindCoop{base_cls.__name__}"
    _COOP_SQLITE_CURSOR_CLASSES[base_cls] = _CoopSqliteCursor
    return _CoopSqliteCursor


def _get_coop_sqlite_conn_cls(base_cls: type) -> type:
    cached = _COOP_SQLITE_CONN_CLASSES.get(base_cls)
    if cached is not None:
        return cached
    default_cursor_cls = _get_coop_sqlite_cursor_cls(_orig._sqlite3.Cursor)

    class _CoopSqliteConnection(base_cls):  # type: ignore[valid-type, misc]
        def cursor(self, factory: Any = None) -> Any:
            if factory is None:
                return super().cursor(default_cursor_cls)
            if isinstance(factory, type) and issubclass(factory, _orig._sqlite3.Cursor):
                return super().cursor(_get_coop_sqlite_cursor_cls(factory))
            return super().cursor(factory)

        def execute(self, *args: Any, **kwargs: Any) -> Any:
            return _sqlite_cooperative_call(super().execute, *args, **kwargs)

        def executemany(self, *args: Any, **kwargs: Any) -> Any:
            return _sqlite_cooperative_call(super().executemany, *args, **kwargs)

        def executescript(self, *args: Any, **kwargs: Any) -> Any:
            return _sqlite_cooperative_call(super().executescript, *args, **kwargs)

        def commit(self) -> Any:
            return _sqlite_cooperative_call(super().commit)

        def rollback(self) -> Any:
            return _sqlite_cooperative_call(super().rollback)

        def backup(self, target: Any, *args: Any, **kwargs: Any) -> Any:
            if hasattr(target, "_conn") and type(target).__name__ == "_ShufflingConnectionProxy":
                target = target._conn
            sched = get_active_scheduler()
            if (
                sched is None
                or sched._should_bypass_sync()
                or getattr(sched, "live_thread_count", 0) <= 1
            ):
                return super().backup(target, *args, **kwargs)
            progress = kwargs.get("progress")
            progress_pos = False
            if progress is None and len(args) >= 2:
                progress = args[1]
                progress_pos = True
            if callable(progress):
                orig_progress = progress

                def _wrapped_progress(*pargs: Any, **pkwargs: Any) -> Any:
                    sched.exit_external_wait()
                    try:
                        return orig_progress(*pargs, **pkwargs)
                    finally:
                        sched.enter_external_wait()

                if progress_pos:
                    args = (args[0], _wrapped_progress, *args[2:])
                else:
                    kwargs = dict(kwargs)
                    kwargs["progress"] = _wrapped_progress
            return _sqlite_cooperative_call(super().backup, target, *args, **kwargs)

    _CoopSqliteConnection.__name__ = f"_RewindCoop{base_cls.__name__}"
    _COOP_SQLITE_CONN_CLASSES[base_cls] = _CoopSqliteConnection
    return _CoopSqliteConnection


def _patched_sqlite3_connect(*args: Any, **kwargs: Any) -> Any:
    connect_kwargs = dict(kwargs)
    if (
        get_active_scheduler() is not None
        and _orig._sqlite3 is not None
        and len(args) < 5
    ):
        base_factory = connect_kwargs.get("factory", _orig._sqlite3.Connection)
        if isinstance(base_factory, type) and issubclass(base_factory, _orig._sqlite3.Connection):
            connect_kwargs["factory"] = _get_coop_sqlite_conn_cls(base_factory)
    conn = _sqlite_cooperative_call(_orig.orig_sqlite3_connect, *args, **connect_kwargs)
    coop_cls = connect_kwargs.get("factory")
    if coop_cls in _COOP_SQLITE_CONN_CLASSES.values() and isinstance(conn, coop_cls):
        # Remember the user's busy timeout: _sqlite_cooperative_call enforces it in virtual time while
        # other managed threads may hold the lock, and natively (unchanged) in single-thread sections.
        try:
            timeout_s = float(args[1] if len(args) > 1 else kwargs.get("timeout", 5.0))
        except (TypeError, ValueError):
            timeout_s = 5.0
        try:
            conn._rewind_busy_timeout_s = timeout_s
            conn._rewind_native_busy_ms = _sqlite_busy_ms(timeout_s)
        except AttributeError:
            pass
    if is_sota_enabled():
        cfg = get_sota_config()
        if cfg.sql_row_shuffle or cfg.detect_wal_residue:
            db_path = str(args[0]) if args else str(kwargs.get("database", ""))
            shuffler = SqlRowShuffler(seed=cfg.seed) if cfg.sql_row_shuffle else None
            wal = get_active_wal_detector() if cfg.detect_wal_residue else None
            if shuffler is not None:
                conn = shuffler.wrap_connection(conn, db_path=db_path, wal_detector=wal)
            elif wal is not None:
                wal.track_connection(conn, db_path)
    return conn


def _is_native_condition_future(fut: Any) -> bool:
    if getattr(fut, "_rewind_process_future", False):
        return True
    cond = getattr(fut, "_condition", None)
    return (
        cond is not None
        and not isinstance(cond, RewindCondition)
        and isinstance(cond, _orig.orig_Condition)
    )


def _parse_future_wait_timeout(
    args: tuple[Any, ...], kwargs: dict[str, Any]
) -> tuple[bool, Any]:
    if not kwargs:
        if not args:
            return True, None
        if len(args) == 1:
            return True, args[0]
        return False, None
    if not args and len(kwargs) == 1 and "timeout" in kwargs:
        return True, kwargs["timeout"]
    return False, None


def _wait_process_future_cooperatively(
    fut: Any,
    sched: Any,
    timeout: float | None,
    *,
    loc: str = "",
) -> bool:
    done_ev = _orig.orig_Event()

    def _on_done(_f: Any) -> None:
        done_ev.set()

    on_done_cb = _InternalCfWaiterCallback(_on_done)
    add_cb = getattr(fut, "add_done_callback", None)
    if callable(add_cb):
        add_cb(on_done_cb)
    cond = getattr(fut, "_condition", None)
    real_endtime = (
        _orig.orig_monotonic() + timeout
        if (timeout is not None and math.isfinite(timeout))
        else None
    )
    delay = 0.001
    sched.enter_external_wait()
    try:
        while not done_ev.is_set() and not fut.done():
            if real_endtime is not None and _orig.orig_monotonic() >= real_endtime:
                return bool(done_ev.is_set() or fut.done())
            if not sched.has_other_runnable_threads() and sched.has_timed_threads():
                sched.touch_external_wait()
                if sched._abort_requested:
                    raise RewindAbortError()
                sched.selector_yield(loc=loc, step_ns=1_000_000)
                continue
            expired, delay = _real_wait_step(sched, real_endtime, delay, done_ev.wait, loc=loc)
            if expired:
                return bool(done_ev.is_set() or fut.done())
        return True
    finally:
        sched.exit_external_wait()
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


def _merge_cf_done_vc(fut: Any, sched: Any) -> None:
    if sched is not None and not sched._should_bypass_sync() and fut.done() and not fut.cancelled():
        snap = getattr(fut, "_rewind_cf_done_vc", None)
        if snap is not None:
            sched.hb_merge_get(snap)


def _wrap_future_wait(method: Any) -> Any:
    external = _external_call(method)

    @functools.wraps(method)
    def wait(self: Any, *args: Any, **kwargs: Any) -> Any:
        is_proc_future = bool(getattr(self, "_rewind_process_future", False))
        sched = get_active_scheduler()
        if (
            sched is not None
            and not sched._should_bypass_sync()
            and sched.get_managed_thread() is not None
            and _is_native_condition_future(self)
        ):
            parsed, timeout_val = _parse_future_wait_timeout(args, kwargs)
            if parsed and (
                timeout_val is None
                or (
                    isinstance(timeout_val, (int, float))
                    and not math.isnan(timeout_val)
                    and timeout_val > 0
                )
            ):
                eff_timeout: float | None = (
                    None
                    if (timeout_val is None or math.isinf(timeout_val))
                    else float(timeout_val)
                )
                if not self.done():
                    if is_proc_future:
                        if sched.live_thread_count <= 1:
                            try:
                                return external(self, *args, **kwargs)
                            finally:
                                _merge_cf_done_vc(self, sched)
                        completed = _wait_process_future_cooperatively(
                            self,
                            sched,
                            eff_timeout,
                            loc=_external_caller_loc(sched),
                        )
                    else:
                        completed = sched.wait_native_cf_future(
                            self,
                            timeout=eff_timeout,
                            loc=_external_caller_loc(sched),
                        )
                    try:
                        if completed or self.done():
                            return method(self, *args, **kwargs)
                        return method(self, 0)
                    finally:
                        _merge_cf_done_vc(self, sched)
        fn = external if is_proc_future else method
        try:
            return fn(self, *args, **kwargs)
        finally:
            _merge_cf_done_vc(self, get_active_scheduler())

    return wait


@functools.wraps(_orig.orig_Future_set_result)
def _patched_Future_set_result(self: Any, result: Any) -> Any:
    sched = get_active_scheduler()
    if (
        sched is not None
        and (sched.detect_races or sched.detect_check_then_act)
        and not sched._should_bypass_sync()
        and not hasattr(self, "_rewind_cf_done_vc")
    ):
        self._rewind_cf_done_vc = sched.hb_snapshot_put()
    res = _orig.orig_Future_set_result(self, result)
    if sched is not None and not sched._should_bypass_sync():
        sched.notify_native_cf_future(self)
    return res


@functools.wraps(_orig.orig_Future_set_exception)
def _patched_Future_set_exception(self: Any, exception: Any) -> Any:
    sched = get_active_scheduler()
    if (
        sched is not None
        and (sched.detect_races or sched.detect_check_then_act)
        and not sched._should_bypass_sync()
        and not hasattr(self, "_rewind_cf_done_vc")
    ):
        self._rewind_cf_done_vc = sched.hb_snapshot_put()
    res = _orig.orig_Future_set_exception(self, exception)
    if sched is not None and not sched._should_bypass_sync():
        sched.notify_native_cf_future(self)
    return res


@functools.wraps(_orig.orig_Future_cancel)
def _patched_Future_cancel(self: Any) -> Any:
    res = _orig.orig_Future_cancel(self)
    if res:
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            sched.notify_native_cf_future(self)
    return res


@functools.wraps(_orig.orig_Future_set_running_or_notify_cancel)
def _patched_Future_set_running_or_notify_cancel(self: Any) -> Any:
    res = _orig.orig_Future_set_running_or_notify_cancel(self)
    if not res:
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            sched.notify_native_cf_future(self)
    return res


_CF_FUTURE_SEQ_LOCK = _orig.orig_Lock()
_CF_FUTURE_NEXT_SEQ = 0
_UNSESSIONED_CF_FUTURE_SEQS_LOCK = _orig.orig_Lock()
_UNSESSIONED_CF_FUTURE_SEQS: dict[int, int] = {}
_UNSESSIONED_NONWEAK_SEQS: collections.deque[tuple[Any, int]] = collections.deque(maxlen=64)
_CF_SCHED_UNSET: Any = object()


def _next_cf_future_seq() -> int:
    global _CF_FUTURE_NEXT_SEQ
    with _CF_FUTURE_SEQ_LOCK:
        _CF_FUTURE_NEXT_SEQ += 1
        return _CF_FUTURE_NEXT_SEQ


def _cleanup_unsessioned_cf_seq(raw_id: int) -> None:
    with _UNSESSIONED_CF_FUTURE_SEQS_LOCK:
        _UNSESSIONED_CF_FUTURE_SEQS.pop(raw_id, None)


def _get_unsessioned_cf_future_seq(fut: Any) -> int:
    raw_id = id(fut)
    with _UNSESSIONED_CF_FUTURE_SEQS_LOCK:
        seq = _UNSESSIONED_CF_FUTURE_SEQS.get(raw_id)
        if seq is not None:
            return seq
        seq = _next_cf_future_seq()
        try:
            _orig.orig_weakref_finalize(fut, _cleanup_unsessioned_cf_seq, raw_id)
            _UNSESSIONED_CF_FUTURE_SEQS[raw_id] = seq
            return seq
        except TypeError:
            for item, item_seq in _UNSESSIONED_NONWEAK_SEQS:
                if item is fut:
                    return item_seq
            _UNSESSIONED_NONWEAK_SEQS.append((fut, seq))
            return seq


def _has_cf_future_identity(fut: Any, sched: Any) -> bool:
    if getattr(fut, "_rewind_cf_seq", None) is not None:
        return True
    if getattr(fut, "_rewind_id", None) is not None:
        return True
    if sched is not None and not sched._should_bypass_sync():
        return sched.get_cf_future_id(fut) is not None
    return False


def _cf_future_sort_key(fut: Any, sched: Any = _CF_SCHED_UNSET) -> tuple[int, int]:
    seq = getattr(fut, "_rewind_cf_seq", None)
    if seq is not None:
        return (0, int(seq))
    rid = getattr(fut, "_rewind_id", None)
    if rid is not None:
        return (1, int(rid))
    if sched is _CF_SCHED_UNSET:
        sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        snum = sched.get_cf_future_id(fut)
        if snum is None:
            snum = sched.register_cf_future(fut)
        return (2, int(snum))
    return (3, _get_unsessioned_cf_future_seq(fut))


_SET_ITERATOR_TYPES: tuple[type, ...] = _orig.orig_set_iterator_types


def _prepare_cf_futures(
    fs: Any,
    sched: Any,
    *,
    op: str,
    deduplicate: bool = True,
) -> list[Any]:
    is_set_iter = isinstance(fs, _SET_ITERATOR_TYPES)
    is_unordered = is_set_iter or (
        isinstance(fs, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset))
        and not isinstance(fs, _DeterministicTaskSet)
    )
    if is_unordered:
        raw_iter = (
            _orig.orig_builtins_set.__iter__(fs)
            if isinstance(fs, _orig.orig_builtins_set)
            else (
                _orig.orig_builtins_frozenset.__iter__(fs)
                if isinstance(fs, _orig.orig_builtins_frozenset)
                else fs
            )
        )
        items = _orig.orig_builtins_list(raw_iter)
    else:
        raw_items = _orig.orig_builtins_list(fs)
        if deduplicate:
            try:
                items = _orig.orig_builtins_list(dict.fromkeys(raw_items))
            except TypeError:
                items = []
                for item in raw_items:
                    if item not in items:
                        items.append(item)
        else:
            items = raw_items
    if sched is not None and not sched._should_bypass_sync() and items:
        unregistered = [f for f in items if not _has_cf_future_identity(f, sched)]
        if is_unordered and len(unregistered) >= 2:
            sched.report_non_replayable_cf_futures(
                count=len(unregistered),
                op=op,
                loc=_external_caller_loc(sched),
            )
        elif unregistered:
            sched.register_cf_futures_ordered(unregistered)
    return sorted(items, key=lambda f: _cf_future_sort_key(f, sched))


def _patched_Future_init(self: Any) -> None:
    _orig.orig_Future_init(self)
    sched = get_active_scheduler()
    caller_frame = sys._getframe(1)
    caller_mod = caller_frame.f_globals.get("__name__")
    if caller_mod == "concurrent.futures.process":
        self._condition = _orig.orig_Condition(_orig.orig_raw_RLock())
        self._rewind_process_future = True
    elif (
        caller_mod == "concurrent.futures.thread"
        and sched is not None
        and not sched._should_bypass_sync()
    ):
        executor = caller_frame.f_locals.get("self")
        ex_threads = getattr(executor, "_threads", None) if executor is not None else None
        if ex_threads and any(
            getattr(t, "ident", None) is not None
            and t.is_alive()
            and not sched.is_managed_os_thread(t.ident)
            for t in list(ex_threads)
        ):
            self._condition = _orig.orig_Condition(_orig.orig_raw_RLock())
    seq = _next_cf_future_seq()
    self._rewind_cf_seq = seq
    if sched is not None and not sched._should_bypass_sync():
        self._rewind_id = sched.register_cf_future(self)
    else:
        self._rewind_id = seq


def _acquire_futures_sort_key(fut: Any, sched: Any) -> tuple[int, tuple[int, int]]:
    return (
        1 if _is_native_condition_future(fut) else 0,
        _cf_future_sort_key(fut, sched),
    )


def _partition_acquire_futures(futures: Iterable[Any]) -> tuple[list[Any], list[Any]]:
    managed: list[Any] = []
    native: list[Any] = []
    for future in futures:
        if _is_native_condition_future(future):
            native.append(future)
        else:
            managed.append(future)
    return managed, native


def _patched_AcquireFutures_init(self: Any, futures: Any) -> None:
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        prepared = _prepare_cf_futures(
            futures, sched, op="futures.acquire", deduplicate=False
        )
        self.futures = sorted(
            prepared, key=lambda f: _acquire_futures_sort_key(f, sched)
        )
    else:
        self.futures = sorted(
            futures, key=lambda f: _acquire_futures_sort_key(f, None)
        )


def _patched_AcquireFutures_enter(self: Any) -> None:
    managed, native = _partition_acquire_futures(self.futures)
    acquired_managed: list[Any] = []
    acquired_native: list[Any] = []
    try:
        for future in managed:
            future._condition.acquire()
            acquired_managed.append(future)
        for future in native:
            future._condition.acquire()
            acquired_native.append(future)
    except BaseException:
        for future in reversed(acquired_native):
            try:
                future._condition.release()
            except Exception:
                pass
        for future in reversed(acquired_managed):
            try:
                future._condition.release()
            except Exception:
                pass
        raise


def _patched_AcquireFutures_exit(self: Any, *args: Any) -> None:
    managed, native = _partition_acquire_futures(self.futures)
    first_exc: BaseException | None = None
    for future in reversed(native):
        try:
            future._condition.release()
        except BaseException as exc:
            if first_exc is None:
                first_exc = exc
    for future in reversed(managed):
        try:
            future._condition.release()
        except BaseException as exc:
            if first_exc is None:
                first_exc = exc
    if first_exc is not None:
        raise first_exc


def _patched_Future_invoke_callbacks(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        if (
            (sched.detect_races or sched.detect_check_then_act)
            and not self.cancelled()
            and not hasattr(self, "_rewind_cf_done_vc")
        ):
            self._rewind_cf_done_vc = sched.hb_snapshot_put()
        sched.notify_native_cf_future(self)
    raw_callbacks = list(self._done_callbacks)
    internal_cbs = [cb for cb in raw_callbacks if is_internal_cf_waiter(cb)]
    user_cbs = [cb for cb in raw_callbacks if not is_internal_cf_waiter(cb)]
    if internal_cbs:
        for cb in internal_cbs:
            try:
                cb(self)
            except Exception:
                pass
        if (
            sched is None
            or sched._should_bypass_sync()
            or sched.get_managed_thread() is None
            or len(user_cbs) <= 1
        ):
            logger = getattr(concurrent.futures._base, "LOGGER", None)
            for callback in user_cbs:
                try:
                    callback(self)
                except Exception:
                    if logger is not None:
                        logger.exception("exception calling callback for %r", self)
            return
    elif (
        sched is None
        or sched._should_bypass_sync()
        or sched.get_managed_thread() is None
        or len(user_cbs) <= 1
    ):
        _orig.orig_Future_invoke_callbacks(self)
        return
    res_id = sched.get_cf_future_label(self)
    if not getattr(sched, "asyncio_order_chaos", False):
        # Future.add_done_callback documents registration order; only the opt-in chaos mode permutes.
        sched.emit_futures_event(
            op="futures.callbacks",
            res_id=res_id,
            detail=f"count={len(user_cbs)}",
            loc=_external_caller_loc(sched),
        )
        ordered = user_cbs
    else:
        ordered = sched.permute_futures(
            user_cbs,
            op="futures.callbacks",
            res_id=res_id,
            loc=_external_caller_loc(sched),
        )
    logger = getattr(concurrent.futures._base, "LOGGER", None)
    for callback in ordered:
        try:
            callback(self)
        except Exception:
            if logger is not None:
                logger.exception("exception calling callback for %r", self)


def _patched_yield_finished_futures(fs: list[Any], waiter: Any, ref_collect: Any) -> Any:
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync() and len(fs) > 1:
        unregistered = [f for f in fs if not _has_cf_future_identity(f, sched)]
        if unregistered:
            sched.register_cf_futures_ordered(unregistered)
        fs.sort(key=lambda f: _cf_future_sort_key(f, sched))
        labels_by_id = {id(f): sched.get_cf_future_label(f) for f in fs}
        fs[:] = sched.permute_futures(
            fs,
            op="futures.as_completed",
            res_id="as_completed",
            loc=_external_caller_loc(sched),
            label_fn=lambda f: labels_by_id[id(f)],
        )
    assert _orig.orig_cf_yield_finished_futures is not None
    return _orig.orig_cf_yield_finished_futures(fs, waiter, ref_collect)  # type: ignore[misc]


class _ProcessWaitEvent(_orig.RawEvent):
    @_external_call
    def wait(
        self,
        timeout: float | None = None,
        *,
        real_endtime: float | None = None,
    ) -> bool:
        sched = get_active_scheduler()
        if sched is None or sched._should_bypass_sync():
            if real_endtime is not None and math.isfinite(real_endtime):
                rem = max(0.0, real_endtime - _orig.orig_monotonic())
                eff_bypass = rem if timeout is None else min(float(timeout), rem)
                return super().wait(eff_bypass)
            return super().wait(timeout)
        if timeout is not None:
            if not isinstance(timeout, (int, float)):
                return super().wait(timeout)
            if math.isnan(timeout) or timeout <= 0:
                return self.is_set()
        if real_endtime is None:
            real_endtime = (
                _orig.orig_monotonic() + float(timeout)
                if (timeout is not None and math.isfinite(timeout))
                else None
            )
        elif not math.isfinite(real_endtime):
            real_endtime = None
        delay = 0.001
        loc = _external_caller_loc(sched)
        while not self.is_set():
            if real_endtime is not None and _orig.orig_monotonic() >= real_endtime:
                return self.is_set()
            if not sched.has_other_runnable_threads() and sched.has_timed_threads():
                sched.touch_external_wait()
                if sched._abort_requested:
                    raise RewindAbortError()
                sched.selector_yield(loc=loc, step_ns=1_000_000)
                continue
            expired, delay = _real_wait_step(
                sched, real_endtime, delay, super().wait, loc=loc
            )
            if expired:
                return self.is_set()
        return True


def _patched_create_and_install_waiters(fs: Any, return_when: Any) -> Any:
    waiter = _orig.orig_create_and_install_waiters(fs, return_when)
    # All future conditions are still held here, before any worker can signal.
    cf_base = concurrent.futures._base
    pending_fs = [
        f
        for f in fs
        if f._state not in (cf_base.CANCELLED_AND_NOTIFIED, cf_base.FINISHED)
    ]
    if any(getattr(f, "_rewind_process_future", False) for f in pending_fs):
        waiter.event = _ProcessWaitEvent()
        if hasattr(waiter, "lock"):
            waiter.lock = _orig.orig_Lock()
    elif any(_is_native_condition_future(f) for f in pending_fs):
        waiter.event = _orig.orig_Event()
        if hasattr(waiter, "lock"):
            waiter.lock = _orig.orig_Lock()
        waiter._rewind_native_waiter = True
    return waiter


def _remove_cf_waiter_from_futures(fs: Iterable[Any], waiter: Any, sched: Any) -> None:
    aborted = bool(sched is not None and getattr(sched, "_abort_requested", False))
    for f in fs:
        if _is_native_condition_future(f) or not aborted:
            try:
                with f._condition:
                    if waiter in f._waiters:
                        f._waiters.remove(waiter)
            except Exception:
                pass


def _patched_cf_wait(
    fs: Any,
    timeout: float | None = None,
    return_when: str = concurrent.futures._base.ALL_COMPLETED,
) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_cf_base_wait(fs, timeout=timeout, return_when=return_when)
    cf_base = concurrent.futures._base
    fs_det = _DeterministicTaskSet(
        _prepare_cf_futures(fs, sched, op="futures.wait", deduplicate=True)
    )

    def _finish(done_set: set[Any]) -> Any:
        sorted_done = sorted(done_set, key=lambda f: _cf_future_sort_key(f, sched))
        sorted_not_done = [f for f in fs_det if f not in done_set]
        for f in sorted_done:
            _merge_cf_done_vc(f, sched)
        sched.emit_futures_wait_event(
            done_count=len(sorted_done),
            total_count=len(fs_det),
            loc=_external_caller_loc(sched),
        )
        return cf_base.DoneAndNotDoneFutures(
            _DeterministicTaskSet(sorted_done),
            _DeterministicTaskSet(sorted_not_done),
        )

    early_done = False
    with cf_base._AcquireFutures(fs_det):
        done_set = _orig.orig_builtins_set(
            f
            for f in fs_det
            if f._state in (cf_base.CANCELLED_AND_NOTIFIED, cf_base.FINISHED)
        )
        if return_when == cf_base.FIRST_COMPLETED and done_set:
            early_done = True
        elif return_when == cf_base.FIRST_EXCEPTION and done_set:
            done_ordered = sorted(done_set, key=lambda f: _cf_future_sort_key(f, sched))
            for f in done_ordered:
                if hasattr(f, "_exception"):
                    if f._state != cf_base.CANCELLED_AND_NOTIFIED and f._exception is not None:
                        early_done = True
                        break
                elif not f.cancelled() and f.exception() is not None:
                    early_done = True
                    break
        if not early_done and len(done_set) == len(fs_det):
            early_done = True
        if not early_done:
            waiter = cf_base._create_and_install_waiters(fs_det, return_when)

    if early_done:
        return _finish(done_set)

    try:
        if getattr(waiter, "_rewind_native_waiter", False):
            sched.wait_native_cf_futures(
                fs_det,
                waiter.event,
                timeout=timeout,
                loc=_external_caller_loc(sched),
            )
        else:
            waiter.event.wait(timeout)
    finally:
        _remove_cf_waiter_from_futures(fs_det, waiter, sched)

    done_set.update(waiter.finished_futures)
    return _finish(done_set)


def _iter_cf_as_completed(
    fs_det: _DeterministicTaskSet,
    timeout: float | None,
) -> Iterator[Any]:
    cf_base = concurrent.futures._base
    sched = get_active_scheduler()
    if timeout is not None:
        if isinstance(timeout, (int, float)) and math.isinf(timeout) and timeout > 0:
            eff_timeout: float | None = None
        else:
            eff_timeout = float(timeout)
    else:
        eff_timeout = None
    if eff_timeout is not None:
        virt_end_time = eff_timeout + time.monotonic()
        real_end_time: float | None = (
            eff_timeout + _orig.orig_monotonic() if math.isfinite(eff_timeout) else eff_timeout
        )
    else:
        virt_end_time = 0.0
        real_end_time = None
    total_futures = len(fs_det)
    with cf_base._AcquireFutures(fs_det):
        finished_list = [
            f
            for f in fs_det
            if f._state in (cf_base.CANCELLED_AND_NOTIFIED, cf_base.FINISHED)
        ]
        finished_raw = _orig.orig_builtins_set(finished_list)
        pending = _DeterministicTaskSet(f for f in fs_det if f not in finished_raw)
        waiter = cf_base._create_and_install_waiters(fs_det, cf_base._AS_COMPLETED)
    is_process_waiter = isinstance(waiter.event, _ProcessWaitEvent)
    is_native_waiter = bool(getattr(waiter, "_rewind_native_waiter", False))
    uses_real_deadline = is_process_waiter or is_native_waiter
    try:
        yield from cf_base._yield_finished_futures(
            finished_list, waiter, ref_collect=(fs_det,)
        )
        while pending:
            wait_real_endtime: float | None = None
            if eff_timeout is None:
                wait_timeout: float | None = None
            elif math.isnan(eff_timeout):
                raise TimeoutError(
                    f"{len(pending)} (of {total_futures}) futures unfinished"
                )
            elif uses_real_deadline:
                assert real_end_time is not None
                real_rem = real_end_time - _orig.orig_monotonic()
                if is_process_waiter:
                    wait_timeout = real_rem
                else:
                    virt_rem = virt_end_time - time.monotonic()
                    wait_timeout = min(real_rem, virt_rem)
                if wait_timeout < 0:
                    raise TimeoutError(
                        f"{len(pending)} (of {total_futures}) futures unfinished"
                    )
                wait_real_endtime = (
                    real_end_time if math.isfinite(real_end_time) else None
                )
            else:
                wait_timeout = virt_end_time - time.monotonic()
                if wait_timeout < 0:
                    raise TimeoutError(
                        f"{len(pending)} (of {total_futures}) futures unfinished"
                    )
            if (
                is_native_waiter
                and sched is not None
                and not sched._should_bypass_sync()
            ):
                wait_ok = sched.wait_native_cf_futures(
                    list(pending),
                    waiter.event,
                    timeout=wait_timeout,
                    loc=_external_caller_loc(sched),
                    real_endtime=wait_real_endtime,
                )
            elif is_process_waiter:
                wait_ok = waiter.event.wait(
                    wait_timeout,
                    real_endtime=wait_real_endtime,
                )
            else:
                wait_ok = waiter.event.wait(wait_timeout)
            with waiter.lock:
                finished_list = waiter.finished_futures
                waiter.finished_futures = []
                waiter.event.clear()
            if eff_timeout is not None and not wait_ok and not finished_list:
                raise TimeoutError(
                    f"{len(pending)} (of {total_futures}) futures unfinished"
                )
            finished_list.reverse()
            yield from cf_base._yield_finished_futures(
                finished_list, waiter, ref_collect=(fs_det, pending)
            )
    finally:
        _remove_cf_waiter_from_futures(fs_det, waiter, sched)


def _patched_cf_as_completed(fs: Any, timeout: float | None = None) -> Iterator[Any]:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_cf_as_completed(fs, timeout=timeout)
    fs_det = _DeterministicTaskSet(
        _prepare_cf_futures(fs, sched, op="futures.as_completed", deduplicate=True)
    )
    return _iter_cf_as_completed(fs_det, timeout)


# ----------------------------------------------------------------------
# External-Boundary Hooks (Network Sockets & Subprocesses)
# ----------------------------------------------------------------------


def _register_weak_socket_entry(
    table: dict[int, Any], lock: Any, sock: Any
) -> None:
    if sock is None:
        return
    sk = id(sock)
    try:
        ref: Any = weakref.ref(sock)
        _orig.orig_weakref_finalize(
            sock,
            lambda _k=sk, _r=ref, _t=table, _l=lock: _unregister_weak_socket_ref(_t, _l, _k, _r),
        )
    except TypeError:
        ref = sock
    with lock:
        table[sk] = ref


def _unregister_weak_socket_ref(
    table: dict[int, Any], lock: Any, sock_key: int, expected_ref: Any
) -> None:
    with lock:
        if table.get(sock_key) is expected_ref:
            table.pop(sock_key, None)


def _unregister_weak_socket_entry(
    table: dict[int, Any], lock: Any, sock: Any
) -> None:
    if sock is None:
        return
    sk = id(sock)
    with lock:
        cur = table.get(sk)
        if cur is None:
            return
        cur_obj = cur() if isinstance(cur, weakref.ReferenceType) else cur
        if cur_obj is sock or cur_obj is None:
            table.pop(sk, None)


def _is_weak_socket_entry(
    table: dict[int, Any], lock: Any, sock: Any
) -> bool:
    if sock is None:
        return False
    sk = id(sock)
    with lock:
        cur = table.get(sk)
    if cur is None:
        return False
    if isinstance(cur, weakref.ReferenceType):
        return cur() is sock
    return cur is sock


def _register_internal_wire_socket(sock: Any) -> None:
    _register_weak_socket_entry(_INTERNAL_WIRE_SOCKETS, _INTERNAL_WIRE_SOCKETS_LOCK, sock)


def _unregister_internal_wire_socket_ref(sock_key: int, expected_ref: Any) -> None:
    _unregister_weak_socket_ref(_INTERNAL_WIRE_SOCKETS, _INTERNAL_WIRE_SOCKETS_LOCK, sock_key, expected_ref)


def _unregister_internal_wire_socket(sock: Any) -> None:
    _unregister_weak_socket_entry(_INTERNAL_WIRE_SOCKETS, _INTERNAL_WIRE_SOCKETS_LOCK, sock)


def _register_loop_self_pipe_sockets(loop: Any) -> None:
    if loop is None:
        return
    _register_internal_wire_socket(getattr(loop, "_ssock", None))
    _register_internal_wire_socket(getattr(loop, "_csock", None))


def _unregister_loop_self_pipe_sockets(ssock: Any, csock: Any) -> None:
    _unregister_internal_wire_socket(ssock)
    _unregister_internal_wire_socket(csock)


def _is_internal_wire_socket(sock: Any) -> bool:
    return _is_weak_socket_entry(_INTERNAL_WIRE_SOCKETS, _INTERNAL_WIRE_SOCKETS_LOCK, sock)


def _is_listening_socket(sock: Any) -> bool:
    return _is_weak_socket_entry(_LISTENING_SOCKETS, _LISTENING_SOCKETS_LOCK, sock)


def _is_connected_endpoint_socket(sock: Any) -> bool:
    return _is_weak_socket_entry(
        _CONNECTED_ENDPOINT_SOCKETS, _CONNECTED_ENDPOINT_SOCKETS_LOCK, sock
    )


def _is_connected_socket(sock: Any) -> bool:
    getpeername = getattr(sock, "getpeername", None)
    if not callable(getpeername):
        return False
    try:
        getpeername()
        return True
    except OSError:
        return False


def _is_eligible_select_replay_socket(sock: Any) -> bool:
    if not isinstance(sock, socket.socket):
        return False
    if _is_internal_wire_socket(sock) or _is_listening_socket(sock):
        return False
    if _is_connected_endpoint_socket(sock) or _is_connected_socket(sock):
        return True
    try:
        return (sock.type & socket.SOCK_DGRAM) == socket.SOCK_DGRAM
    except Exception:
        return False


def _prepare_select_replay_targets(wire: Any, items: Iterable[Any]) -> None:
    if not wire.has_replay_session:
        return
    for item in items:
        if not isinstance(item, socket.socket):
            continue
        if _is_internal_wire_socket(item) or _is_listening_socket(item):
            continue
        if wire.is_virtual_socket(item) or wire.is_closed_virtual_socket(item):
            continue
        if _is_eligible_select_replay_socket(item):
            wire.ensure_replay_socket(item)


def _extract_host_port(address: Any) -> tuple[str, Any]:
    if isinstance(address, tuple) and len(address) >= 2:
        return str(address[0]), address[1]
    if isinstance(address, bytes):
        return address.decode("utf-8", errors="replace"), None
    return str(address), None


def _format_cmd(cmd_arg: Any) -> str:
    if isinstance(cmd_arg, (list, tuple)):
        return " ".join(str(x) for x in cmd_arg)
    if isinstance(cmd_arg, bytes):
        return cmd_arg.decode("utf-8", errors="replace")
    return str(cmd_arg)


def _patched_socket_init(self: Any, *args: Any, **kwargs: Any) -> None:
    _orig.orig_socket_init(self, *args, **kwargs)
    sched = get_active_scheduler()
    if (
        sched is not None
        and not sched._should_bypass_sync()
        and (
            sched.check_resource_leaks
            or getattr(sched, "detect_port_leaks", False)
            or getattr(sched, "record_manifest", False)
        )
    ):
        sched.register_socket(self, loc=_external_caller_loc(sched))


def _patched_socket_bind(self: Any, address: Any) -> Any:
    sched = get_active_scheduler()
    host, port = _extract_host_port(address)
    loc = _external_caller_loc(sched) if sched is not None else ""
    if sched is not None and sched.external_io_enabled:
        if isinstance(port, int) and not isinstance(port, bool) and port > 0:
            sched.on_external_net_bind(host=host, port=port, loc=loc)
    res = _orig.orig_socket_bind(self, address)
    if sched is not None and not sched._should_bypass_sync():
        on_bind = getattr(sched, "on_socket_bind", None)
        if on_bind is not None:
            try:
                actual_host, actual_port = _extract_host_port(self.getsockname())
            except Exception:
                actual_host, actual_port = host, port
            req_port = port if isinstance(port, int) and not isinstance(port, bool) else None
            act_port = (
                actual_port
                if isinstance(actual_port, int) and not isinstance(actual_port, bool)
                else None
            )
            on_bind(self, actual_host, act_port, requested_port=req_port, loc=loc)
    return res


def _patched_socket_listen(self: Any, *args: Any) -> None:
    _orig.orig_socket_listen(self, *args)
    if not _is_internal_wire_socket(self):
        _register_weak_socket_entry(_LISTENING_SOCKETS, _LISTENING_SOCKETS_LOCK, self)
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        on_listen = getattr(sched, "on_socket_listen", None)
        if on_listen is not None:
            on_listen(self, loc=_external_caller_loc(sched))


def _run_socket_connect_with_audit(
    sched: Any,
    connect_fn: Callable[[], Any],
    *,
    host: str,
    port: Any,
    loc: str,
    on_connect: Any,
) -> Any:
    """Execute a socket connect while recording endpoint attempts in the manifest."""
    if on_connect is None:
        return connect_fn()
    port_val = port if isinstance(port, int) and not isinstance(port, bool) else None
    try:
        res = connect_fn()
    except OSError:
        manifest = getattr(sched, "manifest", None)
        if manifest is not None and str(host or "").strip():
            manifest.record_network_endpoint(
                host, port_val, "connect", loopback_owned_by_tree=False
            )
        raise
    on_connect(host, port_val, loc=loc)
    return res


_NET_CONNECT_INPROGRESS_ERRNOS = frozenset(
    err
    for err in (
        getattr(errno, "EINPROGRESS", None),
        getattr(errno, "EALREADY", None),
        getattr(errno, "EWOULDBLOCK", None),
        getattr(errno, "EAGAIN", None),
    )
    if isinstance(err, int)
)


def _patched_socket_connect(self: Any, address: Any) -> Any:
    if _is_internal_wire_socket(self):
        return _orig.orig_socket_connect(self, address)
    sota_cfg = get_sota_config() if is_sota_enabled() else None
    if sota_cfg is not None and sota_cfg.net_replay:
        get_active_wire_controller().replay_connect(
            self, address, protocol=WireProtocol.TCP
        )
        return None
    sched = get_active_scheduler()
    if sched is None:
        try:
            res = _orig.orig_socket_connect(self, address)
        except OSError as exc:
            if (
                sota_cfg is not None
                and sota_cfg.net_record
                and exc.errno in _NET_CONNECT_INPROGRESS_ERRNOS
            ):
                get_active_wire_controller().get_or_assign_conn_id(self)
            raise
        if sota_cfg is not None and sota_cfg.net_record:
            get_active_wire_controller().get_or_assign_conn_id(self)
        return res
    ident = _orig.orig_get_ident()
    in_create_conn = ident in _IN_CREATE_CONNECTION
    host, port = _extract_host_port(address)
    loc = _external_caller_loc(sched)
    if sched.external_io_enabled and not in_create_conn:
        sched.on_external_net_connect(host=host, port=port, loc=loc)
    on_connect = (
        None
        if (in_create_conn or sched._should_bypass_sync())
        else getattr(sched, "on_socket_connect", None)
    )
    try:
        res = _run_socket_connect_with_audit(
            sched,
            lambda: _orig.orig_socket_connect(self, address),
            host=host,
            port=port,
            loc=loc,
            on_connect=on_connect,
        )
    except OSError as exc:
        if (
            sota_cfg is not None
            and sota_cfg.net_record
            and exc.errno in _NET_CONNECT_INPROGRESS_ERRNOS
        ):
            get_active_wire_controller().get_or_assign_conn_id(self)
        raise
    if sota_cfg is not None and sota_cfg.net_record:
        get_active_wire_controller().get_or_assign_conn_id(self)
    return res


def _patched_socket_connect_ex(self: Any, address: Any) -> int:
    if _is_internal_wire_socket(self):
        return _orig.orig_socket_connect_ex(self, address)
    sota_cfg = get_sota_config() if is_sota_enabled() else None
    if sota_cfg is not None and sota_cfg.net_replay:
        try:
            get_active_wire_controller().replay_connect(
                self, address, protocol=WireProtocol.TCP
            )
        except OSError as exc:
            return exc.errno if exc.errno is not None else errno.ENETUNREACH
        return 0
    sched = get_active_scheduler()
    if sched is None:
        res = _orig.orig_socket_connect_ex(self, address)
        if (
            sota_cfg is not None
            and sota_cfg.net_record
            and (res == 0 or res in _NET_CONNECT_INPROGRESS_ERRNOS)
        ):
            get_active_wire_controller().get_or_assign_conn_id(self)
        return res
    ident = _orig.orig_get_ident()
    in_create_conn = ident in _IN_CREATE_CONNECTION
    host, port = _extract_host_port(address)
    loc = _external_caller_loc(sched)
    if sched.external_io_enabled and not in_create_conn:
        sched.on_external_net_connect(host=host, port=port, loc=loc)
    on_connect = (
        None
        if (in_create_conn or sched._should_bypass_sync())
        else getattr(sched, "on_socket_connect", None)
    )
    res = _orig.orig_socket_connect_ex(self, address)
    if (
        sota_cfg is not None
        and sota_cfg.net_record
        and (res == 0 or res in _NET_CONNECT_INPROGRESS_ERRNOS)
    ):
        get_active_wire_controller().get_or_assign_conn_id(self)
    if on_connect is not None:
        port_val = port if isinstance(port, int) and not isinstance(port, bool) else None
        if res == 0 or res == getattr(errno, "EINPROGRESS", 115):
            on_connect(host, port_val, loc=loc)
        else:
            manifest = getattr(sched, "manifest", None)
            if manifest is not None and str(host or "").strip():
                manifest.record_network_endpoint(
                    host, port_val, "connect", loopback_owned_by_tree=False
                )
    return res


def _patched_socket_close(self: Any) -> Any:
    if _is_internal_wire_socket(self):
        return _orig.orig_socket_close(self)
    io_refs = getattr(self, "_io_refs", 0)
    has_open_io_refs = (
        isinstance(io_refs, int) and not isinstance(io_refs, bool) and io_refs > 0
    )
    try:
        self._closed = True
    except AttributeError:
        pass
    if has_open_io_refs:
        return None
    _unregister_weak_socket_entry(_LISTENING_SOCKETS, _LISTENING_SOCKETS_LOCK, self)
    _unregister_weak_socket_entry(
        _CONNECTED_ENDPOINT_SOCKETS, _CONNECTED_ENDPOINT_SOCKETS_LOCK, self
    )
    sota_cfg = get_sota_config() if is_sota_enabled() else None
    if sota_cfg is not None and sota_cfg.net_replay:
        try:
            get_active_wire_controller().close_virtual_socket(self)
        finally:
            _orig.orig_socket_close(self)
        return None
    if sota_cfg is not None and sota_cfg.net_record:
        try:
            get_active_wire_controller().release_recorded_socket(self)
        finally:
            _orig.orig_socket_close(self)
        return None
    return _orig.orig_socket_close(self)


def _after_socket_accept(server_sock: Any, accepted: Any) -> Any:
    if not (isinstance(accepted, tuple) and len(accepted) == 2):
        return accepted
    conn, addr = accepted
    if not _is_internal_wire_socket(server_sock):
        _register_weak_socket_entry(
            _CONNECTED_ENDPOINT_SOCKETS, _CONNECTED_ENDPOINT_SOCKETS_LOCK, conn
        )
        sota_cfg = get_sota_config() if is_sota_enabled() else None
        if sota_cfg is not None and sota_cfg.net_replay:
            get_active_wire_controller().register_replay_endpoint(
                conn, address=addr, protocol=WireProtocol.TCP
            )
    return accepted


def _patched_socket_socketpair(*args: Any, **kwargs: Any) -> tuple[Any, Any]:
    assert _orig.orig_socket_socketpair is not None
    a, b = _orig.orig_socket_socketpair(*args, **kwargs)
    if _orig.orig_get_ident() not in _IN_MAKE_SELF_PIPE:
        _register_weak_socket_entry(
            _CONNECTED_ENDPOINT_SOCKETS, _CONNECTED_ENDPOINT_SOCKETS_LOCK, a
        )
        _register_weak_socket_entry(
            _CONNECTED_ENDPOINT_SOCKETS, _CONNECTED_ENDPOINT_SOCKETS_LOCK, b
        )
        sota_cfg = get_sota_config() if is_sota_enabled() else None
        if sota_cfg is not None and sota_cfg.net_replay:
            wire = get_active_wire_controller()
            wire.register_replay_endpoint(a)
            wire.register_replay_endpoint(b)
    return a, b


def _patched_socket_accept(self: Any) -> Any:
    sched = get_active_scheduler()
    use_coop, orig_timeout = _should_coop_socket_io(self, sched)
    if not use_coop:
        return _after_socket_accept(self, _orig.orig_socket_accept(self))
    assert sched is not None

    deadline_ns = _compute_socket_deadline_ns(sched, orig_timeout)
    loc = _caller_loc(sched)
    poll_timeout = min(0.001, orig_timeout) if orig_timeout is not None else 0.001
    try:
        while True:
            self.settimeout(poll_timeout)
            try:
                return _after_socket_accept(self, _orig.orig_socket_accept(self))
            except (TimeoutError, socket.timeout):
                if _should_abort_coop_socket_poll(sched):
                    if deadline_ns is not None:
                        rem = (deadline_ns - sched.virtual_time_ns) / 1_000_000_000.0
                        if rem <= 0:
                            raise TimeoutError("timed out")
                        self.settimeout(rem)
                    else:
                        self.settimeout(None)
                    return _after_socket_accept(self, _orig.orig_socket_accept(self))
                if deadline_ns is not None:
                    remaining_ns = deadline_ns - sched.virtual_time_ns
                    if remaining_ns <= 0:
                        raise TimeoutError("timed out")
                    step_ns = min(1_000_000, remaining_ns)
                else:
                    step_ns = 1_000_000
                try:
                    self.settimeout(orig_timeout)
                except OSError:
                    pass
                sched.selector_yield(loc=loc, step_ns=step_ns)
    finally:
        try:
            self.settimeout(orig_timeout)
        except OSError:
            pass


def _cooperative_socket_recv(
    self: Any, recv_fn: Callable[[], Any], flags: int = 0
) -> Any:
    sched = get_active_scheduler()
    use_coop, orig_timeout = _should_coop_socket_io(self, sched, flags)
    if not use_coop:
        return recv_fn()
    assert sched is not None

    deadline_ns = _compute_socket_deadline_ns(sched, orig_timeout)
    loc = _caller_loc(sched)
    poll_timeout = min(0.001, orig_timeout) if orig_timeout is not None else 0.001
    try:
        while True:
            self.settimeout(poll_timeout)
            try:
                return recv_fn()
            except (TimeoutError, socket.timeout):
                if _should_abort_coop_socket_poll(sched):
                    if deadline_ns is not None:
                        rem = (deadline_ns - sched.virtual_time_ns) / 1_000_000_000.0
                        if rem <= 0:
                            raise TimeoutError("timed out")
                        self.settimeout(rem)
                    else:
                        self.settimeout(None)
                    return recv_fn()
                if deadline_ns is not None:
                    remaining_ns = deadline_ns - sched.virtual_time_ns
                    if remaining_ns <= 0:
                        raise TimeoutError("timed out")
                    step_ns = min(1_000_000, remaining_ns)
                else:
                    step_ns = 1_000_000
                try:
                    self.settimeout(orig_timeout)
                except OSError:
                    pass
                sched.selector_yield(loc=loc, step_ns=step_ns)
    finally:
        try:
            self.settimeout(orig_timeout)
        except OSError:
            pass


def _patched_socket_recv(self: Any, bufsize: int, flags: int = 0) -> bytes:
    if _is_internal_wire_socket(self):
        return _orig.orig_socket_recv(self, bufsize, flags)
    sota_cfg = get_sota_config() if is_sota_enabled() else None
    if sota_cfg is not None and sota_cfg.net_replay:
        return get_active_wire_controller().replay_recv(
            self, bufsize, flags=flags, protocol=WireProtocol.TCP
        )
    req_bufsize = operator.index(bufsize)
    if req_bufsize <= 0:
        return _orig.orig_socket_recv(self, bufsize, flags)
    eff_bufsize = req_bufsize
    is_peek = bool(flags & getattr(socket, "MSG_PEEK", 0))
    sched = get_active_scheduler()
    if (
        sched is not None
        and not sched._should_bypass_sync()
        and sched.get_managed_thread() is not None
        and sched.inject_tcp_partial_read
        and (self.type & socket.SOCK_STREAM) == socket.SOCK_STREAM
        and self.type != socket.SOCK_DGRAM
        and flags == 0
        and req_bufsize > 1
    ):
        eff_bufsize = sched.next_tcp_partial_read_cap(req_bufsize, loc=_external_caller_loc(sched))
    record_wire = bool(sota_cfg is not None and sota_cfg.net_record)
    try:
        data = _cooperative_socket_recv(
            self, lambda: _orig.orig_socket_recv(self, eff_bufsize, flags), flags=flags
        )
    except OSError as exc:
        if record_wire:
            if isinstance(exc, BlockingIOError) or exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                wire = get_active_wire_controller()
                wire.record(
                    wire.get_or_assign_conn_id(self),
                    WireProtocol.TCP,
                    WireDirection.INBOUND,
                    b"",
                    peek=is_peek,
                    outcome="would_block",
                )
            elif isinstance(exc, (TimeoutError, socket.timeout)):
                wire = get_active_wire_controller()
                wire.record(
                    wire.get_or_assign_conn_id(self),
                    WireProtocol.TCP,
                    WireDirection.INBOUND,
                    b"",
                    peek=is_peek,
                    outcome="timeout",
                )
        raise
    if record_wire:
        wire = get_active_wire_controller()
        wire.record(
            wire.get_or_assign_conn_id(self),
            WireProtocol.TCP,
            WireDirection.INBOUND,
            data,
            peek=is_peek,
            outcome="data" if data else "eof",
        )
    return data


def _patched_socket_recv_into(self: Any, buffer: Any, nbytes: int = 0, flags: int = 0) -> int:
    if _is_internal_wire_socket(self):
        return _orig.orig_socket_recv_into(self, buffer, nbytes, flags)
    req_n = validate_recv_into_args(buffer, nbytes)
    sota_cfg = get_sota_config() if is_sota_enabled() else None
    if sota_cfg is not None and sota_cfg.net_replay:
        return get_active_wire_controller().replay_recv_into(
            self, buffer, nbytes, flags=flags, protocol=WireProtocol.TCP
        )
    if req_n == 0:
        return _orig.orig_socket_recv_into(self, buffer, nbytes, flags)
    eff_nbytes = nbytes
    is_peek = bool(flags & getattr(socket, "MSG_PEEK", 0))
    sched = get_active_scheduler()
    if (
        sched is not None
        and not sched._should_bypass_sync()
        and sched.get_managed_thread() is not None
        and sched.inject_tcp_partial_read
        and (self.type & socket.SOCK_STREAM) == socket.SOCK_STREAM
        and self.type != socket.SOCK_DGRAM
        and flags == 0
        and req_n > 1
    ):
        eff_nbytes = sched.next_tcp_partial_read_cap(req_n, loc=_external_caller_loc(sched))
    record_wire = bool(sota_cfg is not None and sota_cfg.net_record)
    try:
        count = _cooperative_socket_recv(
            self, lambda: _orig.orig_socket_recv_into(self, buffer, eff_nbytes, flags), flags=flags
        )
    except OSError as exc:
        if record_wire:
            if isinstance(exc, BlockingIOError) or exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                wire = get_active_wire_controller()
                wire.record(
                    wire.get_or_assign_conn_id(self),
                    WireProtocol.TCP,
                    WireDirection.INBOUND,
                    b"",
                    peek=is_peek,
                    outcome="would_block",
                )
            elif isinstance(exc, (TimeoutError, socket.timeout)):
                wire = get_active_wire_controller()
                wire.record(
                    wire.get_or_assign_conn_id(self),
                    WireProtocol.TCP,
                    WireDirection.INBOUND,
                    b"",
                    peek=is_peek,
                    outcome="timeout",
                )
        raise
    if record_wire:
        wire = get_active_wire_controller()
        if count > 0:
            with memoryview(buffer).cast("B") as view:
                payload = bytes(view[:count])
            outcome = "data"
        else:
            payload = b""
            outcome = "eof"
        wire.record(
            wire.get_or_assign_conn_id(self),
            WireProtocol.TCP,
            WireDirection.INBOUND,
            payload,
            peek=is_peek,
            outcome=outcome,
        )
    return count


def _is_socket_would_block_error(exc: BaseException) -> bool:
    if isinstance(exc, (TimeoutError, socket.timeout, BlockingIOError)):
        return True
    if isinstance(exc, OSError):
        return exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK)
    return False


def _should_coop_socket_io(self: Any, sched: Any, flags: int = 0) -> tuple[bool, float | None]:
    if (
        sched is None
        or sched._should_bypass_sync()
        or sched.live_thread_count <= 1
        or sched.get_managed_thread() is None
    ):
        return False, None
    dontwait = getattr(socket, "MSG_DONTWAIT", 0)
    if dontwait and (flags & dontwait):
        return False, None
    orig_timeout = self.gettimeout()
    if orig_timeout is not None and orig_timeout <= 0:
        return False, orig_timeout
    return True, orig_timeout


def _should_abort_coop_socket_poll(sched: Any) -> bool:
    return (
        sched.live_thread_count <= 1
        or sched._should_bypass_sync()
        or sched.get_managed_thread() is None
    )


def _should_coop_socket_send(self: Any, sched: Any, flags: int) -> tuple[bool, float | None]:
    return _should_coop_socket_io(self, sched, flags)


def _compute_socket_deadline_ns(sched: Any, orig_timeout: float | None) -> int | None:
    if orig_timeout is not None and math.isfinite(orig_timeout):
        return sched.virtual_time_ns + max(1, math.ceil(orig_timeout * 1_000_000_000))
    return None


def _cooperative_socket_send_wait_step(
    self: Any,
    sched: Any,
    loc: str,
    deadline_ns: int | None,
) -> None:
    if deadline_ns is not None:
        remaining_ns = deadline_ns - sched.virtual_time_ns
        if remaining_ns <= 0:
            raise TimeoutError("timed out") from None
        step_ns = min(1_000_000, remaining_ns)
    else:
        step_ns = 1_000_000

    before_ns = sched.virtual_time_ns
    has_other_runnable = False
    try:
        has_other_runnable = bool(sched.has_other_runnable_threads())
    except Exception:
        has_other_runnable = False
    sched.selector_yield(loc=loc, step_ns=step_ns)
    if (
        not has_other_runnable
        and sched.virtual_time_ns > before_ns
        and (deadline_ns is None or sched.virtual_time_ns < deadline_ns)
    ):
        try:
            _orig.orig_select_select([], [self], [], 0.001)
        except (OSError, ValueError, TypeError, AttributeError):
            pass


def _cooperative_socket_send_impl(
    self: Any,
    data: Any,
    flags: int,
    *,
    send_all: bool,
    record_wire: bool = False,
) -> int:
    with memoryview(data).cast("B") as view:
        total = view.nbytes
        sched = get_active_scheduler()
        use_coop, orig_timeout = _should_coop_socket_send(self, sched, flags)
        if not use_coop:
            if send_all:
                _ORIG_SOCKET_SENDALL(self, data, flags)
                sent_total = total
            else:
                sent_total = _ORIG_SOCKET_SEND(self, data, flags)
            if record_wire and sent_total > 0:
                wire = get_active_wire_controller()
                wire.record(
                    wire.get_or_assign_conn_id(self),
                    WireProtocol.TCP,
                    WireDirection.OUTBOUND,
                    bytes(view[:sent_total]),
                )
            return sent_total
        assert sched is not None

        if total == 0:
            return int(_ORIG_SOCKET_SEND(self, data, flags))

        deadline_ns = _compute_socket_deadline_ns(sched, orig_timeout)
        loc = _caller_loc(sched)
        offset = 0
        try:
            needs_poll_timeout = True
            while offset < total:
                if needs_poll_timeout:
                    self.settimeout(0.0)
                    needs_poll_timeout = False
                chunk = view[offset:] if send_all else data
                try:
                    sent = int(_ORIG_SOCKET_SEND(self, chunk, flags))
                    if sent > 0:
                        offset += sent
                        if not send_all or offset >= total:
                            break
                        if sched.live_thread_count <= 1 and deadline_ns is not None:
                            rem = (deadline_ns - sched.virtual_time_ns) / 1_000_000_000.0
                            if rem <= 0:
                                raise TimeoutError("timed out") from None
                            self.settimeout(rem)
                        continue
                except OSError as exc:
                    if not _is_socket_would_block_error(exc):
                        raise

                if _should_abort_coop_socket_poll(sched):
                    if deadline_ns is not None:
                        rem = (deadline_ns - sched.virtual_time_ns) / 1_000_000_000.0
                        if rem <= 0:
                            raise TimeoutError("timed out") from None
                        self.settimeout(rem)
                    else:
                        self.settimeout(None)
                    if not send_all:
                        sent = int(_ORIG_SOCKET_SEND(self, data, flags))
                        offset = sent
                        break
                    sent = int(_ORIG_SOCKET_SEND(self, view[offset:], flags))
                    if sent <= 0:
                        raise OSError(errno.ECONNRESET, "socket send returned 0")
                    offset += sent
                    continue

                try:
                    self.settimeout(orig_timeout)
                except OSError:
                    pass
                _cooperative_socket_send_wait_step(self, sched, loc, deadline_ns)
                needs_poll_timeout = True
            return offset
        finally:
            try:
                self.settimeout(orig_timeout)
            except OSError:
                pass
            if record_wire and offset > 0:
                wire = get_active_wire_controller()
                wire.record(
                    wire.get_or_assign_conn_id(self),
                    WireProtocol.TCP,
                    WireDirection.OUTBOUND,
                    bytes(view[:offset]),
                )


def _patched_socket_send(self: Any, data: Any, flags: int = 0) -> int:
    if _is_internal_wire_socket(self):
        return int(_ORIG_SOCKET_SEND(self, data, flags))
    sota_cfg = get_sota_config() if is_sota_enabled() else None
    if sota_cfg is not None and sota_cfg.net_replay:
        with memoryview(data).cast("B") as view:
            payload = bytes(view)
        return get_active_wire_controller().replay_send(
            self, payload, flags=flags, protocol=WireProtocol.TCP
        )
    return _cooperative_socket_send_impl(
        self,
        data,
        flags,
        send_all=False,
        record_wire=bool(sota_cfg is not None and sota_cfg.net_record),
    )


def _patched_socket_sendall(self: Any, data: Any, flags: int = 0) -> None:
    if _is_internal_wire_socket(self):
        _ORIG_SOCKET_SENDALL(self, data, flags)
        return None
    sota_cfg = get_sota_config() if is_sota_enabled() else None
    if sota_cfg is not None and sota_cfg.net_replay:
        with memoryview(data).cast("B") as view:
            payload = bytes(view)
        wire = get_active_wire_controller()
        if not payload:
            wire.replay_send(self, b"", flags=flags, protocol=WireProtocol.TCP)
            return None
        offset = 0
        while offset < len(payload):
            sent = wire.replay_send(
                self, payload[offset:], flags=flags, protocol=WireProtocol.TCP
            )
            if sent <= 0:
                raise OSError(errno.ECONNRESET, "net_replay outbound send stalled")
            offset += sent
        return None
    _cooperative_socket_send_impl(
        self,
        data,
        flags,
        send_all=True,
        record_wire=bool(sota_cfg is not None and sota_cfg.net_record),
    )
    return None


def _patched_getaddrinfo(*args: Any, **kwargs: Any) -> Any:
    results = _ORIG_SOCKET_GETADDRINFO(*args, **kwargs)
    if is_sota_enabled() and get_sota_config().dns_chaos:
        host = args[0] if args else kwargs.get("host")
        port = args[1] if len(args) > 1 else kwargs.get("port")
        return get_active_dns_chaos().perturb_getaddrinfo(host, port, results)
    return results


def _patched_create_connection(
    address: tuple[str, int],
    timeout: Any = _orig.orig_socket_global_default_timeout,
    source_address: tuple[str, int] | None = None,
    **kwargs: Any,
) -> Any:
    sota_cfg = get_sota_config() if is_sota_enabled() else None
    if sota_cfg is not None and sota_cfg.net_replay:
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            get_active_wire_controller().replay_connect(
                sock, address, protocol=WireProtocol.TCP
            )
            if timeout is not _orig.orig_socket_global_default_timeout:
                sock.settimeout(timeout)
        except BaseException:
            try:
                sock.close()
            except OSError:
                pass
            raise
        return sock
    sched = get_active_scheduler()
    if sched is None:
        return _orig.orig_create_connection(
            address, timeout=timeout, source_address=source_address, **kwargs
        )
    host, port = _extract_host_port(address)
    loc = _external_caller_loc(sched)
    if sched.external_io_enabled:
        sched.on_external_net_connect(host=host, port=port, loc=loc)
    on_connect = None if sched._should_bypass_sync() else getattr(sched, "on_socket_connect", None)
    ident = _orig.orig_get_ident()
    _IN_CREATE_CONNECTION.add(ident)
    try:
        return _run_socket_connect_with_audit(
            sched,
            lambda: _orig.orig_create_connection(
                address, timeout=timeout, source_address=source_address, **kwargs
            ),
            host=host,
            port=port,
            loc=loc,
            on_connect=on_connect,
        )
    finally:
        _IN_CREATE_CONNECTION.discard(ident)


def _get_child_pgid(pid: int) -> int | None:
    if os.name != "posix" or not isinstance(pid, int) or pid <= 0:
        return None
    try:
        pgid = os.getpgid(pid)
        if pgid > 0 and pgid != os.getpgrp():
            return pgid
    except OSError:
        pass
    return None


def _register_child_pid_everywhere(pid: Any, pgid: int | None = None) -> None:
    if not isinstance(pid, int) or pid <= 0:
        return
    sched = get_active_scheduler()
    if sched is not None:
        sched.register_spawned_pid(pid, pgid)
    else:
        register_tracked_child_pid(pid, pgid)


def _unregister_child_pid_everywhere(pid: Any) -> None:
    if not isinstance(pid, int) or pid <= 0:
        return
    sched = get_active_scheduler()
    if sched is not None:
        sched.unregister_spawned_pid(pid)
    else:
        unregister_tracked_child_pid(pid)


def _real_wait_step(
    sched: Any,
    real_endtime: float | None,
    delay: float,
    wait_fn: Callable[[float], Any],
    loc: str = "",
) -> tuple[bool, float]:
    """Perform one cooperative real-time wait slice; return (timed_out, next_delay)."""
    if real_endtime is not None:
        rem = real_endtime - _orig.orig_monotonic()
        if rem <= 0:
            return True, delay
        slice_s = min(delay, rem, 0.02)
    else:
        slice_s = min(delay, 0.02)
    sched.touch_external_wait()
    if sched._abort_requested:
        raise RewindAbortError()
    if sched._in_prefix:
        if sched.has_other_runnable_threads() and sched.is_next_prefix_selector_yield():
            sched.selector_yield(loc=loc, step_ns=0)
        else:
            wait_fn(slice_s)
    elif sched.has_other_runnable_threads():
        sched.selector_yield(loc=loc, step_ns=0)
    else:
        wait_fn(slice_s)
    return False, min(delay * 2, 0.02)


@contextlib.contextmanager
def _real_wait_scope(
    sched: Any,
    proc: Any,
    real_endtime: float | None,
    loc: str = "",
) -> Iterator[None]:
    ident = _orig.orig_get_ident()
    prev_depth = _IN_REAL_WAIT_THREADS.get(ident, 0)
    if prev_depth == 0:
        with sched._sched_lock:
            caller = sched.get_managed_thread()
            tid_name = caller.name if caller is not None else "T0"
            eff_loc = loc or (caller.loc if caller is not None else "")
            sched._emit_event_locked(
                step=sched.current_step,
                t=sched.virtual_time_ns,
                tid=tid_name,
                kind="STEP",
                op="subprocess.wait",
                loc=eff_loc,
                res="proc",
                detail="",
            )
    _IN_REAL_WAIT_THREADS[ident] = prev_depth + 1
    _REAL_WAIT_DEADLINES.setdefault(ident, []).append((proc, real_endtime))
    sched.enter_external_wait()
    try:
        yield
    finally:
        sched.exit_external_wait()
        stack = _REAL_WAIT_DEADLINES.get(ident)
        if stack:
            stack.pop()
            if not stack:
                _REAL_WAIT_DEADLINES.pop(ident, None)
        new_depth = _IN_REAL_WAIT_THREADS.get(ident, 1) - 1
        if new_depth <= 0:
            _IN_REAL_WAIT_THREADS.pop(ident, None)
        else:
            _IN_REAL_WAIT_THREADS[ident] = new_depth


class _RewindPopen(_orig.orig_Popen):  # type: ignore[type-arg]
    """Audited/fault-injectable wrapper for subprocess.Popen."""

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        self._child_created = False
        self._rewind_manifest_entry: list[Any] | None = None
        self._rewind_manifest_sched: Any = None
        sched = get_active_scheduler()
        record_manifest = bool(sched is not None and getattr(sched, "record_manifest", False))
        if sched is None or (
            not sched.external_io_enabled and not sched.detect_subprocess and not record_manifest
        ):
            super().__init__(*args, **kwargs)
            self._waitpid_lock = _orig.orig_Lock()
            pid = getattr(self, "pid", None)
            if isinstance(pid, int) and pid > 0:
                _register_child_pid_everywhere(pid, _get_child_pgid(pid))
            return
        cmd_arg = args[0] if args else kwargs.get("args", "")
        cmd = _format_cmd(cmd_arg)
        loc = _external_caller_loc(sched)
        if sched.external_io_enabled:
            sched.on_external_proc_spawn(cmd=cmd, loc=loc)
        if sched.detect_subprocess and os.name == "posix":
            has_pg_override = (
                kwargs.get("process_group") is not None
                or kwargs.get("start_new_session", False)
                or kwargs.get("preexec_fn") is not None
            )
            if not has_pg_override:
                if sys.version_info >= (3, 11):
                    kwargs["process_group"] = 0
                else:
                    kwargs["preexec_fn"] = os.setpgrp
        super().__init__(*args, **kwargs)
        self._waitpid_lock = _orig.orig_Lock()
        pid = getattr(self, "pid", None)
        if isinstance(pid, int) and pid > 0:
            _register_child_pid_everywhere(pid, _get_child_pgid(pid))
        if sched.detect_external_io or sched.detect_subprocess:
            sched.register_spawned_process(self, cmd=cmd, loc=loc)
        if record_manifest and not sched._should_bypass_sync():
            rec_subproc = getattr(sched, "record_subprocess_spawn", None)
            if rec_subproc is not None:
                self._rewind_manifest_entry = rec_subproc(
                    cmd_arg, cwd=kwargs.get("cwd"), proc=self
                )
                self._rewind_manifest_sched = sched

    def _record_manifest_exit_code(self, rc: int | None) -> None:
        if rc is not None:
            entry = getattr(self, "_rewind_manifest_entry", None)
            sched = getattr(self, "_rewind_manifest_sched", None)
            if entry is not None and sched is not None:
                sched.update_subprocess_exit_code(entry, rc)
            _unregister_child_pid_everywhere(getattr(self, "pid", None))

    def _active_real_endtime(self) -> tuple[bool, float | None]:
        stack = _REAL_WAIT_DEADLINES.get(_orig.orig_get_ident())
        if not stack:
            return False, None
        for entry_proc, entry_endtime in reversed(stack):
            if entry_proc is self:
                return True, entry_endtime
        return False, None

    def _remaining_time(self, endtime: float | None) -> float | None:
        if endtime is None:
            return None
        active, real_endtime = self._active_real_endtime()
        if active:
            return None if real_endtime is None else real_endtime - _orig.orig_monotonic()
        if _orig.orig_Popen_remaining_time is not None:
            return _orig.orig_Popen_remaining_time(self, endtime)
        return endtime - _orig.orig_monotonic()

    def _check_timeout(
        self,
        endtime: float | None,
        orig_timeout: float | None,
        stdout_seq: Any,
        stderr_seq: Any,
        skip_check_and_raise: bool = False,
    ) -> None:
        if endtime is None:
            return
        active, real_endtime = self._active_real_endtime()
        if active:
            if real_endtime is None:
                return
            if skip_check_and_raise or _orig.orig_monotonic() > real_endtime:
                raise _orig.orig_TimeoutExpired(
                    self.args,
                    orig_timeout,
                    output=b"".join(stdout_seq) if stdout_seq else None,
                    stderr=b"".join(stderr_seq) if stderr_seq else None,
                )
            return
        if _orig.orig_Popen_check_timeout is not None:
            _orig.orig_Popen_check_timeout(
                self, endtime, orig_timeout, stdout_seq, stderr_seq, skip_check_and_raise
            )

    def _try_poll_once(self) -> bool:
        if os.name == "posix" and hasattr(self, "_try_wait"):
            if self._waitpid_lock.acquire(False):
                try:
                    if self.returncode is not None:
                        return True
                    pid, sts = self._try_wait(os.WNOHANG)
                    if pid == self.pid:
                        self._handle_exitstatus(sts)
                        return True
                finally:
                    self._waitpid_lock.release()
            return self.returncode is not None
        return super().poll() is not None

    def _wait_loop_real_time(
        self, sched: Any, timeout: float | None, real_endtime: float | None, loc: str
    ) -> int:
        delay = 0.001
        if timeout is None or timeout > 0:
            if sched._in_prefix:
                while (
                    sched._in_prefix
                    and sched.has_other_runnable_threads()
                    and sched.is_next_prefix_selector_yield()
                ):
                    sched.touch_external_wait()
                    if sched._abort_requested:
                        raise RewindAbortError()
                    sched.selector_yield(loc=loc, step_ns=0)
            elif sched.has_other_runnable_threads():
                sched.touch_external_wait()
                if sched._abort_requested:
                    raise RewindAbortError()
                sched.selector_yield(loc=loc, step_ns=0)
        while self.returncode is None:
            if self._try_poll_once():
                break
            timed_out, delay = _real_wait_step(
                sched, real_endtime, delay, _orig.orig_sleep, loc=loc
            )
            if timed_out:
                raise _orig.orig_TimeoutExpired(self.args, timeout)
        self._record_manifest_exit_code(self.returncode)
        return self.returncode  # type: ignore[return-value]

    def _wait(self, timeout: float | None) -> int:
        if self.returncode is not None:
            self._record_manifest_exit_code(self.returncode)
            return self.returncode
        sched = get_active_scheduler()
        if sched is None or sched._should_bypass_sync():
            if _orig.orig_Popen_wait_internal is not None:
                rc = _orig.orig_Popen_wait_internal(self, timeout)
            else:
                rc = _orig.orig_Popen_wait(self, timeout=timeout)
            self._record_manifest_exit_code(rc)
            return rc
        loc = _external_caller_loc(sched)
        active, active_endtime = self._active_real_endtime()
        if active:
            return self._wait_loop_real_time(sched, timeout, active_endtime, loc)
        real_endtime = _orig.orig_monotonic() + timeout if timeout is not None else None
        with _real_wait_scope(sched, self, real_endtime, loc=loc):
            return self._wait_loop_real_time(sched, timeout, real_endtime, loc)

    def poll(self) -> int | None:
        rc = super().poll()
        self._record_manifest_exit_code(rc)
        return rc

    def wait(self, timeout: float | None = None) -> int:
        if self.returncode is not None:
            self._record_manifest_exit_code(self.returncode)
            return self.returncode
        sched = get_active_scheduler()
        if sched is None or sched._should_bypass_sync():
            rc = _orig.orig_Popen_wait(self, timeout=timeout)
            self._record_manifest_exit_code(rc)
            return rc
        active, _ = self._active_real_endtime()
        if active:
            rc = _orig.orig_Popen_wait(self, timeout=timeout)
            self._record_manifest_exit_code(rc)
            return rc
        loc = _external_caller_loc(sched)
        real_endtime = _orig.orig_monotonic() + timeout if timeout is not None else None
        with _real_wait_scope(sched, self, real_endtime, loc=loc):
            rc = _orig.orig_Popen_wait(self, timeout=timeout)
            self._record_manifest_exit_code(rc)
            return rc

    def communicate(self, input: Any = None, timeout: float | None = None) -> tuple[Any, Any]:
        sched = get_active_scheduler()
        if sched is None or sched._should_bypass_sync():
            res = _orig.orig_Popen_communicate(self, input=input, timeout=timeout)
            self._record_manifest_exit_code(self.returncode)
            return res
        loc = _external_caller_loc(sched)
        real_endtime = _orig.orig_monotonic() + timeout if timeout is not None else None
        with _real_wait_scope(sched, self, real_endtime, loc=loc):
            res = _orig.orig_Popen_communicate(self, input=input, timeout=timeout)
            self._record_manifest_exit_code(self.returncode)
            return res


# ----------------------------------------------------------------------
# Deterministic Filesystem Ordering & Hermetic Filesystem Auditing
# ----------------------------------------------------------------------


def _is_module_in(mod_name: str, prefixes: tuple[str, ...]) -> bool:
    for p in prefixes:
        if mod_name == p or mod_name.startswith(p + "."):
            return True
    return False


def _inspect_user_caller(
    sched: Any,
    *,
    wrapper_modules: tuple[str, ...] = (),
    start_depth: int = 2,
    skip_stdlib: bool = False,
) -> tuple[bool, str]:
    try:
        frame: Any = sys._getframe(start_depth)
    except Exception:
        return False, ""
    project_root = getattr(sched, "project_root", None)
    while frame is not None:
        fn = frame.f_code.co_filename
        f_globals = frame.f_globals
        mod_name = f_globals.get("__name__", "") if f_globals else ""
        if wrapper_modules and _is_module_in(mod_name, wrapper_modules):
            frame = frame.f_back
            continue
        if fn.startswith("<frozen importlib") or _is_module_in(
            mod_name, _MANIFEST_INTERNAL_SKIP_PREFIXES
        ):
            return True, ""
        if skip_stdlib:
            if fn.startswith("<frozen "):
                return True, ""
            if fn and not fn.startswith("<"):
                abs_fn = _orig.safe_abspath(fn)
                if any(abs_fn == d or abs_fn.startswith(d + os.sep) for d in _STDLIB_CHECK_DIRS):
                    return True, ""
        return False, normalize_loc(fn, frame.f_lineno, project_root)
    return False, ""


def _inspect_env_caller(sched: Any, start_depth: int = 2) -> bool:
    skip, _ = _inspect_user_caller(sched, start_depth=start_depth, skip_stdlib=True)
    return not skip


def _inspect_fs_caller(
    sched: Any,
    wrapper_modules: tuple[str, ...],
    skip_prefixes: tuple[str, ...],
    start_depth: int = 2,
) -> tuple[bool, str]:
    try:
        frame: Any = sys._getframe(start_depth)
    except Exception:
        return False, ""
    project_root = getattr(sched, "project_root", None)
    while frame is not None:
        fn = frame.f_code.co_filename
        f_globals = frame.f_globals
        mod_name = f_globals.get("__name__", "") if f_globals else ""
        if "rewindpy" in fn or _is_module_in(mod_name, ("rewindpy",)):
            frame = frame.f_back
            continue
        if _is_module_in(mod_name, wrapper_modules):
            frame = frame.f_back
            continue
        if fn.startswith("<frozen importlib") or _is_module_in(mod_name, skip_prefixes):
            return True, ""
        return False, normalize_loc(fn, frame.f_lineno, project_root)
    return False, ""


# ----------------------------------------------------------------------
# Import, Env, Collection-Shuffle & Weakref Manifest/Chaos Hooks
# ----------------------------------------------------------------------


def _patched_builtins_import(
    name: str,
    globals: Any = None,
    locals: Any = None,
    fromlist: Any = (),
    level: int = 0,
) -> Any:
    mod = _orig.orig_builtins_import(name, globals, locals, fromlist, level)
    sched = get_active_scheduler()
    if sched is None or not getattr(sched, "record_manifest", False) or sched._should_bypass_sync():
        return mod
    rec_mod = getattr(sched, "record_module_loaded", None)
    if rec_mod is None:
        return mod
    ident = _orig.orig_get_ident()
    if ident in _IN_MANIFEST_HOOK:
        return mod
    _IN_MANIFEST_HOOK.add(ident)
    try:
        with _orig.suspend_blockbuster():
            mod_name = getattr(mod, "__name__", None)
            if isinstance(mod_name, str) and mod_name:
                rec_mod(mod_name, getattr(mod, "__file__", None))
            if level == 0 and isinstance(name, str) and name:
                target = sys.modules.get(name)
                if target is not None and target is not mod:
                    t_name = getattr(target, "__name__", name)
                    if isinstance(t_name, str) and t_name:
                        rec_mod(t_name, getattr(target, "__file__", None))
            if fromlist:
                base = mod_name if isinstance(mod_name, str) and mod_name else name
                try:
                    for sub in fromlist:
                        if isinstance(sub, str) and sub and sub != "*":
                            sub_full = f"{base}.{sub}" if base else sub
                            sub_mod = sys.modules.get(sub_full)
                            if sub_mod is not None:
                                rec_mod(
                                    getattr(sub_mod, "__name__", sub_full),
                                    getattr(sub_mod, "__file__", None),
                                )
                except TypeError:
                    pass
    finally:
        _IN_MANIFEST_HOOK.discard(ident)
    return mod


def _maybe_record_env_read(key: Any, val_or_none: Any, *, start_depth: int = 3) -> None:
    sched = get_active_scheduler()
    if sched is None or not getattr(sched, "record_manifest", False) or sched._should_bypass_sync():
        return
    rec_env = getattr(sched, "record_env_read", None)
    if rec_env is None:
        return
    if not _inspect_env_caller(sched, start_depth=start_depth):
        return
    key_str = os.fsdecode(key) if isinstance(key, bytes) else str(key)
    if val_or_none is None:
        val_str = None
    elif isinstance(val_or_none, bytes):
        val_str = os.fsdecode(val_or_none)
    else:
        val_str = str(val_or_none)
    rec_env(key_str, val_str)


def _is_env_hook_unsafe_reentrant(key: Any) -> bool:
    if (
        (isinstance(key, (str, bytes)) and key in ("TZ", b"TZ"))
        or "time_machine" in sys.modules
        or "_time_machine" in sys.modules
    ):
        try:
            frame: Any = sys._getframe(2)
        except ValueError:
            return True
        for _ in range(4):
            if frame is None:
                break
            f_globals = frame.f_globals
            mod_name = f_globals.get("__name__", "") if f_globals else ""
            filename = frame.f_code.co_filename or ""
            if (
                mod_name.startswith("time_machine")
                or mod_name.startswith("_time_machine")
                or "time_machine" in filename
            ):
                return True
            frame = frame.f_back
    return False


def _patched_os_getenv(key: Any, default: Any = None) -> Any:
    ident = _orig.orig_get_ident()
    sched = get_active_scheduler()
    if (
        sched is None
        or not getattr(sched, "record_manifest", False)
        or sched._should_bypass_sync()
        or ident in _IN_ENV_HOOK
        or ident in _IN_MANIFEST_HOOK
        or _is_env_hook_unsafe_reentrant(key)
    ):
        return _orig.orig_os_getenv(key, default)
    _IN_ENV_HOOK.add(ident)
    try:
        res = _orig.orig_os_getenv(key, default)
        if default is None or res is not default:
            env_val = res
        else:
            try:
                env_val = _orig.orig_environ_getitem(os.environ, key)
            except KeyError:
                env_val = None
        _maybe_record_env_read(key, env_val, start_depth=4)
        return res
    finally:
        _IN_ENV_HOOK.discard(ident)


def _patched_environ_getitem(self: Any, key: Any) -> Any:
    ident = _orig.orig_get_ident()
    sched = get_active_scheduler()
    if (
        sched is None
        or not getattr(sched, "record_manifest", False)
        or sched._should_bypass_sync()
        or ident in _IN_ENV_HOOK
        or ident in _IN_MANIFEST_HOOK
        or self is not os.environ
        or _is_env_hook_unsafe_reentrant(key)
    ):
        return _orig.orig_environ_getitem(self, key)
    _IN_ENV_HOOK.add(ident)
    try:
        try:
            val = _orig.orig_environ_getitem(self, key)
        except KeyError:
            _maybe_record_env_read(key, None, start_depth=4)
            raise
        _maybe_record_env_read(key, val, start_depth=4)
        return val
    finally:
        _IN_ENV_HOOK.discard(ident)


def _patched_environ_get(self: Any, key: Any, default: Any = None) -> Any:
    ident = _orig.orig_get_ident()
    sched = get_active_scheduler()
    if (
        sched is None
        or not getattr(sched, "record_manifest", False)
        or sched._should_bypass_sync()
        or ident in _IN_ENV_HOOK
        or ident in _IN_MANIFEST_HOOK
        or self is not os.environ
        or _is_env_hook_unsafe_reentrant(key)
    ):
        try:
            return _orig.orig_environ_getitem(self, key)
        except KeyError:
            return default
    _IN_ENV_HOOK.add(ident)
    try:
        try:
            env_val = _orig.orig_environ_getitem(self, key)
            res = env_val
        except KeyError:
            env_val = None
            res = default
        _maybe_record_env_read(key, env_val, start_depth=4)
        return res
    finally:
        _IN_ENV_HOOK.discard(ident)


def _patched_environ_contains(self: Any, key: Any) -> bool:
    ident = _orig.orig_get_ident()
    sched = get_active_scheduler()
    if (
        sched is None
        or not getattr(sched, "record_manifest", False)
        or sched._should_bypass_sync()
        or ident in _IN_ENV_HOOK
        or ident in _IN_MANIFEST_HOOK
        or self is not os.environ
        or _is_env_hook_unsafe_reentrant(key)
    ):
        try:
            _orig.orig_environ_getitem(self, key)
            return True
        except KeyError:
            return False
    _IN_ENV_HOOK.add(ident)
    try:
        try:
            env_val = _orig.orig_environ_getitem(self, key)
            present = True
        except KeyError:
            env_val = None
            present = False
        _maybe_record_env_read(key, env_val, start_depth=4)
        return present
    finally:
        _IN_ENV_HOOK.discard(ident)


def _iter_shuffled_impl(
    collection: Any,
    *,
    raw_iter_fn: Any,
    type_name: str,
    start_depth: int = 3,
) -> Iterator[Any]:
    if len(collection) <= 1:
        return raw_iter_fn(collection)
    ident = _orig.orig_get_ident()
    if ident in _IN_COLLECTION_HOOK or ident in _IN_MANIFEST_HOOK:
        return raw_iter_fn(collection)
    sched = get_active_scheduler()
    if (
        sched is None
        or not getattr(sched, "collection_shuffle", False)
        or sched._should_bypass_sync()
    ):
        return raw_iter_fn(collection)
    shuffle_fn = getattr(sched, "shuffle_collection", None)
    if shuffle_fn is None:
        return raw_iter_fn(collection)
    _IN_COLLECTION_HOOK.add(ident)
    try:
        skip, loc = _inspect_user_caller(sched, start_depth=start_depth)
        if skip:
            return raw_iter_fn(collection)
        shuffled = shuffle_fn(raw_iter_fn(collection), type_name=type_name, loc=loc)
        return _orig.orig_builtins_iter(shuffled)
    finally:
        _IN_COLLECTION_HOOK.discard(ident)


def iter_shuffled(collection: Any) -> Iterator[Any]:
    """Yield elements in deterministic shuffled order for sets/frozensets when enabled."""
    if isinstance(collection, _orig.orig_builtins_set):
        return _iter_shuffled_impl(
            collection, raw_iter_fn=_orig.orig_builtins_set.__iter__, type_name="set", start_depth=3
        )
    if isinstance(collection, _orig.orig_builtins_frozenset):
        return _iter_shuffled_impl(
            collection,
            raw_iter_fn=_orig.orig_builtins_frozenset.__iter__,
            type_name="frozenset",
            start_depth=3,
        )
    return _orig.orig_builtins_iter(collection)


def _maybe_shuffle_raw_set(iterable: Any, *, start_depth: int = 3) -> Any:
    it_type = type(iterable)
    if it_type is not _orig.orig_builtins_set and it_type is not _orig.orig_builtins_frozenset:
        return iterable
    if len(iterable) <= 1:
        return iterable
    ident = _orig.orig_get_ident()
    if ident in _IN_COLLECTION_HOOK or ident in _IN_MANIFEST_HOOK:
        return iterable
    sched = get_active_scheduler()
    if (
        sched is None
        or not getattr(sched, "collection_shuffle", False)
        or sched._should_bypass_sync()
    ):
        return iterable
    shuffle_fn = getattr(sched, "shuffle_collection", None)
    if shuffle_fn is None:
        return iterable
    _IN_COLLECTION_HOOK.add(ident)
    try:
        skip, loc = _inspect_user_caller(sched, start_depth=start_depth)
        if skip:
            return iterable
        type_name = "frozenset" if it_type is _orig.orig_builtins_frozenset else "set"
        return shuffle_fn(iterable, type_name=type_name, loc=loc)
    finally:
        _IN_COLLECTION_HOOK.discard(ident)


class _RewindSet(_orig.orig_builtins_set, metaclass=_make_delegating_meta(_orig.orig_builtins_set)):  # type: ignore[misc]
    """Deterministic iteration-shuffled replacement for builtins.set."""

    def __new__(cls, *args: Any, **kwargs: Any) -> Any:
        if cls is _RewindSet:
            sched = get_active_scheduler()
            if (
                sched is None
                or not getattr(sched, "collection_shuffle", False)
                or sched._should_bypass_sync()
                or _orig.orig_get_ident() in _IN_COLLECTION_HOOK
            ):
                return _orig.orig_builtins_set(*args, **kwargs)
        return _orig.orig_builtins_set.__new__(cls, *args, **kwargs)

    def __iter__(self) -> Iterator[Any]:
        return _iter_shuffled_impl(
            self, raw_iter_fn=_orig.orig_builtins_set.__iter__, type_name="set", start_depth=3
        )

    def __repr__(self) -> str:
        if type(self) is _RewindSet:
            if not self:
                return "set()"
            return "{" + ", ".join(repr(x) for x in _orig.orig_builtins_set.__iter__(self)) + "}"
        return super().__repr__()

    def pop(self) -> Any:
        if len(self) <= 1:
            return _orig.orig_builtins_set.pop(self)
        ident = _orig.orig_get_ident()
        sched = get_active_scheduler()
        shuffle_fn = getattr(sched, "shuffle_collection", None) if sched is not None else None
        if (
            sched is not None
            and shuffle_fn is not None
            and getattr(sched, "collection_shuffle", False)
            and not sched._should_bypass_sync()
            and ident not in _IN_COLLECTION_HOOK
            and ident not in _IN_MANIFEST_HOOK
        ):
            _IN_COLLECTION_HOOK.add(ident)
            try:
                skip, loc = _inspect_user_caller(sched, start_depth=2)
                if not skip:
                    items = shuffle_fn(_orig.orig_builtins_set.__iter__(self), type_name="set", loc=loc)
                    if items:
                        elem = items[0]
                        _orig.orig_builtins_set.remove(self, elem)
                        return elem
            finally:
                _IN_COLLECTION_HOOK.discard(ident)
        return _orig.orig_builtins_set.pop(self)

    def copy(self) -> Any:
        return _RewindSet(_orig.orig_builtins_set.copy(self))

    def __or__(self, other: Any) -> Any:
        res = _orig.orig_builtins_set.__or__(self, other)
        return NotImplemented if res is NotImplemented else _RewindSet(res)

    def __and__(self, other: Any) -> Any:
        res = _orig.orig_builtins_set.__and__(self, other)
        return NotImplemented if res is NotImplemented else _RewindSet(res)

    def __sub__(self, other: Any) -> Any:
        res = _orig.orig_builtins_set.__sub__(self, other)
        return NotImplemented if res is NotImplemented else _RewindSet(res)

    def __xor__(self, other: Any) -> Any:
        res = _orig.orig_builtins_set.__xor__(self, other)
        return NotImplemented if res is NotImplemented else _RewindSet(res)

    def union(self, *others: Any) -> Any:
        return _RewindSet(_orig.orig_builtins_set.union(self, *others))

    def intersection(self, *others: Any) -> Any:
        return _RewindSet(_orig.orig_builtins_set.intersection(self, *others))

    def difference(self, *others: Any) -> Any:
        return _RewindSet(_orig.orig_builtins_set.difference(self, *others))

    def symmetric_difference(self, other: Any) -> Any:
        return _RewindSet(_orig.orig_builtins_set.symmetric_difference(self, other))


class _RewindFrozenSet(
    _orig.orig_builtins_frozenset, metaclass=_make_delegating_meta(_orig.orig_builtins_frozenset)  # type: ignore[misc]
):
    """Deterministic iteration-shuffled replacement for builtins.frozenset."""

    def __new__(cls, *args: Any, **kwargs: Any) -> Any:
        if cls is _RewindFrozenSet:
            sched = get_active_scheduler()
            if (
                sched is None
                or not getattr(sched, "collection_shuffle", False)
                or sched._should_bypass_sync()
                or _orig.orig_get_ident() in _IN_COLLECTION_HOOK
            ):
                return _orig.orig_builtins_frozenset(*args, **kwargs)
        return _orig.orig_builtins_frozenset.__new__(cls, *args, **kwargs)

    def __iter__(self) -> Iterator[Any]:
        return _iter_shuffled_impl(
            self,
            raw_iter_fn=_orig.orig_builtins_frozenset.__iter__,
            type_name="frozenset",
            start_depth=3,
        )

    def __repr__(self) -> str:
        if type(self) is _RewindFrozenSet:
            if not self:
                return "frozenset()"
            return (
                "frozenset({"
                + ", ".join(repr(x) for x in _orig.orig_builtins_frozenset.__iter__(self))
                + "})"
            )
        return super().__repr__()

    def copy(self) -> Any:
        return _RewindFrozenSet(_orig.orig_builtins_frozenset.copy(self))

    def __or__(self, other: Any) -> Any:
        res = _orig.orig_builtins_frozenset.__or__(self, other)
        return NotImplemented if res is NotImplemented else _RewindFrozenSet(res)

    def __and__(self, other: Any) -> Any:
        res = _orig.orig_builtins_frozenset.__and__(self, other)
        return NotImplemented if res is NotImplemented else _RewindFrozenSet(res)

    def __sub__(self, other: Any) -> Any:
        res = _orig.orig_builtins_frozenset.__sub__(self, other)
        return NotImplemented if res is NotImplemented else _RewindFrozenSet(res)

    def __xor__(self, other: Any) -> Any:
        res = _orig.orig_builtins_frozenset.__xor__(self, other)
        return NotImplemented if res is NotImplemented else _RewindFrozenSet(res)

    def union(self, *others: Any) -> Any:
        return _RewindFrozenSet(_orig.orig_builtins_frozenset.union(self, *others))

    def intersection(self, *others: Any) -> Any:
        return _RewindFrozenSet(_orig.orig_builtins_frozenset.intersection(self, *others))

    def difference(self, *others: Any) -> Any:
        return _RewindFrozenSet(_orig.orig_builtins_frozenset.difference(self, *others))

    def symmetric_difference(self, other: Any) -> Any:
        return _RewindFrozenSet(_orig.orig_builtins_frozenset.symmetric_difference(self, other))


class _RewindEnumerate(
    _orig.orig_builtins_enumerate,  # type: ignore[misc]
    metaclass=_make_delegating_meta(_orig.orig_builtins_enumerate),
):
    """Wrapper for builtins.enumerate that shuffles raw set/frozenset inputs when enabled."""

    def __new__(cls, iterable: Any, start: int = 0) -> Any:
        if cls is _RewindEnumerate:
            return _orig.orig_builtins_enumerate(
                _maybe_shuffle_raw_set(iterable, start_depth=3), start
            )
        return _orig.orig_builtins_enumerate.__new__(cls, iterable, start)


def _patched_builtins_iter(obj: Any, sentinel: Any = _SENTINEL) -> Any:
    if sentinel is not _SENTINEL:
        return _orig.orig_builtins_iter(obj, sentinel)
    return _orig.orig_builtins_iter(_maybe_shuffle_raw_set(obj, start_depth=3))


class _RewindWeakrefFinalizeMeta(type):
    def __call__(cls, obj: Any, func: Any, /, *args: Any, **kwargs: Any) -> Any:
        fin = _orig.orig_weakref_finalize(obj, func, *args, **kwargs)
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            reg_fin = getattr(sched, "register_finalizer", None)
            if reg_fin is not None:
                skip, loc = _inspect_user_caller(sched, start_depth=2)
                if not skip:
                    reg_fin(weakref.ref(obj), fin, loc=loc)
        return fin

    def __getattr__(cls, name: str) -> Any:
        return getattr(_orig.orig_weakref_finalize, name)

    def __setattr__(cls, name: str, value: Any) -> None:
        setattr(_orig.orig_weakref_finalize, name, value)

    def __delattr__(cls, name: str) -> None:
        delattr(_orig.orig_weakref_finalize, name)

    def __instancecheck__(cls, instance: Any) -> bool:
        return isinstance(instance, _orig.orig_weakref_finalize)

    def __subclasscheck__(cls, subclass: Any) -> bool:
        return subclass is cls or issubclass(subclass, _orig.orig_weakref_finalize)


class _RewindWeakrefFinalize(metaclass=_RewindWeakrefFinalizeMeta):
    """Transparent proxy for weakref.finalize forwarding class attributes (incl. _registered_with_atexit)."""


_patched_weakref_finalize = _RewindWeakrefFinalize


class _RewindScandirIterator:
    """Deterministic wrapper for os.scandir() iterator closing the underlying fd cleanly."""

    def __init__(self, entries: list[Any]) -> None:
        self._entries = entries
        self._idx = 0
        self._closed = False

    def __iter__(self) -> _RewindScandirIterator:
        return self

    def __next__(self) -> Any:
        if self._closed or self._idx >= len(self._entries):
            raise StopIteration
        entry = self._entries[self._idx]
        self._idx += 1
        return entry

    def __enter__(self) -> _RewindScandirIterator:
        return self

    def __exit__(self, *args: Any) -> None:
        self.close()

    def close(self) -> None:
        self._closed = True


def _format_fs_path_for_event(path: Any) -> str:
    if path is None:
        return "."
    if isinstance(path, bytes):
        return os.fsdecode(path)
    return str(path)


_IN_LISTDIR_SHUFFLE: set[int] = set()


def _patched_listdir(path: Any = None) -> list[Any]:
    sched = get_active_scheduler()
    if sched is None or not sched.listdir_shuffle or sched._should_bypass_sync():
        return _orig.orig_listdir(path)
    if _orig.orig_get_ident() in _IN_LISTDIR_SHUFFLE:
        return _orig.orig_listdir(path)
    skip, loc = _inspect_fs_caller(sched, _FS_WRAPPER_MODULES, _FS_INTERNAL_SKIP_PREFIXES, start_depth=1)
    if skip:
        return _orig.orig_listdir(path)
    entries = _orig.orig_listdir(path)
    if len(entries) > 1:
        entries.sort()
        sched.shuffle_fs_entries(entries, _format_fs_path_for_event(path), loc=loc)
    return entries


def _patched_scandir(path: Any = None) -> Any:
    sched = get_active_scheduler()
    if sched is None or not sched.listdir_shuffle or sched._should_bypass_sync():
        return _orig.orig_scandir(path)
    if _orig.orig_get_ident() in _IN_LISTDIR_SHUFFLE:
        return _orig.orig_scandir(path)
    skip, loc = _inspect_fs_caller(sched, _FS_WRAPPER_MODULES, _FS_INTERNAL_SKIP_PREFIXES, start_depth=1)
    if skip:
        return _orig.orig_scandir(path)
    with _orig.orig_scandir(path) as it:
        entries = list(it)
    if len(entries) > 1:
        entries.sort(key=lambda e: e.name)
        sched.shuffle_fs_entries(entries, _format_fs_path_for_event(path), loc=loc)
    return _RewindScandirIterator(entries)


def _run_shuffled_fs_listing(
    orig_call: Callable[[], list[Any]],
    path_label: str,
    *,
    sort_key: Callable[[Any], Any] | None = None,
) -> tuple[bool, list[Any]]:
    sched = get_active_scheduler()
    if sched is None or not sched.listdir_shuffle or sched._should_bypass_sync():
        return False, []
    ident = _orig.orig_get_ident()
    if ident in _IN_LISTDIR_SHUFFLE:
        return False, []
    skip, loc = _inspect_fs_caller(sched, _FS_WRAPPER_MODULES, _FS_INTERNAL_SKIP_PREFIXES, start_depth=2)
    if skip:
        return False, []
    _IN_LISTDIR_SHUFFLE.add(ident)
    try:
        entries = orig_call()
    finally:
        _IN_LISTDIR_SHUFFLE.discard(ident)
    if len(entries) > 1:
        if sort_key is not None:
            entries.sort(key=sort_key)
        else:
            entries.sort()
        sched.shuffle_fs_entries(entries, path_label, loc=loc)
    return True, entries


def _patched_glob_glob(pathname: Any, *args: Any, **kwargs: Any) -> list[Any]:
    handled, entries = _run_shuffled_fs_listing(
        lambda: _orig.orig_glob_glob(pathname, *args, **kwargs),
        _format_fs_path_for_event(pathname),
    )
    if not handled:
        return _orig.orig_glob_glob(pathname, *args, **kwargs)
    return entries


def _lazy_shuffled_fs_iter(
    orig_iter_fn: Callable[[], Iterator[Any]],
    path_label: str,
    *,
    sort_key: Callable[[Any], Any] | None = None,
    start_depth: int = 2,
) -> Iterator[Any]:
    sched = get_active_scheduler()
    if sched is None or not sched.listdir_shuffle or sched._should_bypass_sync():
        return orig_iter_fn()
    ident = _orig.orig_get_ident()
    if ident in _IN_LISTDIR_SHUFFLE:
        return orig_iter_fn()
    skip, loc = _inspect_fs_caller(sched, _FS_WRAPPER_MODULES, _FS_INTERNAL_SKIP_PREFIXES, start_depth=start_depth)
    if skip:
        return orig_iter_fn()

    def _gen() -> Iterator[Any]:
        cur_sched = get_active_scheduler()
        cur_ident = _orig.orig_get_ident()
        if (
            cur_sched is None
            or not cur_sched.listdir_shuffle
            or cur_sched._should_bypass_sync()
            or cur_ident in _IN_LISTDIR_SHUFFLE
        ):
            yield from orig_iter_fn()
            return
        _IN_LISTDIR_SHUFFLE.add(cur_ident)
        try:
            entries = list(orig_iter_fn())
        finally:
            _IN_LISTDIR_SHUFFLE.discard(cur_ident)
        if len(entries) > 1:
            if sort_key is not None:
                entries.sort(key=sort_key)
            else:
                entries.sort()
            cur_sched.shuffle_fs_entries(entries, path_label, loc=loc)
        yield from entries

    return _gen()


def _patched_glob_iglob(pathname: Any, *args: Any, **kwargs: Any) -> Any:
    return _lazy_shuffled_fs_iter(
        lambda: _orig.orig_glob_iglob(pathname, *args, **kwargs),
        _format_fs_path_for_event(pathname),
    )


def _patched_Path_iterdir(self: Any) -> Any:
    return _lazy_shuffled_fs_iter(
        lambda: _orig.orig_Path_iterdir(self),
        _format_fs_path_for_event(self),
        sort_key=lambda p: os.fspath(p),
    )


def _patched_Path_glob(self: Any, *args: Any, **kwargs: Any) -> Any:
    pattern = args[0] if args else kwargs.get("pattern", "")
    return _lazy_shuffled_fs_iter(
        lambda: _orig.orig_Path_glob(self, *args, **kwargs),
        _format_fs_path_for_event(f"{self}/{pattern}"),
        sort_key=lambda p: os.fspath(p),
    )


def _patched_Path_rglob(self: Any, *args: Any, **kwargs: Any) -> Any:
    pattern = args[0] if args else kwargs.get("pattern", "")
    return _lazy_shuffled_fs_iter(
        lambda: _orig.orig_Path_rglob(self, *args, **kwargs),
        _format_fs_path_for_event(f"{self}/**/{pattern}"),
        sort_key=lambda p: os.fspath(p),
    )


def _run_pre_fs_checks(
    sched: Any,
    path: Any,
    op: str,
    loc: str,
    ident: int,
    *,
    need_hermetic: bool,
    need_temp: bool,
) -> None:
    if need_hermetic:
        _IN_HERMETIC_FS_HOOK.add(ident)
        try:
            with _orig.suspend_blockbuster():
                sched.check_hermetic_fs(path, op=op, loc=loc)
        finally:
            _IN_HERMETIC_FS_HOOK.discard(ident)
    if need_temp:
        rec_temp = getattr(sched, "record_temp_access", None)
        if rec_temp is not None:
            _IN_MANIFEST_HOOK.add(ident)
            try:
                with _orig.suspend_blockbuster():
                    rec_temp(path, op, loc=loc)
            finally:
                _IN_MANIFEST_HOOK.discard(ident)


def _resolve_dir_fd_path(dir_fd: int) -> str | None:
    if isinstance(dir_fd, bool) or not isinstance(dir_fd, int) or dir_fd < 0:
        return None
    with _orig.suspend_blockbuster():
        if fcntl is not None and hasattr(fcntl, "F_GETPATH"):
            try:
                raw = fcntl.fcntl(dir_fd, fcntl.F_GETPATH, b"\x00" * 1024)
                raw_path = raw.split(b"\x00", 1)[0]
                if raw_path:
                    return os.fsdecode(raw_path)
            except OSError as exc:
                if exc.errno == errno.EBADF:
                    with _TRACKED_FD_LOCK:
                        _TRACKED_OPEN_FD_PATHS.pop(dir_fd, None)
                    return None
        try:
            target = os.readlink(f"/proc/self/fd/{dir_fd}")
            if target and os.path.isabs(target):
                return target
        except OSError:
            pass
        try:
            _orig.orig_os_fstat(dir_fd)
        except OSError:
            with _TRACKED_FD_LOCK:
                _TRACKED_OPEN_FD_PATHS.pop(dir_fd, None)
            return None
        with _TRACKED_FD_LOCK:
            return _TRACKED_OPEN_FD_PATHS.get(dir_fd)


def _before_fs_op(path: Any, op: str, *, start_depth: int = 3) -> tuple[Any, bool]:
    if isinstance(path, int):
        return None, True
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return None, True
    ident = _orig.orig_get_ident()
    if ident in _IN_HERMETIC_FS_HOOK or ident in _IN_MANIFEST_HOOK:
        return None, True
    need_hermetic = bool(sched.hermetic_fs_active)
    need_temp = getattr(sched, "temp_tracker", None) is not None
    need_manifest = bool(getattr(sched, "record_manifest", False))
    if not (need_hermetic or need_temp or need_manifest):
        return None, True
    skip, loc = _inspect_fs_caller(
        sched, _HERMETIC_WRAPPER_MODULES, _HERMETIC_INTERNAL_SKIP_PREFIXES, start_depth=start_depth
    )
    if skip:
        return None, True
    _run_pre_fs_checks(sched, path, op, loc, ident, need_hermetic=need_hermetic, need_temp=need_temp)
    return sched, False


def _before_dir_fd_fs_op(
    path: Any,
    op: str,
    *,
    dir_fd: int | None = None,
    start_depth: int = 4,
) -> tuple[Any, Any, str | None, bool]:
    if isinstance(path, int):
        return None, path, None, True
    try:
        raw_p = os.fspath(path)
    except TypeError:
        return None, path, None, True
    uses_dir_fd = dir_fd is not None and (_AT_FDCWD is None or dir_fd != _AT_FDCWD)
    if not uses_dir_fd or os.path.isabs(raw_p):
        sched, skip = _before_fs_op(path, op, start_depth=start_depth)
        return sched, path, None, skip

    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return None, path, None, True
    ident = _orig.orig_get_ident()
    if ident in _IN_HERMETIC_FS_HOOK or ident in _IN_MANIFEST_HOOK:
        return None, path, None, True
    need_hermetic = bool(sched.hermetic_fs_active)
    need_temp = getattr(sched, "temp_tracker", None) is not None
    need_manifest = bool(getattr(sched, "record_manifest", False))
    if not (need_hermetic or need_temp or need_manifest):
        return None, path, None, True
    skip, loc = _inspect_fs_caller(
        sched, _HERMETIC_WRAPPER_MODULES, _HERMETIC_INTERNAL_SKIP_PREFIXES, start_depth=start_depth
    )
    if skip:
        return None, path, None, True

    resolved_dir = _resolve_dir_fd_path(dir_fd)  # type: ignore[arg-type]
    if resolved_dir is None:
        if need_hermetic:
            _IN_HERMETIC_FS_HOOK.add(ident)
            try:
                with _orig.suspend_blockbuster():
                    sched.check_unresolvable_dir_fd_fs(dir_fd, raw_p, op=op, loc=loc)  # type: ignore[arg-type]
            finally:
                _IN_HERMETIC_FS_HOOK.discard(ident)
        return sched, None, None, True

    effective_path = _orig.orig_path_join(resolved_dir, os.fsdecode(raw_p))
    _run_pre_fs_checks(
        sched, effective_path, op, loc, ident, need_hermetic=need_hermetic, need_temp=need_temp
    )
    return sched, effective_path, resolved_dir, False


def _after_fs_manifest(
    sched: Any,
    path: Any,
    *,
    record_read: bool = False,
    record_write: bool = False,
) -> None:
    if sched is None or not getattr(sched, "record_manifest", False) or sched._should_bypass_sync():
        return
    ident = _orig.orig_get_ident()
    if ident in _IN_MANIFEST_HOOK:
        return
    _IN_MANIFEST_HOOK.add(ident)
    try:
        with _orig.suspend_blockbuster():
            if record_read:
                rec_read = getattr(sched, "record_file_read", None)
                if rec_read is not None:
                    rec_read(path)
            if record_write:
                rec_acc = getattr(sched, "record_fs_access", None)
                if rec_acc is not None:
                    rec_acc(path)
    finally:
        _IN_MANIFEST_HOOK.discard(ident)


def _is_sota_fs_internal_caller(depth: int = 2) -> bool:
    try:
        mod = sys._getframe(depth).f_globals.get("__name__", "")
    except Exception:
        return False
    return any(mod == p or mod.startswith(p + ".") for p in _SOTA_FS_INTERNAL_PREFIXES)


def _check_sota_fs_case_mismatch(path: Any, sched: Any, cfg: Any) -> None:
    if not cfg.detect_fs_case_mismatch or _is_sota_fs_internal_caller(3):
        return
    ident = _orig.orig_get_ident()
    if ident in _IN_HERMETIC_FS_HOOK:
        return
    _IN_HERMETIC_FS_HOOK.add(ident)
    try:
        finding = get_active_fs_case_detector().check_path(
            path,
            loc=_caller_loc(sched) if sched else "",
        )
    finally:
        _IN_HERMETIC_FS_HOOK.discard(ident)
    if finding is not None and cfg.fail_on_fs_case_mismatch:
        raise FileNotFoundError(finding.message)


def _patched_builtins_open(
    file: Any,
    mode: str = "r",
    buffering: int = -1,
    encoding: str | None = None,
    errors: str | None = None,
    newline: str | None = None,
    closefd: bool = True,
    opener: Any = None,
) -> Any:
    mode_str = mode if isinstance(mode, str) else ""
    op = "fs.write" if any(c in mode_str for c in ("w", "a", "x", "+")) else "fs.read"
    sched, skip = _before_fs_op(file, op)
    sota_cfg = get_sota_config() if (is_sota_enabled() and not isinstance(file, int)) else None
    if sota_cfg is not None:
        _check_sota_fs_case_mismatch(file, sched, sota_cfg)
    fp = _orig.orig_builtins_open(file, mode, buffering, encoding, errors, newline, closefd, opener)
    if not skip:
        _after_fs_manifest(
            sched,
            file,
            record_read=(op == "fs.read" or "+" in mode_str),
            record_write=(op == "fs.write"),
        )
    if sota_cfg is not None and sota_cfg.fs_chaos and not _is_sota_fs_internal_caller():
        fp = get_active_fs_chaos().wrap_file(fp)
    return fp


def _patched_io_open(
    file: Any,
    mode: str = "r",
    buffering: int = -1,
    encoding: str | None = None,
    errors: str | None = None,
    newline: str | None = None,
    closefd: bool = True,
    opener: Any = None,
) -> Any:
    mode_str = mode if isinstance(mode, str) else ""
    op = "fs.write" if any(c in mode_str for c in ("w", "a", "x", "+")) else "fs.read"
    sched, skip = _before_fs_op(file, op)
    sota_cfg = get_sota_config() if (is_sota_enabled() and not isinstance(file, int)) else None
    if sota_cfg is not None:
        _check_sota_fs_case_mismatch(file, sched, sota_cfg)
    fp = _orig.orig_io_open(file, mode, buffering, encoding, errors, newline, closefd, opener)
    if not skip:
        _after_fs_manifest(
            sched,
            file,
            record_read=(op == "fs.read" or "+" in mode_str),
            record_write=(op == "fs.write"),
        )
    if sota_cfg is not None and sota_cfg.fs_chaos and not _is_sota_fs_internal_caller():
        fp = get_active_fs_chaos().wrap_file(fp)
    return fp


def _track_opened_fd_path(fd: int, path: Any, dir_fd: int | None, resolved_dir: str | None) -> None:
    tracked_path: str | None = None
    if not isinstance(path, int):
        try:
            raw_p = os.fspath(path)
        except TypeError:
            raw_p = None
        if raw_p is not None:
            uses_dir_fd = dir_fd is not None and (_AT_FDCWD is None or dir_fd != _AT_FDCWD)
            if not uses_dir_fd or os.path.isabs(raw_p):
                tracked_path = _orig.safe_abspath(raw_p)
            else:
                if resolved_dir is None:
                    resolved_dir = _resolve_dir_fd_path(dir_fd)  # type: ignore[arg-type]
                if resolved_dir is not None:
                    tracked_path = _orig.orig_path_normpath(
                        _orig.orig_path_join(resolved_dir, os.fsdecode(raw_p))
                    )
    with _TRACKED_FD_LOCK:
        if tracked_path is not None:
            _TRACKED_OPEN_FD_PATHS[fd] = tracked_path
        else:
            _TRACKED_OPEN_FD_PATHS.pop(fd, None)


def _patched_os_open(path: Any, flags: int, mode: int = 0o777, *, dir_fd: int | None = None) -> int:
    write_flags = os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC | os.O_APPEND
    is_write = bool(flags & write_flags)
    is_read = (flags & os.O_ACCMODE) in (os.O_RDONLY, os.O_RDWR)
    op = "fs.write" if is_write else "fs.read"
    sched, effective_path, resolved_dir, skip = _before_dir_fd_fs_op(path, op, dir_fd=dir_fd)
    if effective_path is not None and not isinstance(effective_path, int) and is_sota_enabled():
        _check_sota_fs_case_mismatch(effective_path, sched, get_sota_config())
    fd = _orig.orig_os_open(path, flags, mode, dir_fd=dir_fd)
    _track_opened_fd_path(fd, path, dir_fd, resolved_dir)
    if not skip and effective_path is not None:
        _after_fs_manifest(sched, effective_path, record_read=is_read, record_write=is_write)
    return fd


def _patched_os_close(fd: int) -> None:
    with _TRACKED_FD_LOCK:
        _TRACKED_OPEN_FD_PATHS.pop(fd, None)
    _orig.orig_os_close(fd)


def _is_coop_pipe_fd(fd: int, sched: Any) -> bool:
    if (
        os.name != "posix"
        or sched is None
        or sched._should_bypass_sync()
        or sched.live_thread_count <= 1
        or sched.get_managed_thread() is None
    ):
        return False
    try:
        st = _orig.orig_os_fstat(fd)
    except OSError:
        return False
    if not stat.S_ISFIFO(st.st_mode):
        return False
    try:
        return bool(os.get_blocking(fd))
    except OSError:
        return False


def _coop_pipe_yield_step(
    fd: int, sched: Any, loc: str, *, for_write: bool
) -> None:
    if (
        sched.has_uncaught_thread_error()
        and sched.all_other_threads_blocked_without_deadline()
    ):
        sched.abort_if_uncaught_thread_error()
    before_ns = sched.virtual_time_ns
    has_other_runnable = False
    try:
        has_other_runnable = bool(sched.has_other_runnable_threads())
    except Exception:
        has_other_runnable = False
    sched.selector_yield(loc=loc, step_ns=1_000_000)
    if (
        not has_other_runnable
        and sched.virtual_time_ns > before_ns
        and sched.all_other_threads_blocked_without_deadline()
    ):
        try:
            if for_write:
                _orig.orig_select_select([], [fd], [], 0.001)
            else:
                _orig.orig_select_select([fd], [], [], 0.001)
        except (OSError, ValueError):
            pass


def _patched_os_read(fd: int, n: int) -> bytes:
    if is_sota_enabled() and not _is_sota_fs_internal_caller():
        if get_sota_config().fs_chaos:
            n = get_active_fs_chaos().cap_read(n)
    sched = get_active_scheduler()
    if n <= 0 or not _is_coop_pipe_fd(fd, sched):
        return _orig.orig_os_read(fd, n)
    assert sched is not None
    loc = _caller_loc(sched)
    while True:
        if _should_abort_coop_socket_poll(sched):
            return _orig.orig_os_read(fd, n)
        try:
            r_ready, _, _ = _orig.orig_select_select([fd], [], [], 0)
        except (OSError, ValueError):
            return _orig.orig_os_read(fd, n)
        if r_ready:
            was_blocking = False
            try:
                was_blocking = bool(os.get_blocking(fd))
                if was_blocking:
                    os.set_blocking(fd, False)
                return _orig.orig_os_read(fd, n)
            except BlockingIOError:
                pass
            except OSError as exc:
                if exc.errno not in (errno.EAGAIN, errno.EWOULDBLOCK):
                    raise
            finally:
                if was_blocking:
                    try:
                        os.set_blocking(fd, True)
                    except OSError:
                        pass
        _coop_pipe_yield_step(fd, sched, loc, for_write=False)


def _patched_os_write(fd: int, data: Any) -> int:
    if is_sota_enabled() and not _is_sota_fs_internal_caller():
        if get_sota_config().fs_chaos:
            capped = get_active_fs_chaos().cap_write(len(data))
            if capped < len(data):
                data = data[:capped]
    sched = get_active_scheduler()
    if not _is_coop_pipe_fd(fd, sched):
        return _ORIG_OS_WRITE(fd, data)
    assert sched is not None
    with memoryview(data).cast("B") as view:
        total = view.nbytes
        if total == 0:
            return _ORIG_OS_WRITE(fd, data)
        loc = _caller_loc(sched)
        offset = 0
        while offset < total:
            if _should_abort_coop_socket_poll(sched):
                chunk = data if offset == 0 else view[offset:]
                try:
                    rem = int(_ORIG_OS_WRITE(fd, chunk))
                except OSError:
                    if offset > 0:
                        return offset
                    raise
                return offset + rem
            try:
                _, w_ready, _ = _orig.orig_select_select([], [fd], [], 0)
            except (OSError, ValueError):
                if offset > 0:
                    return offset
                return _ORIG_OS_WRITE(fd, data)
            if w_ready:
                was_blocking = False
                written = 0
                try:
                    was_blocking = bool(os.get_blocking(fd))
                    if was_blocking:
                        os.set_blocking(fd, False)
                    chunk = data if offset == 0 else view[offset:]
                    written = int(_ORIG_OS_WRITE(fd, chunk))
                except BlockingIOError:
                    written = 0
                except OSError as exc:
                    if exc.errno not in (errno.EAGAIN, errno.EWOULDBLOCK):
                        if offset > 0:
                            return offset
                        raise
                    written = 0
                finally:
                    if was_blocking:
                        try:
                            os.set_blocking(fd, True)
                        except OSError:
                            pass
                if written > 0:
                    offset += written
                    if offset >= total:
                        return offset
                    continue
            _coop_pipe_yield_step(fd, sched, loc, for_write=True)
        return offset


def _patched_os_remove(path: Any, *, dir_fd: int | None = None) -> None:
    sched, effective_path, _resolved_dir, skip = _before_dir_fd_fs_op(path, "fs.delete", dir_fd=dir_fd)
    _orig.orig_os_remove(path, dir_fd=dir_fd)
    if not skip and effective_path is not None:
        _after_fs_manifest(sched, effective_path, record_write=True)


def _patched_os_unlink(path: Any, *, dir_fd: int | None = None) -> None:
    sched, effective_path, _resolved_dir, skip = _before_dir_fd_fs_op(path, "fs.delete", dir_fd=dir_fd)
    _orig.orig_os_unlink(path, dir_fd=dir_fd)
    if not skip and effective_path is not None:
        _after_fs_manifest(sched, effective_path, record_write=True)


def _patched_os_rmdir(path: Any, *, dir_fd: int | None = None) -> None:
    sched, effective_path, _resolved_dir, skip = _before_dir_fd_fs_op(path, "fs.delete", dir_fd=dir_fd)
    _orig.orig_os_rmdir(path, dir_fd=dir_fd)
    if not skip and effective_path is not None:
        _after_fs_manifest(sched, effective_path, record_write=True)


def _patched_os_mkdir(path: Any, mode: int = 0o777, *, dir_fd: int | None = None) -> None:
    sched, effective_path, _resolved_dir, skip = _before_dir_fd_fs_op(path, "fs.mkdir", dir_fd=dir_fd)
    _orig.orig_os_mkdir(path, mode, dir_fd=dir_fd)
    if not skip and effective_path is not None:
        _after_fs_manifest(sched, effective_path, record_write=True)


def _patched_os_makedirs(name: Any, mode: int = 0o777, exist_ok: bool = False) -> None:
    sched, skip = _before_fs_op(name, "fs.mkdir")
    ident = _orig.orig_get_ident()
    if ident in _IN_HERMETIC_FS_HOOK:
        _orig.orig_os_makedirs(name, mode, exist_ok)
        return
    _IN_HERMETIC_FS_HOOK.add(ident)
    _IN_MANIFEST_HOOK.add(ident)
    try:
        _orig.orig_os_makedirs(name, mode, exist_ok)
    finally:
        _IN_MANIFEST_HOOK.discard(ident)
        _IN_HERMETIC_FS_HOOK.discard(ident)
    if not skip:
        _after_fs_manifest(sched, name, record_write=True)


def _patched_os_rename(
    src: Any, dst: Any, *, src_dir_fd: int | None = None, dst_dir_fd: int | None = None
) -> None:
    sched1, eff_src, _dir1, skip1 = _before_dir_fd_fs_op(src, "fs.write", dir_fd=src_dir_fd)
    sched2, eff_dst, _dir2, skip2 = _before_dir_fd_fs_op(dst, "fs.write", dir_fd=dst_dir_fd)
    _orig.orig_os_rename(src, dst, src_dir_fd=src_dir_fd, dst_dir_fd=dst_dir_fd)
    if not skip1 and eff_src is not None:
        _after_fs_manifest(sched1, eff_src, record_write=True)
    if not skip2 and eff_dst is not None:
        _after_fs_manifest(sched2, eff_dst, record_write=True)


def _patched_os_replace(
    src: Any, dst: Any, *, src_dir_fd: int | None = None, dst_dir_fd: int | None = None
) -> None:
    sched1, eff_src, _dir1, skip1 = _before_dir_fd_fs_op(src, "fs.write", dir_fd=src_dir_fd)
    sched2, eff_dst, _dir2, skip2 = _before_dir_fd_fs_op(dst, "fs.write", dir_fd=dst_dir_fd)
    _orig.orig_os_replace(src, dst, src_dir_fd=src_dir_fd, dst_dir_fd=dst_dir_fd)
    if not skip1 and eff_src is not None:
        _after_fs_manifest(sched1, eff_src, record_write=True)
    if not skip2 and eff_dst is not None:
        _after_fs_manifest(sched2, eff_dst, record_write=True)


# ----------------------------------------------------------------------
# Cross-Host Portability (CPU count, Timezone) & Cooperative Selectors
# ----------------------------------------------------------------------


def _rewind_cpu_count() -> int | None:
    sched = get_active_scheduler()
    if sched is not None:
        return sched.virtual_cpus
    return _orig.orig_cpu_count()


def _rewind_process_cpu_count() -> int | None:
    sched = get_active_scheduler()
    if sched is not None:
        return sched.virtual_cpus
    assert _orig.orig_process_cpu_count is not None
    return _orig.orig_process_cpu_count()


def apply_session_timezone(tz_name: str) -> tuple[bool, str | None]:
    """Apply session timezone via TZ + time.tzset(), returning (had_tz, prev_tz)."""
    had_tz = "TZ" in os.environ
    prev_tz = os.environ.get("TZ")
    os.environ["TZ"] = tz_name
    if hasattr(time, "tzset"):
        time.tzset()
    return had_tz, prev_tz


def restore_session_timezone(had_tz: bool, prev_tz: str | None) -> None:
    """Restore previous TZ environment variable and call time.tzset()."""
    if had_tz and prev_tz is not None:
        os.environ["TZ"] = prev_tz
    else:
        os.environ.pop("TZ", None)
    if hasattr(time, "tzset"):
        time.tzset()


def _cooperative_select_poll(
    sched: Any,
    timeout: float | None,
    poll_fn: Callable[[float | None], Any],
    is_ready: Callable[[Any], bool],
    empty_result: Any,
    has_fds: bool = True,
) -> Any:
    if timeout is not None and timeout <= 0:
        return poll_fn(timeout)
    if sched.live_thread_count <= 1:
        bounded = timeout is not None and math.isfinite(timeout)
        ready = poll_fn(min(timeout, 0.05) if has_fds and bounded else 0)
        if is_ready(ready):
            return ready
        if timeout is not None and timeout > 0 and math.isfinite(timeout):
            sched.advance_virtual_time_ns(
                max(1, math.ceil(timeout * 1_000_000_000)),
                absorb_read_offset=False,
            )
            return empty_result
        if sched.has_uncaught_thread_error():
            sched.abort_if_uncaught_thread_error()
        return poll_fn(timeout)

    deadline_ns: int | None = None
    if timeout is not None and math.isfinite(timeout):
        deadline_ns = sched.virtual_time_ns + max(1, math.ceil(timeout * 1_000_000_000))

    loc = _caller_loc(sched)
    while True:
        ready = poll_fn(0)
        if is_ready(ready):
            return ready
        if sched.live_thread_count <= 1:
            if deadline_ns is None:
                if sched.has_uncaught_thread_error():
                    sched.abort_if_uncaught_thread_error()
                return poll_fn(None)
            rem_ns = deadline_ns - sched.virtual_time_ns
            if rem_ns <= 0:
                return empty_result
            return _cooperative_select_poll(
                sched, rem_ns / 1e9, poll_fn, is_ready, empty_result, has_fds
            )
        if (
            deadline_ns is None
            and sched.has_uncaught_thread_error()
            and sched.all_other_threads_blocked_without_deadline()
        ):
            sched.abort_if_uncaught_thread_error()
        if deadline_ns is not None:
            remaining_ns = deadline_ns - sched.virtual_time_ns
            if remaining_ns <= 0:
                return empty_result
            step_ns = min(1_000_000, remaining_ns)
        else:
            step_ns = 1_000_000
        sched.selector_yield(loc=loc, step_ns=step_ns)


def _real_time_select_poll(
    sched: Any,
    timeout: float | None,
    poll_fn: Callable[[float | None], Any],
    is_ready: Callable[[Any], bool],
    empty_result: Any,
) -> Any:
    if timeout is not None and timeout <= 0:
        ready = poll_fn(0)
        return ready if is_ready(ready) else empty_result
    slice_s = min(timeout, 0.02) if (timeout is not None and math.isfinite(timeout)) else 0.02
    if sched._in_prefix:
        while (
            sched._in_prefix
            and sched.has_other_runnable_threads()
            and sched.is_next_prefix_selector_yield()
        ):
            sched.touch_external_wait()
            if sched._abort_requested:
                raise RewindAbortError()
            sched.selector_yield(loc="", step_ns=0)
        if sched._in_prefix:
            res = poll_fn(slice_s)
            sched.touch_external_wait()
            return res
    if sched.has_other_runnable_threads():
        slice_deadline = _orig.orig_monotonic() + slice_s
        while True:
            sched.touch_external_wait()
            if sched._abort_requested:
                raise RewindAbortError()
            sched.selector_yield(loc="", step_ns=0)
            ready = poll_fn(0)
            if is_ready(ready):
                return ready
            if _orig.orig_monotonic() >= slice_deadline:
                return empty_result
            if not sched.has_other_runnable_threads():
                rem = max(0.0, slice_deadline - _orig.orig_monotonic())
                res = poll_fn(rem)
                sched.touch_external_wait()
                return res
    ready = poll_fn(0)
    if is_ready(ready):
        return ready
    res = poll_fn(slice_s)
    sched.touch_external_wait()
    return res


_ACTIVE_LOOP_SELECTOR_INTERNAL_FDS: dict[int, tuple[Any, frozenset[int]]] = {}


def _collect_loop_internal_fds(loop: Any) -> frozenset[int]:
    fds: list[int] = []
    for attr in ("_ssock", "_csock"):
        sock = getattr(loop, attr, None)
        if sock is None:
            continue
        try:
            fd = sock.fileno()
        except Exception:
            continue
        if isinstance(fd, int) and fd >= 0:
            fds.append(fd)
    return frozenset(fds)


def _selector_has_user_fds(selector: Any) -> bool:
    fd_map = selector.get_map()
    if not fd_map:
        return False
    internal_fds: frozenset[int] = frozenset()
    entry = _ACTIVE_LOOP_SELECTOR_INTERNAL_FDS.get(_orig.orig_get_ident())
    if entry is not None and entry[0] is selector:
        internal_fds = entry[1]
    else:
        try:
            loop = asyncio.events._get_running_loop()
        except Exception:
            loop = None
        if loop is not None and getattr(loop, "_selector", None) is selector:
            internal_fds = _collect_loop_internal_fds(loop)
    if not internal_fds:
        return True
    return any(key.fd not in internal_fds for key in fd_map.values())


def _poll_select_with_net_replay(
    wire: Any,
    rlist_seq: list[Any],
    wlist_seq: list[Any],
    xlist_seq: list[Any],
    timeout: float | None,
) -> tuple[list[Any], list[Any], list[Any]]:
    ready_vr, ready_vw, real_r, real_w, real_x, virt_sets = wire.poll_virtual_select(
        rlist_seq, wlist_seq, xlist_seq
    )
    virt_r_ids, virt_w_ids = virt_sets
    has_real = bool(real_r or real_w or real_x)
    if ready_vr or ready_vw:
        if has_real:
            rr, rw, rx = _orig.orig_select_select(real_r, real_w, real_x, 0)
        else:
            rr, rw, rx = ([], [], [])
    elif has_real:
        rr, rw, rx = _orig.orig_select_select(real_r, real_w, real_x, timeout)
    else:
        rr, rw, rx = ([], [], [])
    vr_ids = {id(x) for x in ready_vr}
    vw_ids = {id(x) for x in ready_vw}
    rr_ids = {id(x) for x in rr}
    rw_ids = {id(x) for x in rw}
    rx_ids = {id(x) for x in rx}
    r_out = [
        x for x in rlist_seq if (id(x) in vr_ids if id(x) in virt_r_ids else id(x) in rr_ids)
    ]
    w_out = [
        x for x in wlist_seq if (id(x) in vw_ids if id(x) in virt_w_ids else id(x) in rw_ids)
    ]
    x_out = [x for x in xlist_seq if id(x) in rx_ids]
    return (r_out, w_out, x_out)


def _poll_selector_with_net_replay(
    orig_select: Any,
    selector: Any,
    wire: Any,
    timeout: float | None,
) -> list[Any]:
    cur_map = selector.get_map()
    if not cur_map:
        return list(orig_select(selector, timeout))
    virt_ready, real_keys = wire.poll_virtual_selector_keys(
        list(cur_map.values()),
        event_read=selectors.EVENT_READ,
        event_write=selectors.EVENT_WRITE,
    )
    if not real_keys:
        return list(virt_ready)
    real_t = 0 if virt_ready else timeout
    real_r_fds = [k.fd for k in real_keys if k.events & selectors.EVENT_READ]
    real_w_fds = [k.fd for k in real_keys if k.events & selectors.EVENT_WRITE]
    real_ready: list[tuple[Any, int]] = []
    if real_r_fds or real_w_fds:
        r_ready_set: set[int] = set()
        w_ready_set: set[int] = set()
        try:
            r_out, w_out, _ = _orig.orig_select_select(real_r_fds, real_w_fds, [], real_t)
            r_ready_set = set(r_out)
            w_ready_set = set(w_out)
        except ValueError:
            poll_sel_cls = getattr(selectors, "PollSelector", None)
            if poll_sel_cls is None:
                raise
            tmp_sel = poll_sel_cls()
            try:
                mask_rw = selectors.EVENT_READ | selectors.EVENT_WRITE
                for k in real_keys:
                    if k.events & mask_rw:
                        tmp_sel.register(k.fd, k.events & mask_rw, k)
                for tmp_k, ev_mask in tmp_sel.select(real_t):
                    if ev_mask & selectors.EVENT_READ:
                        r_ready_set.add(tmp_k.fd)
                    if ev_mask & selectors.EVENT_WRITE:
                        w_ready_set.add(tmp_k.fd)
            finally:
                tmp_sel.close()
        for k in real_keys:
            ev = 0
            if (k.events & selectors.EVENT_READ) and k.fd in r_ready_set:
                ev |= selectors.EVENT_READ
            if (k.events & selectors.EVENT_WRITE) and k.fd in w_ready_set:
                ev |= selectors.EVENT_WRITE
            if ev:
                real_ready.append((k, ev))
    return list(virt_ready) + real_ready


def _make_patched_selector_select(orig_select: Any) -> Any:
    def _patched_select(self: Any, timeout: float | None = None) -> Any:
        sched = get_active_scheduler()
        sota_cfg = get_sota_config() if is_sota_enabled() else None
        if sota_cfg is not None and sota_cfg.net_replay:
            wire = get_active_wire_controller()
            fd_map = self.get_map()
            if fd_map:
                _prepare_select_replay_targets(wire, (k.fileobj for k in fd_map.values()))
            if wire.selector_has_virtual_keys(fd_map):
                if sched is None or sched._should_bypass_sync():
                    return _poll_selector_with_net_replay(orig_select, self, wire, timeout)
                if _orig.orig_get_ident() in _IN_REAL_WAIT_THREADS:
                    return _real_time_select_poll(
                        sched=sched,
                        timeout=timeout,
                        poll_fn=lambda t: _poll_selector_with_net_replay(orig_select, self, wire, t),
                        is_ready=bool,
                        empty_result=[],
                    )
                return _cooperative_select_poll(
                    has_fds=_selector_has_user_fds(self),
                    sched=sched,
                    timeout=timeout,
                    poll_fn=lambda t: _poll_selector_with_net_replay(orig_select, self, wire, t),
                    is_ready=bool,
                    empty_result=[],
                )
        if sched is None or sched._should_bypass_sync():
            return orig_select(self, timeout)
        if _orig.orig_get_ident() in _IN_REAL_WAIT_THREADS:
            return _real_time_select_poll(
                sched=sched,
                timeout=timeout,
                poll_fn=lambda t: orig_select(self, t),
                is_ready=bool,
                empty_result=[],
            )
        return _cooperative_select_poll(
            has_fds=_selector_has_user_fds(self),
            sched=sched,
            timeout=timeout,
            poll_fn=lambda t: orig_select(self, t),
            is_ready=bool,
            empty_result=[],
        )

    return _patched_select


def _patched_select_select(
    rlist: Any,
    wlist: Any,
    xlist: Any,
    timeout: float | None = None,
) -> tuple[list[Any], list[Any], list[Any]]:
    sched = get_active_scheduler()
    sota_cfg = get_sota_config() if is_sota_enabled() else None
    if sota_cfg is not None and sota_cfg.net_replay:
        rlist_seq = list(rlist)
        wlist_seq = list(wlist)
        xlist_seq = list(xlist)
        wire = get_active_wire_controller()
        _prepare_select_replay_targets(wire, (*rlist_seq, *wlist_seq, *xlist_seq))
        if wire.has_virtual_targets(rlist_seq, wlist_seq, xlist_seq):
            if sched is None or sched._should_bypass_sync():
                return _poll_select_with_net_replay(wire, rlist_seq, wlist_seq, xlist_seq, timeout)
            if _orig.orig_get_ident() in _IN_REAL_WAIT_THREADS:
                return _real_time_select_poll(
                    sched=sched,
                    timeout=timeout,
                    poll_fn=lambda t: _poll_select_with_net_replay(
                        wire, rlist_seq, wlist_seq, xlist_seq, t
                    ),
                    is_ready=lambda res: bool(res[0] or res[1] or res[2]),
                    empty_result=([], [], []),
                )
            if timeout is not None and timeout <= 0:
                return _poll_select_with_net_replay(wire, rlist_seq, wlist_seq, xlist_seq, timeout)
            return _cooperative_select_poll(
                has_fds=bool(rlist_seq or wlist_seq or xlist_seq),
                sched=sched,
                timeout=timeout,
                poll_fn=lambda t: _poll_select_with_net_replay(
                    wire, rlist_seq, wlist_seq, xlist_seq, t
                ),
                is_ready=lambda res: bool(res[0] or res[1] or res[2]),
                empty_result=([], [], []),
            )
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_select_select(rlist, wlist, xlist, timeout)
    if _orig.orig_get_ident() in _IN_REAL_WAIT_THREADS:
        rlist_seq = list(rlist)
        wlist_seq = list(wlist)
        xlist_seq = list(xlist)
        return _real_time_select_poll(
            sched=sched,
            timeout=timeout,
            poll_fn=lambda t: _orig.orig_select_select(rlist_seq, wlist_seq, xlist_seq, t),
            is_ready=lambda res: bool(res[0] or res[1] or res[2]),
            empty_result=([], [], []),
        )
    if timeout is not None and timeout <= 0:
        return _orig.orig_select_select(rlist, wlist, xlist, timeout)
    rlist_seq = list(rlist)
    wlist_seq = list(wlist)
    xlist_seq = list(xlist)
    return _cooperative_select_poll(
        has_fds=bool(rlist_seq or wlist_seq or xlist_seq),
        sched=sched,
        timeout=timeout,
        poll_fn=lambda t: _orig.orig_select_select(rlist_seq, wlist_seq, xlist_seq, t),
        is_ready=lambda res: bool(res[0] or res[1] or res[2]),
        empty_result=([], [], []),
    )


# ----------------------------------------------------------------------
# Cooperative Multiprocessing Pool, Queue, Process & Connection Hooks
# ----------------------------------------------------------------------


class _MpInternalThread(_orig.orig_Thread):  # type: ignore[misc]
    """Internal OS thread used by multiprocessing Pool/Queue helpers."""

    _is_rewind_internal = True

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        self._started = _orig.orig_Event()

    def run(self) -> None:
        ident = _orig.orig_get_ident()
        register_internal_os_thread(ident)
        try:
            super().run()
        finally:
            unregister_internal_os_thread(ident)

    def join(self, timeout: float | None = None) -> None:
        sched = get_active_scheduler()
        if sched is None or sched._should_bypass_sync() or self is _orig.orig_current_thread():
            super().join(timeout)
            return
        real_endtime = _orig.orig_monotonic() + max(0.0, timeout) if timeout is not None else None
        delay = 0.001
        sched.enter_external_wait()
        try:
            while self.is_alive():
                timed_out, delay = _real_wait_step(sched, real_endtime, delay, _orig.orig_sleep)
                if timed_out:
                    return
            super().join(0)
        finally:
            sched.exit_external_wait()


class _UnpatchedMpThreading:
    Thread = _MpInternalThread
    Lock = _orig.orig_Lock
    RLock = _orig.orig_RLock
    Condition = _orig.orig_Condition
    Event = _orig.orig_Event
    Semaphore = _orig.orig_Semaphore
    BoundedSemaphore = _orig.orig_BoundedSemaphore
    Barrier = _orig.orig_Barrier
    current_thread = staticmethod(_orig.orig_current_thread)

    def __getattr__(self, name: str) -> Any:
        return getattr(threading, name)


class _UnpatchedMpQueue:
    Queue = _orig.orig_Queue
    LifoQueue = _orig.orig_LifoQueue
    PriorityQueue = _orig.orig_PriorityQueue
    SimpleQueue = _orig.orig_SimpleQueue
    Empty = queue.Empty
    Full = queue.Full

    def __getattr__(self, name: str) -> Any:
        return getattr(queue, name)


_UNPATCHED_MP_THREADING = _UnpatchedMpThreading()
_UNPATCHED_MP_QUEUE = _UnpatchedMpQueue()


def _wait_readable_fd(reader: Any, timeout_s: float) -> None:
    try:
        _orig.orig_select_select([reader], [], [], timeout_s)
    except (OSError, ValueError, TypeError):
        _orig.orig_sleep(timeout_s)


def _patched_mp_spawnv_passfds(path: Any, args: Any, passfds: Any) -> int:
    has_rewind_env = False
    env_list: list[bytes] | None = None
    ident = _orig.orig_get_ident()
    _IN_ENV_HOOK.add(ident)
    try:
        for k in os.environ:
            if k.startswith("REWIND_"):
                has_rewind_env = True
                break
        if has_rewind_env:
            env_list = []
            for k in os.environ:
                if k.startswith("REWIND_"):
                    continue
                v = _orig.orig_environ_getitem(os.environ, k)
                k_b = os.fsencode(k)
                if b"=" in k_b:
                    continue
                env_list.append(k_b + b"=" + os.fsencode(v))
    finally:
        _IN_ENV_HOOK.discard(ident)

    if env_list is not None:
        import _posixsubprocess

        passfds_t = tuple(sorted(map(int, passfds)))
        errpipe_read, errpipe_write = os.pipe()
        try:
            pid = _posixsubprocess.fork_exec(
                args,
                [path],
                True,
                passfds_t,
                None,
                env_list,
                -1,
                -1,
                -1,
                -1,
                -1,
                -1,
                errpipe_read,
                errpipe_write,
                False,
                False,
                -1,
                None,
                None,
                None,
                -1,
                None,
                getattr(subprocess, "_USE_VFORK", False),
            )
        finally:
            os.close(errpipe_read)
            os.close(errpipe_write)
    else:
        pid = _orig.orig_mp_spawnv_passfds(path, args, passfds)

    _register_child_pid_everywhere(pid, _get_child_pgid(pid) if isinstance(pid, int) else None)
    return pid


def _patched_mp_BaseProcess_start(self: Any) -> Any:
    res = _orig.orig_mp_BaseProcess_start(self)
    popen = getattr(self, "_popen", None)
    pid = getattr(popen, "pid", None) if popen is not None else None
    if isinstance(pid, int) and pid > 0:
        _register_child_pid_everywhere(pid, _get_child_pgid(pid))
    return res


def _patched_mp_BaseProcess_join(self: Any, timeout: float | None = None) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        res = _orig.orig_mp_BaseProcess_join(self, timeout)
        popen = getattr(self, "_popen", None)
        if popen is not None and getattr(popen, "returncode", None) is not None:
            _unregister_child_pid_everywhere(getattr(popen, "pid", None))
        return res
    if getattr(self, "_popen", None) is None or getattr(self, "_closed", False):
        return _orig.orig_mp_BaseProcess_join(self, timeout)
    # Validate state (closed / parent_pid / started) and perform initial non-blocking check.
    _orig.orig_mp_BaseProcess_join(self, 0)
    if getattr(self._popen, "returncode", None) is not None:
        _unregister_child_pid_everywhere(getattr(self._popen, "pid", None))
        return None
    if timeout is not None and timeout <= 0:
        return None

    real_endtime = _orig.orig_monotonic() + timeout if timeout is not None else None
    delay = 0.001
    sched.enter_external_wait()
    try:
        while True:
            if self._popen.poll() is not None:
                mp_process._children.discard(self)
                _unregister_child_pid_everywhere(getattr(self._popen, "pid", None))
                return None
            timed_out, delay = _real_wait_step(
                sched, real_endtime, delay, _orig.orig_sleep
            )
            if timed_out:
                return None
    finally:
        sched.exit_external_wait()


def _patched_mp_Pool_init(
    self: Any,
    processes: int | None = None,
    initializer: Any = None,
    initargs: Any = (),
    maxtasksperchild: int | None = None,
    context: Any = None,
) -> None:
    if isinstance(self, _orig.orig_mp_ThreadPool):
        _orig.orig_mp_Pool_init(self, processes, initializer, initargs, maxtasksperchild, context)
        return
    with _MP_POOL_INIT_LOCK:
        prev_threading = mp_pool.threading
        prev_queue = mp_pool.queue
        mp_pool.threading = _UNPATCHED_MP_THREADING  # type: ignore[assignment]
        mp_pool.queue = _UNPATCHED_MP_QUEUE  # type: ignore[assignment]
        try:
            _orig.orig_mp_Pool_init(self, processes, initializer, initargs, maxtasksperchild, context)
        finally:
            mp_pool.threading = prev_threading
            mp_pool.queue = prev_queue


def _patched_mp_Pool_terminate_pool(
    cls: Any,
    taskqueue: Any,
    inqueue: Any,
    outqueue: Any,
    pool: Any,
    change_notifier: Any,
    worker_handler: Any,
    task_handler: Any,
    result_handler: Any,
    cache: Any,
) -> Any:
    is_thread_pool = issubclass(cls, _orig.orig_mp_ThreadPool)
    sched = get_active_scheduler()
    use_external_wait = (
        not is_thread_pool and sched is not None and not sched._should_bypass_sync()
    )
    if use_external_wait:
        sched.enter_external_wait()
    try:
        return _orig.orig_mp_Pool_terminate_pool.__func__(
            cls,
            taskqueue,
            inqueue,
            outqueue,
            pool,
            change_notifier,
            worker_handler,
            task_handler,
            result_handler,
            cache,
        )
    finally:
        if use_external_wait:
            sched.exit_external_wait()
        if not is_thread_pool and pool:
            for p in pool:
                if getattr(p, "exitcode", None) is not None:
                    _unregister_child_pid_everywhere(getattr(p, "pid", None))


def _patched_mp_ApplyResult_init(
    self: Any, pool: Any, callback: Any, error_callback: Any
) -> None:
    if isinstance(pool, _orig.orig_mp_ThreadPool):
        _orig.orig_mp_ApplyResult_init(self, pool, callback, error_callback)
        return
    with _MP_POOL_INIT_LOCK:
        prev_threading = mp_pool.threading
        mp_pool.threading = _UNPATCHED_MP_THREADING  # type: ignore[assignment]
        try:
            _orig.orig_mp_ApplyResult_init(self, pool, callback, error_callback)
        finally:
            mp_pool.threading = prev_threading


def _patched_mp_ApplyResult_wait(self: Any, timeout: float | None = None) -> None:
    ev = getattr(self, "_event", None)
    if isinstance(ev, RewindEvent) or not isinstance(ev, (_orig.orig_Event, _orig.orig_Event_type)):
        _orig.orig_mp_ApplyResult_wait(self, timeout)
        return
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_mp_ApplyResult_wait(self, timeout)
        return
    if ev.is_set():
        return
    if timeout is not None and timeout <= 0:
        ev.wait(timeout)
        return
    real_endtime = _orig.orig_monotonic() + timeout if timeout is not None else None
    delay = 0.001
    sched.enter_external_wait()
    try:
        while not ev.is_set():
            timed_out, delay = _real_wait_step(sched, real_endtime, delay, ev.wait)
            if timed_out:
                return
    finally:
        sched.exit_external_wait()


def _patched_mp_IMapIterator_init(self: Any, pool: Any) -> None:
    if isinstance(pool, _orig.orig_mp_ThreadPool):
        _orig.orig_mp_IMapIterator_init(self, pool)
        return
    with _MP_POOL_INIT_LOCK:
        prev_threading = mp_pool.threading
        mp_pool.threading = _UNPATCHED_MP_THREADING  # type: ignore[assignment]
        try:
            _orig.orig_mp_IMapIterator_init(self, pool)
        finally:
            mp_pool.threading = prev_threading


def _patched_mp_IMapIterator_next(self: Any, timeout: float | None = None) -> Any:
    cond = getattr(self, "_cond", None)
    if isinstance(cond, RewindCondition):
        return _orig.orig_mp_IMapIterator_next(self, timeout)
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_mp_IMapIterator_next(self, timeout)
    real_endtime = _orig.orig_monotonic() + timeout if timeout is not None else None
    delay = 0.001
    sched.enter_external_wait()
    try:
        while True:
            with cond:
                try:
                    item = self._items.popleft()
                    break
                except IndexError:
                    if self._index == self._length:
                        self._pool = None
                        raise StopIteration from None
                    if real_endtime is not None:
                        rem = real_endtime - _orig.orig_monotonic()
                        if rem <= 0:
                            raise TimeoutError from None
                        slice_s = min(delay, rem, 0.02)
                    else:
                        slice_s = min(delay, 0.02)
                    if not sched.has_other_runnable_threads():
                        sched.touch_external_wait()
                        cond.wait(slice_s)
                        try:
                            item = self._items.popleft()
                            break
                        except IndexError:
                            if self._index == self._length:
                                self._pool = None
                                raise StopIteration from None
                            if real_endtime is not None and _orig.orig_monotonic() >= real_endtime:
                                raise TimeoutError from None
                            delay = min(delay * 2, 0.02)
                            continue
            sched.touch_external_wait()
            if sched._abort_requested:
                raise RewindAbortError()
            sched.selector_yield(loc="", step_ns=0)
            delay = min(delay * 2, 0.02)
    finally:
        sched.exit_external_wait()

    success, value = item
    if success:
        return value
    raise value


def _patched_mp_Queue_init(self: Any, maxsize: int = 0, *, ctx: Any) -> None:
    _orig.orig_mp_Queue_init(self, maxsize=maxsize, ctx=ctx)
    self._notempty = _orig.orig_Condition(_orig.orig_Lock())


def _patched_mp_Queue_start_thread(self: Any) -> Any:
    with _MP_POOL_INIT_LOCK:
        prev_threading = mp_queues.threading
        mp_queues.threading = _UNPATCHED_MP_THREADING  # type: ignore[assignment]
        try:
            return _orig.orig_mp_Queue_start_thread(self)
        finally:
            mp_queues.threading = prev_threading


def _patched_mp_Queue_get(self: Any, block: bool = True, timeout: float | None = None) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync() or not block:
        return _orig.orig_mp_Queue_get(self, block=block, timeout=timeout)
    if self._closed:
        raise ValueError(f"Queue {self!r} is closed")
    real_endtime = _orig.orig_monotonic() + timeout if timeout is not None else None
    delay = 0.001
    sched.enter_external_wait()
    try:
        while True:
            if self._rlock.acquire(False):
                try:
                    if self._poll(0):
                        res = self._recv_bytes()
                        self._sem.release()
                        return mp_queues._ForkingPickler.loads(res)
                finally:
                    self._rlock.release()
            timed_out, delay = _real_wait_step(
                sched,
                real_endtime,
                delay,
                lambda s: _wait_readable_fd(self._reader, s),
            )
            if timed_out:
                raise queue.Empty
    finally:
        sched.exit_external_wait()


def _patched_mp_SimpleQueue_get(self: Any) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_mp_SimpleQueue_get(self)
    delay = 0.001
    sched.enter_external_wait()
    try:
        while True:
            if self._rlock.acquire(False):
                try:
                    if self._reader.poll(0):
                        res = self._reader.recv_bytes()
                        return mp_queues._ForkingPickler.loads(res)
                finally:
                    self._rlock.release()
            _, delay = _real_wait_step(
                sched,
                None,
                delay,
                lambda s: _wait_readable_fd(self._reader, s),
            )
    finally:
        sched.exit_external_wait()


def _raw_mp_wait_poll(sel: Any, timeout: float | None) -> Any:
    raw_sel = _orig.orig_selector_selects.get(type(sel))
    if raw_sel is not None:
        return raw_sel(sel, timeout)
    return sel.select(timeout)


def _patched_mp_conn_wait(object_list: Any, timeout: float | None = None) -> list[Any]:
    sched = get_active_scheduler()
    WaitSel = mp_connection._WaitSelector
    if sched is None or sched._should_bypass_sync():
        if sched is None or timeout is None:
            return _orig.orig_mp_conn_wait(object_list, timeout)
        with WaitSel() as selector:
            for obj in object_list:
                selector.register(obj, selectors.EVENT_READ)
            deadline = _orig.orig_monotonic() + timeout
            cur_timeout: float | None = timeout
            while True:
                ready = _raw_mp_wait_poll(selector, cur_timeout)
                if ready:
                    return [key.fileobj for (key, _events) in ready]
                cur_timeout = deadline - _orig.orig_monotonic()
                if cur_timeout <= 0:
                    return []

    with WaitSel() as selector:
        for obj in object_list:
            selector.register(obj, selectors.EVENT_READ)
        if timeout is not None and timeout <= 0:
            ready = _raw_mp_wait_poll(selector, 0)
            return [key.fileobj for (key, _events) in ready]
        real_endtime = (
            _orig.orig_monotonic() + timeout
            if timeout is not None and math.isfinite(timeout)
            else None
        )
        sched.enter_external_wait()
        try:
            if sched._in_prefix:
                while (
                    sched._in_prefix
                    and sched.has_other_runnable_threads()
                    and sched.is_next_prefix_selector_yield()
                ):
                    sched.touch_external_wait()
                    if sched._abort_requested:
                        raise RewindAbortError()
                    sched.selector_yield(loc="", step_ns=0)
            elif sched.has_other_runnable_threads():
                sched.touch_external_wait()
                if sched._abort_requested:
                    raise RewindAbortError()
                sched.selector_yield(loc="", step_ns=0)
            while True:
                ready = _raw_mp_wait_poll(selector, 0)
                if ready:
                    return [key.fileobj for (key, _events) in ready]
                if real_endtime is not None:
                    rem = real_endtime - _orig.orig_monotonic()
                    if rem <= 0:
                        return []
                    slice_s = min(rem, 0.02)
                else:
                    slice_s = 0.02
                sched.touch_external_wait()
                if sched._abort_requested:
                    raise RewindAbortError()
                if (not sched._in_prefix and sched.has_other_runnable_threads()) or (
                    sched._in_prefix
                    and sched.has_other_runnable_threads()
                    and sched.is_next_prefix_selector_yield()
                ):
                    sched.selector_yield(loc="", step_ns=0)
                else:
                    ready = _raw_mp_wait_poll(selector, slice_s)
                    sched.touch_external_wait()
                    if ready:
                        return [key.fileobj for (key, _events) in ready]
        finally:
            sched.exit_external_wait()


def _patched_mp_Conn_poll(self: Any, timeout: float | None = 0.0) -> bool:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync() or (timeout is not None and timeout <= 0):
        return _orig.orig_mp_Conn_poll(self, timeout)
    if _orig.orig_mp_Conn_poll(self, 0.0):
        return True
    return bool(_patched_mp_conn_wait([self], timeout=timeout))


def _patched_mp_Conn_recv(self: Any) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_mp_Conn_recv(self)
    self._check_closed()
    self._check_readable()
    if not self._poll(0):
        _patched_mp_conn_wait([self], timeout=None)
    sched.enter_external_wait()
    try:
        return _orig.orig_mp_Conn_recv(self)
    finally:
        sched.exit_external_wait()


def _patched_mp_Conn_recv_bytes(self: Any, maxlength: int | None = None) -> bytes:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_mp_Conn_recv_bytes(self, maxlength)
    self._check_closed()
    self._check_readable()
    if maxlength is not None and maxlength < 0:
        raise ValueError("negative maxlength")
    if not self._poll(0):
        _patched_mp_conn_wait([self], timeout=None)
    sched.enter_external_wait()
    try:
        return _orig.orig_mp_Conn_recv_bytes(self, maxlength)
    finally:
        sched.exit_external_wait()


def _run_asyncio_handle(loop: Any, handle: Any) -> None:
    sched = get_active_scheduler()
    cb = getattr(handle, "_callback", None)
    cb_self = getattr(cb, "__self__", None)
    bypass = sched is None or sched._should_bypass_sync()
    if not bypass and sched is not None and sched.check_resource_leaks:
        if isinstance(cb_self, asyncio.Task):
            sched.on_asyncio_task_step_begin(cb_self, loc=_external_caller_loc(sched))
    hb_active = not bypass and sched is not None and (sched.detect_races or sched.detect_check_then_act)
    if hb_active and isinstance(cb_self, asyncio.Task) and getattr(cb, "__name__", "") == "__wakeup":
        args = getattr(handle, "_args", ())
        if args:
            assert sched is not None
            sched.on_asyncio_task_wakeup_from_future(cb_self, args[0])
    if not bypass and sched is not None:
        sched.record_asyncio_callback(loop, handle)
    try:
        if loop._debug:
            try:
                loop._current_handle = handle
                t0 = loop.time()
                handle._run()
                dt = loop.time() - t0
                if dt >= loop.slow_callback_duration:
                    asyncio.base_events.logger.warning(
                        "Executing %s took %.3f seconds",
                        asyncio.base_events._format_handle(handle),
                        dt,
                    )
            finally:
                loop._current_handle = None
        else:
            handle._run()
    finally:
        if hb_active and isinstance(cb_self, asyncio.Task) and cb_self.done():
            assert sched is not None
            sched.on_asyncio_task_completed(cb_self)


class _RewindAsyncioFuture(
    _orig.orig_asyncio_Future,  # type: ignore[misc]
    metaclass=_make_delegating_meta(_orig.orig_asyncio_Future),
):
    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            sched.register_asyncio_future(self)

    def set_result(self, result: Any) -> None:
        sched = get_active_scheduler()
        if (
            sched is not None
            and (sched.detect_races or sched.detect_check_then_act)
            and not sched._should_bypass_sync()
            and getattr(self, "_rewind_done_vc", None) is None
        ):
            sched.record_asyncio_future_done_vc(self)
        super().set_result(result)

    def set_exception(self, exception: Any) -> None:
        sched = get_active_scheduler()
        if (
            sched is not None
            and (sched.detect_races or sched.detect_check_then_act)
            and not sched._should_bypass_sync()
            and getattr(self, "_rewind_done_vc", None) is None
        ):
            sched.record_asyncio_future_done_vc(self)
        super().set_exception(exception)

    def result(self) -> Any:
        try:
            return super().result()
        finally:
            if self.done() and not self.cancelled():
                sched = get_active_scheduler()
                if (
                    sched is not None
                    and (sched.detect_races or sched.detect_check_then_act)
                    and not sched._should_bypass_sync()
                ):
                    sched.on_asyncio_future_observed(self)

    def exception(self) -> BaseException | None:
        try:
            return super().exception()
        finally:
            if self.done() and not self.cancelled():
                sched = get_active_scheduler()
                if (
                    sched is not None
                    and (sched.detect_races or sched.detect_check_then_act)
                    and not sched._should_bypass_sync()
                ):
                    sched.on_asyncio_future_observed(self)


def _assign_deterministic_asyncio_task_name(sched: Any, task: Any, *, force: bool = False) -> None:
    if sched is None or task is None or sched._should_bypass_sync():
        return
    task_num = sched.register_asyncio_task(task)
    if task_num <= 0:
        return
    get_name = getattr(task, "get_name", None)
    set_name = getattr(task, "set_name", None)
    if not callable(set_name):
        return
    if not force:
        cur_name = get_name() if callable(get_name) else None
        if not (
            isinstance(cur_name, str)
            and cur_name.startswith("Task-")
            and cur_name[5:].isdigit()
        ):
            return
    set_name(f"Task-{task_num}")


class _RewindAsyncioTask(
    _orig.orig_asyncio_Task,  # type: ignore[misc]
    metaclass=_make_delegating_meta(_orig.orig_asyncio_Task),
):
    def __init__(
        self,
        coro: Any,
        *,
        loop: Any = None,
        name: Any = None,
        **kwargs: Any,
    ) -> None:
        sched = get_active_scheduler()
        if (
            name is None
            and kwargs.get("eager_start")
            and sched is not None
            and not sched._should_bypass_sync()
        ):
            task_num = sched.register_asyncio_task(self)
            if task_num > 0:
                name = f"Task-{task_num}"
        super().__init__(coro, loop=loop, name=name, **kwargs)
        if name is None and sched is not None and not sched._should_bypass_sync():
            _assign_deterministic_asyncio_task_name(sched, self, force=True)

    def result(self) -> Any:
        try:
            return super().result()
        finally:
            if self.done() and not self.cancelled():
                sched = get_active_scheduler()
                if (
                    sched is not None
                    and (sched.detect_races or sched.detect_check_then_act)
                    and not sched._should_bypass_sync()
                ):
                    sched.on_asyncio_future_observed(self)

    def exception(self) -> BaseException | None:
        try:
            return super().exception()
        finally:
            if self.done() and not self.cancelled():
                sched = get_active_scheduler()
                if (
                    sched is not None
                    and (sched.detect_races or sched.detect_check_then_act)
                    and not sched._should_bypass_sync()
                ):
                    sched.on_asyncio_future_observed(self)


def _patched_asyncio_PyTask_init(
    self: Any,
    coro: Any,
    *,
    loop: Any = None,
    name: Any = None,
    **kwargs: Any,
) -> None:
    assert _orig.orig_asyncio_PyTask_init is not None
    sched = get_active_scheduler()
    if (
        name is None
        and kwargs.get("eager_start")
        and sched is not None
        and not sched._should_bypass_sync()
    ):
        task_num = sched.register_asyncio_task(self)
        if task_num > 0:
            name = f"Task-{task_num}"
    _orig.orig_asyncio_PyTask_init(self, coro, loop=loop, name=name, **kwargs)
    if name is None and sched is not None and not sched._should_bypass_sync():
        _assign_deterministic_asyncio_task_name(sched, self, force=True)


def _patched_BaseEventLoop_create_future(self: Any) -> Any:
    sched = get_active_scheduler()
    if (
        sched is not None
        and (sched.detect_races or sched.detect_check_then_act)
        and not sched._should_bypass_sync()
    ):
        return _RewindAsyncioFuture(loop=self)
    fut = _orig.orig_BaseEventLoop_create_future(self)
    if sched is not None and not sched._should_bypass_sync() and fut is not None:
        sched.register_asyncio_future(fut)
    return fut


def _patched_asyncio_GatheringFuture_init(self: Any, *args: Any, **kwargs: Any) -> None:
    assert _orig.orig_asyncio_GatheringFuture_init is not None
    _orig.orig_asyncio_GatheringFuture_init(self, *args, **kwargs)
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        sched.register_asyncio_future(self)


def _patched_asyncio_gather(*coros_or_futures: Any, **kwargs: Any) -> Any:
    fut = _orig.orig_asyncio_gather(*coros_or_futures, **kwargs)
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync() and fut is not None:
        sched.register_asyncio_future(fut)
    return fut


_TASK_FACTORY_LOCK = _orig.orig_Lock()
_TRACKED_TASK_FACTORY_LOOPS: dict[int, weakref.ref[Any]] = {}


def _cleanup_tracked_task_factory_loop(raw_id: int) -> None:
    with _TASK_FACTORY_LOCK:
        _TRACKED_TASK_FACTORY_LOOPS.pop(raw_id, None)


def _track_task_factory_loop(loop: Any) -> None:
    raw_id = id(loop)
    try:
        ref = weakref.ref(loop, lambda _r, _lid=raw_id: _cleanup_tracked_task_factory_loop(_lid))
    except TypeError:
        return
    with _TASK_FACTORY_LOCK:
        _TRACKED_TASK_FACTORY_LOOPS[raw_id] = ref


def _untrack_task_factory_loop(loop: Any) -> None:
    raw_id = id(loop)
    with _TASK_FACTORY_LOCK:
        _TRACKED_TASK_FACTORY_LOOPS.pop(raw_id, None)


def _translate_orig_asyncio_task_ctor(ctor: Any) -> Any:
    if ctor is _RewindAsyncioTask:
        return _orig.orig_asyncio_Task
    return ctor


def _reconstruct_orig_eager_factory(ctor: Any, fallback: Any = None) -> Any:
    orig_ctor = _translate_orig_asyncio_task_ctor(ctor)
    if (
        orig_ctor is not None
        and _orig.orig_asyncio_create_eager_task_factory is not None
    ):
        return _orig.orig_asyncio_create_eager_task_factory(orig_ctor)
    return fallback


_UNSET_TASK_KWARG: Any = object()


def _callable_accepts_kwarg(fn: Any, kw: str) -> bool:
    try:
        sig = inspect.signature(fn)
    except (TypeError, ValueError):
        return False
    for param in sig.parameters.values():
        if param.kind is inspect.Parameter.VAR_KEYWORD:
            return True
        if param.name == kw and param.kind in (
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
            inspect.Parameter.KEYWORD_ONLY,
        ):
            return True
    return False


def _patched_asyncio_eager_task_factory(
    loop: Any,
    coro: Any,
    *,
    name: Any = None,
    context: Any = None,
    eager_start: Any = True,
    **kwargs: Any,
) -> Any:
    sched = get_active_scheduler()
    if _PATCHED or (sched is not None and not sched._should_bypass_sync()):
        return _RewindAsyncioTask(
            coro,
            loop=loop,
            name=name,
            context=context,
            eager_start=eager_start,
            **kwargs,
        )
    if _orig.orig_asyncio_eager_task_factory is not None:
        if (
            not kwargs
            and eager_start is True
            and not _callable_accepts_kwarg(_orig.orig_asyncio_eager_task_factory, "eager_start")
        ):
            return _orig.orig_asyncio_eager_task_factory(
                loop, coro, name=name, context=context
            )
        if _callable_accepts_kwarg(_orig.orig_asyncio_eager_task_factory, "eager_start"):
            return _orig.orig_asyncio_eager_task_factory(
                loop,
                coro,
                name=name,
                context=context,
                eager_start=eager_start,
                **kwargs,
            )
    return _orig.orig_asyncio_Task(
        coro,
        loop=loop,
        name=name,
        context=context,
        eager_start=eager_start,
        **kwargs,
    )


def _patched_asyncio_create_eager_task_factory(custom_task_constructor: Any) -> Any:
    if (
        not _PATCHED
        and get_active_scheduler() is None
        and _orig.orig_asyncio_create_eager_task_factory is not None
    ):
        return _orig.orig_asyncio_create_eager_task_factory(
            _translate_orig_asyncio_task_ctor(custom_task_constructor)
        )

    def _eager_factory(
        loop: Any,
        coro: Any,
        *,
        name: Any = _UNSET_TASK_KWARG,
        context: Any = _UNSET_TASK_KWARG,
        eager_start: Any = True,
        **kwargs: Any,
    ) -> Any:
        eff_name = None if name is _UNSET_TASK_KWARG else name
        eff_context = None if context is _UNSET_TASK_KWARG else context
        sched = get_active_scheduler()
        bypass = sched is None or sched._should_bypass_sync()
        if not _PATCHED and bypass:
            orig_ctor = _translate_orig_asyncio_task_ctor(custom_task_constructor)
            call_kw = dict(kwargs)
            if name is not _UNSET_TASK_KWARG or sys.version_info < (3, 14):
                call_kw["name"] = eff_name
            if context is not _UNSET_TASK_KWARG or sys.version_info < (3, 14):
                call_kw["context"] = eff_context
            return orig_ctor(
                coro, loop=loop, eager_start=eager_start, **call_kw
            )
        use_rewind_cls = custom_task_constructor is _RewindAsyncioTask or (
            (_PATCHED or not bypass)
            and custom_task_constructor
            in (_orig.orig_asyncio_Task, _orig.orig_asyncio_tasks_Task)
        )
        if use_rewind_cls:
            return _RewindAsyncioTask(
                coro,
                loop=loop,
                name=eff_name,
                context=eff_context,
                eager_start=eager_start,
                **kwargs,
            )
        if (
            not bypass
            and sched is not None
            and eff_name is None
            and not (
                isinstance(custom_task_constructor, type)
                and _RewindAsyncioTask in getattr(custom_task_constructor, "__mro__", ())
            )
            and custom_task_constructor is not _orig.orig_asyncio_PyTask
        ):
            task_num, wait_seq = sched.reserve_eager_asyncio_task_num()
            reserved_name = f"Task-{task_num}"
            call_kw = dict(kwargs)
            if context is not _UNSET_TASK_KWARG or sys.version_info < (3, 14):
                call_kw["context"] = eff_context
            if name is not _UNSET_TASK_KWARG or _callable_accepts_kwarg(
                custom_task_constructor, "name"
            ):
                call_kw["name"] = reserved_name
            try:
                task = custom_task_constructor(
                    coro,
                    loop=loop,
                    eager_start=eager_start,
                    **call_kw,
                )
            except BaseException:
                sched.cancel_reserved_asyncio_task_num(task_num)
                raise
            sched.bind_reserved_asyncio_task_num(task, task_num, wait_seq)
            return task
        call_kw = dict(kwargs)
        if name is not _UNSET_TASK_KWARG or sys.version_info < (3, 14):
            call_kw["name"] = eff_name
        if context is not _UNSET_TASK_KWARG or sys.version_info < (3, 14):
            call_kw["context"] = eff_context
        return custom_task_constructor(
            coro, loop=loop, eager_start=eager_start, **call_kw
        )

    _eager_factory._rewind_eager_task_factory = True  # type: ignore[attr-defined]
    _eager_factory._rewind_custom_task_constructor = custom_task_constructor  # type: ignore[attr-defined]
    return _eager_factory


def _extract_prepatch_eager_ctor(factory: Any) -> tuple[bool, Any]:
    orig_eager = _orig.orig_asyncio_eager_task_factory
    orig_code = getattr(orig_eager, "__code__", None) if orig_eager is not None else None
    if orig_code is None or getattr(factory, "__code__", None) is not orig_code:
        return False, None
    closure = getattr(factory, "__closure__", None)
    if isinstance(closure, tuple) and len(closure) == 1:
        try:
            return True, closure[0].cell_contents
        except ValueError:
            return False, None
    return False, None


def _wrap_asyncio_task_factory(factory: Any) -> Any:
    if factory is None:
        return None
    if getattr(factory, "_rewind_wrapped_task_factory", False):
        return factory
    orig_eager_factories = tuple(
        f
        for f in (
            _orig.orig_asyncio_eager_task_factory,
            _orig.orig_asyncio_tasks_eager_task_factory,
        )
        if f is not None
    )
    if factory is _patched_asyncio_eager_task_factory or factory in orig_eager_factories:
        invoke_factory: Any = _patched_asyncio_eager_task_factory
        orig_factory = (
            factory
            if factory in orig_eager_factories
            else (_orig.orig_asyncio_eager_task_factory or factory)
        )
    else:
        is_pre_eager, ctor = _extract_prepatch_eager_ctor(factory)
        if is_pre_eager:
            invoke_factory = _patched_asyncio_create_eager_task_factory(ctor)
            orig_factory = (
                _reconstruct_orig_eager_factory(ctor, fallback=factory)
                if ctor is _RewindAsyncioTask
                else factory
            )
        elif getattr(factory, "_rewind_eager_task_factory", False):
            ctor = getattr(factory, "_rewind_custom_task_constructor", None)
            invoke_factory = factory
            orig_factory = _reconstruct_orig_eager_factory(ctor, fallback=factory)
        else:
            invoke_factory = factory
            orig_factory = factory

    def _rewind_task_factory(loop: Any, coro: Any, **kwargs: Any) -> Any:
        sched = get_active_scheduler()
        pushed = sched.push_pending_task_creator_vc() if (sched is not None and not sched._should_bypass_sync()) else False
        try:
            task = invoke_factory(loop, coro, **kwargs)
        finally:
            if pushed and sched is not None:
                sched.pop_pending_task_creator_vc(pushed)
        if sched is not None and not sched._should_bypass_sync() and task is not None:
            if hasattr(task, "done") and task.done():
                sched.on_asyncio_task_completed(task)
        return task

    _rewind_task_factory._rewind_wrapped_task_factory = True  # type: ignore[attr-defined]
    _rewind_task_factory._rewind_orig_factory = orig_factory  # type: ignore[attr-defined]
    return _rewind_task_factory


def _patched_BaseEventLoop_set_task_factory(self: Any, factory: Any) -> None:
    wrapped = _wrap_asyncio_task_factory(factory)
    _orig.orig_BaseEventLoop_set_task_factory(self, wrapped)
    if wrapped is None:
        _untrack_task_factory_loop(self)
    else:
        _track_task_factory_loop(self)


def _patched_BaseEventLoop_create_task(
    self: Any,
    coro: Any,
    **kwargs: Any,
) -> Any:
    forward_name_to_factory = sys.version_info >= (3, 14)
    name = kwargs.get("name", None)
    context = kwargs.get("context", None)
    if not forward_name_to_factory and context is None:
        kwargs.pop("context", None)
    sched = get_active_scheduler()
    task = None
    if (
        sched is not None
        and (sched.detect_races or sched.detect_check_then_act)
        and not sched._should_bypass_sync()
        and getattr(self, "_task_factory", None) is None
    ):
        check_closed = getattr(self, "_check_closed", None)
        if check_closed is not None:
            check_closed()
        try:
            task = _RewindAsyncioTask(coro, loop=self, **kwargs)
        except TypeError:
            task = None
    if task is None:
        task_factory = getattr(self, "_task_factory", None)
        if task_factory is not None:
            check_closed = getattr(self, "_check_closed", None)
            if check_closed is not None:
                check_closed()
            if sched is not None and not sched._should_bypass_sync():
                invoke_tf = (
                    task_factory
                    if getattr(task_factory, "_rewind_wrapped_task_factory", False)
                    else _wrap_asyncio_task_factory(task_factory)
                )
            else:
                invoke_tf = task_factory
            factory_kwargs = dict(kwargs)
            if not forward_name_to_factory:
                factory_kwargs.pop("name", None)
            task = invoke_tf(self, coro, **factory_kwargs)
            # CPython < 3.14 BaseEventLoop.create_task does not pass name to task_factory
            # and calls task.set_name(None) unconditionally, turning default 'Task-<n>' into 'None'.
            if not forward_name_to_factory and name is not None:
                set_name = getattr(task, "set_name", None)
                if callable(set_name):
                    set_name(name)
        else:
            task = _orig.orig_BaseEventLoop_create_task(self, coro, **kwargs)
    if sched is not None and not sched._should_bypass_sync():
        if name is None:
            _assign_deterministic_asyncio_task_name(
                sched,
                task,
                force=(getattr(self, "_task_factory", None) is None),
            )
        already_done = bool(hasattr(task, "done") and task.done())
        if not already_done:
            # O(1) per-loop bump; each loop turn re-counts its own tasks (completions) via set_active_asyncio_tasks.
            sched.set_asyncio_loop_task_count(self, 1, delta=True)
        sched.on_asyncio_task_created(
            task,
            explicit_context=context,
            loc=_external_caller_loc(sched),
        )
        if already_done:
            sched.on_asyncio_task_completed(task)
            sched.on_asyncio_future_observed(task)
    return task


def _asyncio_waiter_label(sched: Any, fut: Any) -> str:
    """Stable label of the task blocked on ``fut`` (owner of its wakeup callback), else of ``fut`` itself."""
    try:
        callbacks = fut._callbacks or ()
    except Exception:
        callbacks = ()
    for entry in callbacks:
        owner = getattr(entry[0] if isinstance(entry, tuple) else entry, "__self__", None)
        if isinstance(owner, asyncio.Task):
            return sched.get_asyncio_task_label(owner)
    return sched.get_asyncio_sync_label(fut, "awaiter")


def _first_pending_waiters(waiters: Any, n: int) -> list[Any]:
    out: list[Any] = []
    for w in waiters or ():
        if len(out) >= n:
            break
        if not w.done():
            out.append(w)
    return out


def _asyncio_stdlib_wake(
    sched: Any, prim: Any, candidates: list[Any], wake: Callable[[], Any], *, op: str, prefix: str, always: bool = False
) -> Any:
    """Run the saved stdlib wake-up (CPython's FIFO order) and trace exactly the waiters it resolved.

    ``candidates`` are the waiters the stdlib may resolve, in deque order; labels are taken before the
    wake-up because resolving a future hands its callbacks to the loop.
    """
    labels = [_asyncio_waiter_label(sched, w) for w in candidates]
    result = wake()
    woken = [label for w, label in zip(candidates, labels) if w.done()]
    if woken or always:
        sched.emit_asyncio_sync_event(
            op=op, res_obj=prim, prefix=prefix, loc=_external_caller_loc(sched), detail=f"woke={','.join(woken)}"
        )
    return result


def _make_patched_asyncio_sync_init(orig_init: Any, prefix: str) -> Any:
    @functools.wraps(orig_init)
    def _patched_init(self: Any, *args: Any, **kwargs: Any) -> None:
        orig_init(self, *args, **kwargs)
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            sched.get_asyncio_sync_label(self, prefix)

    return _patched_init


_patched_asyncio_Lock_init = _make_patched_asyncio_sync_init(_orig.orig_asyncio_Lock_init, "alock")
_patched_asyncio_Event_init = _make_patched_asyncio_sync_init(_orig.orig_asyncio_Event_init, "aevent")
_patched_asyncio_Condition_init = _make_patched_asyncio_sync_init(_orig.orig_asyncio_Condition_init, "acond")
_patched_asyncio_Semaphore_init = _make_patched_asyncio_sync_init(_orig.orig_asyncio_Semaphore_init, "asem")
_patched_asyncio_BoundedSemaphore_init = (
    _make_patched_asyncio_sync_init(_orig.orig_asyncio_BoundedSemaphore_init, "asem")
    if _orig.orig_asyncio_BoundedSemaphore_init is not None
    else None
)
_patched_asyncio_Barrier_init = (
    _make_patched_asyncio_sync_init(_orig.orig_asyncio_Barrier_init, "abarrier")
    if _orig.orig_asyncio_Barrier_init is not None
    else None
)
_patched_asyncio_Queue_init = _make_patched_asyncio_sync_init(_orig.orig_asyncio_Queue_init, "aqueue")
_patched_asyncio_LifoQueue_init = (
    _make_patched_asyncio_sync_init(_orig.orig_asyncio_LifoQueue_init, "aqueue")
    if _orig.orig_asyncio_LifoQueue_init is not None
    else None
)
_patched_asyncio_PriorityQueue_init = (
    _make_patched_asyncio_sync_init(_orig.orig_asyncio_PriorityQueue_init, "aqueue")
    if _orig.orig_asyncio_PriorityQueue_init is not None
    else None
)


@functools.wraps(_orig.orig_asyncio_Lock_acquire)
async def _patched_asyncio_Lock_acquire(self: Any) -> bool:
    res = await _orig.orig_asyncio_Lock_acquire(self)
    if res:
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            sched.on_asyncio_lock_acquire(self, prefix="alock", track_lockset=True)
    return res


@functools.wraps(_orig.orig_asyncio_Lock_release)
def _patched_asyncio_Lock_release(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync() and getattr(self, "_locked", False):
        sched.on_asyncio_lock_release(self, prefix="alock", track_lockset=True)
    _orig.orig_asyncio_Lock_release(self)


def _patched_asyncio_Lock_wake_up_first(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_asyncio_Lock_wake_up_first(self)
        return
    if not getattr(sched, "asyncio_order_chaos", False):
        # asyncio.Lock is fair: the stdlib wakes only the head waiter (nothing if the head is already done).
        head = next(iter(self._waiters), None) if self._waiters else None
        candidates = [head] if head is not None and not head.done() else []
        _asyncio_stdlib_wake(
            sched, self, candidates, lambda: _orig.orig_asyncio_Lock_wake_up_first(self),
            op="asyncio.lock_wakeup", prefix="alock",
        )
        return
    if not self._waiters:
        return
    if any(w.done() and not w.cancelled() for w in self._waiters):
        return
    pending = [w for w in self._waiters if not w.done()]
    if not pending:
        return
    idx = sched.pick_asyncio_waiter_index(
        len(pending),
        op="asyncio.lock_wakeup",
        res_obj=self,
        prefix="alock",
        loc=_external_caller_loc(sched),
    )
    fut = pending[idx]
    if not fut.done():
        fut.set_result(True)


@functools.wraps(_orig.orig_asyncio_Event_set)
def _patched_asyncio_Event_set(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_asyncio_Event_set(self)
        return
    sched.on_asyncio_sync_release(self, prefix="aevent")
    if not getattr(sched, "asyncio_order_chaos", False):
        if not self._value:
            _asyncio_stdlib_wake(
                sched, self, _first_pending_waiters(self._waiters, len(self._waiters)),
                lambda: _orig.orig_asyncio_Event_set(self), op="asyncio.event_set", prefix="aevent", always=True,
            )
        return
    if not self._value:
        self._value = True
        pending = [fut for fut in self._waiters if not fut.done()]
        if pending:
            ordered = sched.permute_asyncio_waiters(
                pending,
                op="asyncio.event_set",
                res_obj=self,
                prefix="aevent",
                loc=_external_caller_loc(sched),
                labels=[_asyncio_waiter_label(sched, fut) for fut in pending],
            )
            for fut in ordered:
                if not fut.done():
                    fut.set_result(True)
        else:
            sched.emit_asyncio_sync_event(
                op="asyncio.event_set",
                res_obj=self,
                prefix="aevent",
                loc=_external_caller_loc(sched),
            )


@functools.wraps(_orig.orig_asyncio_Event_wait)
async def _patched_asyncio_Event_wait(self: Any) -> bool:
    res = await _orig.orig_asyncio_Event_wait(self)
    if res:
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            sched.on_asyncio_sync_acquire(self, prefix="aevent")
    return res


@functools.wraps(_orig.orig_asyncio_Event_clear)
def _patched_asyncio_Event_clear(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        sched.on_asyncio_sync_clear(self, prefix="aevent")
    _orig.orig_asyncio_Event_clear(self)


@functools.wraps(_orig.orig_asyncio_Event_is_set)
def _patched_asyncio_Event_is_set(self: Any) -> bool:
    flag = _orig.orig_asyncio_Event_is_set(self)
    if flag:
        sched = get_active_scheduler()
        if (
            sched is not None
            and (sched.detect_races or sched.detect_check_then_act)
            and not sched._should_bypass_sync()
        ):
            sched.on_asyncio_sync_acquire(self, prefix="aevent")
    return flag


@functools.wraps(_orig.orig_asyncio_Condition_notify)
def _patched_asyncio_Condition_notify(self: Any, n: int) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_asyncio_Condition_notify(self, n)
        return
    if not getattr(sched, "asyncio_order_chaos", False):
        candidates = _first_pending_waiters(self._waiters, n)
        if candidates:
            sched.on_asyncio_cond_notify(self, candidates)
        _asyncio_stdlib_wake(
            sched, self, candidates,
            lambda: _orig.orig_asyncio_Condition_notify(self, n), op="asyncio.cond_notify", prefix="acond",
        )
        return
    if n <= 0:
        return
    pending = [fut for fut in self._waiters if not fut.done()]
    if not pending:
        return
    ordered = sched.permute_asyncio_waiters(
        pending,
        op="asyncio.cond_notify",
        res_obj=self,
        prefix="acond",
        loc=_external_caller_loc(sched),
        labels=[_asyncio_waiter_label(sched, fut) for fut in pending],
    )
    woken_futs: list[Any] = []
    for fut in ordered:
        if len(woken_futs) >= n:
            break
        if not fut.done():
            woken_futs.append(fut)
    if woken_futs:
        sched.on_asyncio_cond_notify(self, woken_futs)
        for fut in woken_futs:
            if not fut.done():
                fut.set_result(False)


@functools.wraps(_orig.orig_asyncio_Condition_notify)
def _patched_asyncio_Condition_notify_public(self: Any, n: int = 1) -> None:
    """3.10-3.12 entry point: there public ``notify`` does the waking itself (no ``_notify``)."""
    if not self.locked():
        raise RuntimeError("cannot notify on un-acquired lock")
    _patched_asyncio_Condition_notify(self, n)


@functools.wraps(_orig.orig_asyncio_Condition_wait)
async def _patched_asyncio_Condition_wait(self: Any) -> bool:
    sched = get_active_scheduler()
    if sched is not None and sched.spurious_wakeups and not sched._should_bypass_sync():
        if not self.locked():
            raise RuntimeError("cannot wait on un-acquired lock")
        if sched.should_spurious_wakeup_asyncio(self, loc=_external_caller_loc(sched)):
            self.release()
            try:
                await asyncio.sleep(0)
            finally:
                err = None
                while True:
                    try:
                        await self.acquire()
                        break
                    except asyncio.CancelledError as e:
                        err = e
                if err is not None:
                    try:
                        raise err
                    finally:
                        err = None
            return True
    res = await _orig.orig_asyncio_Condition_wait(self)
    if res:
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            sched.on_asyncio_cond_wait_done(self)
    return res


@functools.wraps(_orig.orig_asyncio_Semaphore_acquire)
async def _patched_asyncio_Semaphore_acquire(self: Any) -> bool:
    res = await _orig.orig_asyncio_Semaphore_acquire(self)
    if res:
        sched = get_active_scheduler()
        if sched is not None and not sched._should_bypass_sync():
            sched.on_asyncio_sync_acquire(self, prefix="asem")
    return res


@functools.wraps(_orig.orig_asyncio_Semaphore_release)
def _patched_asyncio_Semaphore_release(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        sched.on_asyncio_sync_release(self, prefix="asem")
    _orig.orig_asyncio_Semaphore_release(self)


def _patched_asyncio_Semaphore_wake_up_next(self: Any) -> bool:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_asyncio_Semaphore_wake_up_next(self)
    if not getattr(sched, "asyncio_order_chaos", False):
        return _asyncio_stdlib_wake(  # type: ignore[no-any-return]
            sched, self, _first_pending_waiters(self._waiters, 1),
            lambda: _orig.orig_asyncio_Semaphore_wake_up_next(self), op="asyncio.sem_wakeup", prefix="asem",
        )
    if not self._waiters:
        return False
    pending = [fut for fut in self._waiters if not fut.done()]
    if not pending:
        return False
    idx = sched.pick_asyncio_waiter_index(
        len(pending),
        op="asyncio.sem_wakeup",
        res_obj=self,
        prefix="asem",
        loc=_external_caller_loc(sched),
    )
    fut = pending[idx]
    if not fut.done():
        self._value -= 1
        fut.set_result(True)
        return True
    return False


async def _patched_asyncio_Barrier_release(self: Any) -> Any:
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        sched.emit_asyncio_sync_event(
            op="asyncio.barrier_release",
            res_obj=self,
            prefix="abarrier",
            loc=_external_caller_loc(sched),
        )
    assert _orig.orig_asyncio_Barrier_release is not None
    return await _orig.orig_asyncio_Barrier_release(self)  # type: ignore[misc]


def _patched_asyncio_Queue_wakeup_next(self: Any, waiters: Any) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_asyncio_Queue_wakeup_next(self, waiters)
        return
    if not getattr(sched, "asyncio_order_chaos", False):
        _asyncio_stdlib_wake(
            sched, self, _first_pending_waiters(waiters, 1),
            lambda: _orig.orig_asyncio_Queue_wakeup_next(self, waiters), op="asyncio.queue_wakeup", prefix="aqueue",
        )
        return
    pending: list[Any] = []
    while waiters:
        w = waiters.popleft()
        if not w.done():
            pending.append(w)
    if not pending:
        return
    idx = sched.pick_asyncio_waiter_index(
        len(pending),
        op="asyncio.queue_wakeup",
        res_obj=self,
        prefix="aqueue",
        loc=_external_caller_loc(sched),
    )
    chosen = pending.pop(idx)
    waiters.extend(pending)
    if not chosen.done():
        chosen.set_result(None)


def _untrack_prio_hb_queue_ref(qid: int, expected_ref: weakref.ref[Any]) -> None:
    with _PRIO_HB_LOCK:
        if _TRACKED_PRIO_HB_QUEUES.get(qid) is expected_ref:
            _TRACKED_PRIO_HB_QUEUES.pop(qid, None)


def _track_prio_hb_queue(q: Any) -> None:
    qid = id(q)
    try:
        ref = weakref.ref(q)
        _orig.orig_weakref_finalize(q, _untrack_prio_hb_queue_ref, qid, ref)
    except TypeError:
        return
    with _PRIO_HB_LOCK:
        _TRACKED_PRIO_HB_QUEUES[qid] = ref


@functools.wraps(_orig.orig_asyncio_Queue_put_nowait)
def _patched_asyncio_Queue_put_nowait(self: Any, item: Any) -> None:
    sched = get_active_scheduler()
    if (
        sched is None
        or not (sched.detect_races or sched.detect_check_then_act)
        or sched._should_bypass_sync()
    ):
        _orig.orig_asyncio_Queue_put_nowait(self, item)
        return
    if self.full():
        _orig.orig_asyncio_Queue_put_nowait(self, item)
        return
    snap = sched.hb_snapshot_put()
    if isinstance(self, asyncio.PriorityQueue):
        _orig.orig_asyncio_Queue_put_nowait(self, item)
        if snap is not None:
            prio_hb = self.__dict__.get("_rewind_prio_hb")
            if prio_hb is None:
                prio_hb = {}
                self.__dict__["_rewind_prio_hb"] = prio_hb
                _track_prio_hb_queue(self)
            prio_hb.setdefault(id(item), collections.deque()).append(snap)
        return
    _orig.orig_asyncio_Queue_put_nowait(self, item)
    hb_vcs = self.__dict__.get("_rewind_hb_vcs")
    if snap is not None or hb_vcs:
        if hb_vcs is None:
            hb_vcs = collections.deque([None] * max(0, self.qsize() - 1))
            self.__dict__["_rewind_hb_vcs"] = hb_vcs
        else:
            missing = (self.qsize() - 1) - len(hb_vcs)
            if missing > 0:
                hb_vcs.extend([None] * missing)
        hb_vcs.append(snap)


@functools.wraps(_orig.orig_asyncio_Queue_get_nowait)
def _patched_asyncio_Queue_get_nowait(self: Any) -> Any:
    raw = _orig.orig_asyncio_Queue_get_nowait(self)
    if isinstance(raw, _PriorityHBEnvelope):
        item, snap = raw.item, raw.hb_vc
    elif isinstance(self, asyncio.PriorityQueue):
        item = raw
        prio_hb = self.__dict__.get("_rewind_prio_hb")
        if prio_hb:
            dq = prio_hb.get(id(item))
            if dq:
                snap = dq.popleft()
                if not dq:
                    prio_hb.pop(id(item), None)
            else:
                snap = None
            if self.empty():
                prio_hb.clear()
        else:
            snap = None
    else:
        item = raw
        hb_vcs = self.__dict__.get("_rewind_hb_vcs")
        if hb_vcs:
            snap = hb_vcs.pop() if isinstance(self, asyncio.LifoQueue) else hb_vcs.popleft()
        else:
            snap = None
    if snap is not None:
        sched = get_active_scheduler()
        if (
            sched is not None
            and (sched.detect_races or sched.detect_check_then_act)
            and not sched._should_bypass_sync()
        ):
            sched.hb_merge_get(snap)
    return item


def _patched_asyncio_TaskGroup_create_task(
    self: Any,
    coro: Any,
    *,
    name: Any = None,
    context: Any = None,
    **kwargs: Any,
) -> Any:
    assert _orig.orig_asyncio_TaskGroup_create_task is not None
    if context is not None:
        kwargs["context"] = context
    task = _orig.orig_asyncio_TaskGroup_create_task(self, coro, name=name, **kwargs)  # type: ignore[misc]
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        sched.get_asyncio_task_label(task)
    return task


def _patched_asyncio_TaskGroup_abort(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        assert _orig.orig_asyncio_TaskGroup_abort is not None
        _orig.orig_asyncio_TaskGroup_abort(self)  # type: ignore[misc]
        return
    self._aborting = True
    pending = [t for t in self._tasks if not t.done()]
    if not pending:
        return
    pending.sort(key=sched.get_asyncio_task_sort_key)
    labels = [sched.get_asyncio_task_label(t) for t in pending]
    ordered = sched.permute_asyncio_waiters(
        pending,
        op="asyncio.tg_abort",
        res_obj=self,
        prefix="atg",
        loc=_external_caller_loc(sched),
        labels=labels,
    )
    for t in ordered:
        if not t.done():
            t.cancel()


def _is_task_suspended_at_await(task: Any) -> bool:
    get_coro = getattr(task, "get_coro", None)
    coro = get_coro() if callable(get_coro) else getattr(task, "_coro", None)
    if coro is None:
        return False
    if hasattr(coro, "cr_suspended"):
        return bool(coro.cr_suspended)
    cr_frame = getattr(coro, "cr_frame", None)
    return cr_frame is not None and cr_frame.f_lasti > 0


def _patched_BaseEventLoop_run_until_complete(self: Any, future: Any) -> Any:
    _register_loop_self_pipe_sockets(self)
    sched = get_active_scheduler()
    set_main_task = False
    prev_main_task = getattr(self, "_rewind_main_task", None)
    if sched is not None and not sched._should_bypass_sync():
        sched.register_asyncio_loop(self)
        if prev_main_task is None or (hasattr(prev_main_task, "done") and prev_main_task.done()):
            if asyncio.isfuture(future):
                self._rewind_main_task = future
            else:
                future = asyncio.ensure_future(future, loop=self)
                self._rewind_main_task = future
            set_main_task = True
    try:
        return _orig.orig_BaseEventLoop_run_until_complete(self, future)
    finally:
        if sched is not None and not sched._should_bypass_sync():
            sched.set_asyncio_loop_task_count(self, 0)
        if set_main_task:
            self._rewind_main_task = prev_main_task


def _patched_asyncio_cancel_all_tasks(loop: Any) -> Any:
    sched = get_active_scheduler()
    if sched is not None and sched.cancel_chaos and not sched._should_bypass_sync():
        sched.check_orphan_asyncio_tasks(loop, loc=_external_caller_loc(sched))
    assert _orig.orig_asyncio_cancel_all_tasks is not None
    return _orig.orig_asyncio_cancel_all_tasks(loop)


_PATCHED_ALL_TASKS_REFS: list[tuple[Any, Any]] = []
_PATCHED_MODULE_REFS: list[tuple[dict[str, Any], str, Any, Any]] = []
_PREEXISTING_PATCHED_MODULE_REFS: dict[int, tuple[dict[str, Any], dict[str, Any]]] = {}
_ACTIVE_STDLIB_REVERSE_BY_ID: dict[int, tuple[Any, Any]] = {}
_STDLIB_REBIND_BY_ID: dict[int, tuple[Any, Any]] | None = None
_REBIND_SKIP_TOP_PACKAGES = frozenset(
    {
        "rewindpy",
        "pytest",
        "_pytest",
        "pluggy",
        "time",
        "threading",
        "queue",
        "asyncio",
        "random",
        "secrets",
        "uuid",
        "os",
        "builtins",
        "io",
        "socket",
        "select",
        "selectors",
        "subprocess",
        "concurrent",
        "glob",
        "pathlib",
        "datetime",
        "weakref",
        "ssl",
        "sqlite3",
        "multiprocessing",
        "freezegun",
        "pytest_freezer",
    }
)


def _iter_stdlib_alias_pairs() -> list[tuple[Any, Any]]:
    """Shared registry of (original, replacement) pairs for all installed stdlib replacements."""
    use_plain_dt = _should_use_plain_datetime()
    dt_cls = _RewindDatetimePlain if use_plain_dt else _RewindDatetime
    date_cls = _RewindDatePlain if use_plain_dt else _RewindDate
    pairs: list[tuple[Any, Any]] = [
        # time & datetime
        (_orig.orig_sleep, _rewind_sleep),
        (_orig.orig_monotonic, _rewind_monotonic),
        (_orig.orig_monotonic_ns, _rewind_monotonic_ns),
        (_orig.orig_perf_counter, _rewind_perf_counter),
        (_orig.orig_perf_counter_ns, _rewind_perf_counter_ns),
        (_orig.orig_time, _rewind_time),
        (_orig.orig_time_ns, _rewind_time_ns),
        (_orig.orig_localtime, _rewind_localtime),
        (_orig.orig_gmtime, _rewind_gmtime),
        (_orig.orig_ctime, _rewind_ctime),
        (_orig.orig_asctime, _rewind_asctime),
        (_orig.orig_strftime, _rewind_strftime),
        (_orig.orig_queue_time, _rewind_monotonic),
        (_orig.orig_datetime, dt_cls),
        (_orig.orig_date, date_cls),
        # threading & _thread
        (_orig.orig_Thread, RewindThread),
        (_orig.orig_Timer, RewindTimer),
        (_orig.orig_stdlib_Lock, RewindLock),
        (_orig.orig_Lock, _patched_allocate_lock),
        (_orig.orig_start_new_thread, _patched_start_new_thread),
        (_orig.orig_RLock, RewindRLock),
        (_orig.orig_Condition, RewindCondition),
        (_orig.orig_Semaphore, RewindSemaphore),
        (_orig.orig_BoundedSemaphore, RewindBoundedSemaphore),
        (_orig.orig_stdlib_Event, RewindEvent),
        (_orig.orig_Barrier, RewindBarrier),
        # queue & _queue
        (_orig.orig_Queue, RewindQueue),
        (_orig.orig_LifoQueue, RewindLifoQueue),
        (_orig.orig_PriorityQueue, RewindPriorityQueue),
        (_orig.orig_SimpleQueue, RewindSimpleQueue),
        # concurrent.futures
        (_orig.orig_ThreadPoolExecutor, RewindThreadPoolExecutor),
        (_orig.orig_cf_ThreadPoolExecutor, RewindThreadPoolExecutor),
        (_orig.orig_ProcessPoolExecutor, RewindProcessPoolExecutor),
        (_orig.orig_cf_ProcessPoolExecutor, RewindProcessPoolExecutor),
        (_orig.orig_ExecutorManagerThread, _ProcessManager),
        (_orig.orig_create_and_install_waiters, _patched_create_and_install_waiters),
        (_orig.orig_cf_wait, _patched_cf_wait),
        (_orig.orig_cf_base_wait, _patched_cf_wait),
        (_orig.orig_cf_as_completed, _patched_cf_as_completed),
        (_orig.orig_cf_base_as_completed, _patched_cf_as_completed),
        # asyncio
        (_orig.orig_asyncio_sleep, _patched_asyncio_sleep),
        (_orig.orig_asyncio_tasks_sleep, _patched_asyncio_sleep),
        (_orig.orig_asyncio_wait_for, _patched_asyncio_wait_for),
        (_orig.orig_asyncio_tasks_wait_for, _patched_asyncio_wait_for),
        (_orig.orig_asyncio_wait, _patched_asyncio_wait),
        (_orig.orig_asyncio_tasks_wait, _patched_asyncio_wait),
        (_orig.orig_asyncio_as_completed, _patched_asyncio_as_completed),
        (_orig.orig_asyncio_tasks_as_completed, _patched_asyncio_as_completed),
        (_orig.orig_asyncio_shield, _patched_asyncio_shield),
        (_orig.orig_asyncio_tasks_shield, _patched_asyncio_shield),
        (_orig.orig_asyncio_all_tasks, _patched_asyncio_all_tasks),
        (_orig.orig_asyncio_tasks_all_tasks, _patched_asyncio_all_tasks),
        (_orig.orig_asyncio_gather, _patched_asyncio_gather),
        (_orig.orig_asyncio_tasks_gather, _patched_asyncio_gather),
        (_orig.orig_asyncio_Future, _RewindAsyncioFuture),
        (_orig.orig_asyncio_futures_Future, _RewindAsyncioFuture),
        (_orig.orig_asyncio_Task, _RewindAsyncioTask),
        (_orig.orig_asyncio_tasks_Task, _RewindAsyncioTask),
        # entropy / randomness / random
        (_orig.orig_os_urandom, _rewind_os_urandom),
        (_orig.orig_random_inst, _rewind_random_inst),
        (_orig.orig_uuid1, _rewind_uuid1),
        (_orig.orig_uuid4, _rewind_uuid4),
        (_orig.orig_secrets_token_bytes, _rewind_secrets_token_bytes),
        (_orig.orig_secrets_token_hex, _rewind_secrets_token_hex),
        (_orig.orig_secrets_token_urlsafe, _rewind_secrets_token_urlsafe),
        (_orig.orig_secrets_randbelow, _rewind_secrets_randbelow),
        (_orig.orig_secrets_choice, _rewind_secrets_choice),
        # socket / subprocess / select / multiprocessing
        (_ORIG_SOCKET_GETADDRINFO, _patched_getaddrinfo),
        (_orig.orig_create_connection, _patched_create_connection),
        (_orig.orig_Popen, _RewindPopen),
        (_orig.orig_select_select, _patched_select_select),
        (_orig.orig_mp_conn_wait, _patched_mp_conn_wait),
        # filesystem / io / os / glob
        (_orig.orig_listdir, _patched_listdir),
        (_orig.orig_scandir, _patched_scandir),
        (_orig.orig_glob_glob, _patched_glob_glob),
        (_orig.orig_glob_iglob, _patched_glob_iglob),
        (_orig.orig_os_stat, _patched_os_stat),
        (_orig.orig_os_path_getmtime, _patched_os_path_getmtime),
        (_orig.orig_builtins_open, _patched_builtins_open),
        (_orig.orig_io_open, _patched_io_open),
        (_orig.orig_os_open, _patched_os_open),
        (_orig.orig_os_close, _patched_os_close),
        (_orig.orig_os_read, _patched_os_read),
        (_ORIG_OS_WRITE, _patched_os_write),
        (_orig.orig_os_remove, _patched_os_remove),
        (_orig.orig_os_unlink, _patched_os_unlink),
        (_orig.orig_os_rmdir, _patched_os_rmdir),
        (_orig.orig_os_mkdir, _patched_os_mkdir),
        (_orig.orig_os_makedirs, _patched_os_makedirs),
        (_orig.orig_os_rename, _patched_os_rename),
        (_orig.orig_os_replace, _patched_os_replace),
        (_orig.orig_os_getenv, _patched_os_getenv),
        (_orig.orig_cpu_count, _rewind_cpu_count),
        # builtins & weakref
        (_orig.orig_builtins_import, _patched_builtins_import),
        (_orig.orig_builtins_set, _RewindSet),
        (_orig.orig_builtins_frozenset, _RewindFrozenSet),
        (_orig.orig_builtins_iter, _patched_builtins_iter),
        (_orig.orig_builtins_enumerate, _RewindEnumerate),
        (_orig.orig_weakref_finalize, _patched_weakref_finalize),
    ]
    optional_pairs: list[tuple[Any, Any]] = [
        (_orig.orig_raw_RLock, _patched_raw_RLock),
        (_orig.orig_c_SimpleQueue, RewindSimpleQueue),
        (_orig.orig_sqlite3_connect, _patched_sqlite3_connect),
        (_orig.orig_cf_yield_finished_futures, _patched_yield_finished_futures),
        (_orig.orig_clock_gettime, _rewind_clock_gettime),
        (_orig.orig_clock_gettime_ns, _rewind_clock_gettime_ns),
        (_orig.orig_asyncio_timeout, _patched_asyncio_timeout),
        (_orig.orig_asyncio_timeout_at, _patched_asyncio_timeout_at),
        (_orig.orig_asyncio_cancel_all_tasks, _patched_asyncio_cancel_all_tasks),
        (_orig.orig_asyncio_eager_task_factory, _patched_asyncio_eager_task_factory),
        (_orig.orig_asyncio_tasks_eager_task_factory, _patched_asyncio_eager_task_factory),
        (_orig.orig_asyncio_create_eager_task_factory, _patched_asyncio_create_eager_task_factory),
        (
            _orig.orig_asyncio_tasks_create_eager_task_factory,
            _patched_asyncio_create_eager_task_factory,
        ),
        (_ORIG_UUID7, _rewind_uuid7),
        (_ORIG_SECRETS_RANDBITS, _rewind_secrets_randbits),
        (_ORIG_RANDOM_URANDOM, _rewind_os_urandom),
        (_orig.orig_mp_spawnv_passfds, _patched_mp_spawnv_passfds),
        (_orig.orig_process_cpu_count, _rewind_process_cpu_count),
        (_orig.orig_socket_socketpair, _patched_socket_socketpair),
    ]
    for orig_obj, patched_obj in optional_pairs:
        if orig_obj is not None and patched_obj is not None:
            pairs.append((orig_obj, patched_obj))
    for name, orig_rfn in _orig.orig_random_funcs.items():
        patched_rfn = _REWIND_RANDOM_FUNCS.get(name)
        if patched_rfn is not None:
            pairs.append((orig_rfn, patched_rfn))
    return pairs


def _build_stdlib_rebind_map() -> dict[int, tuple[Any, Any]]:
    by_id: dict[int, tuple[Any, Any]] = {}
    for orig_obj, patched_obj in _iter_stdlib_alias_pairs():
        if orig_obj is not None and patched_obj is not None and id(orig_obj) not in by_id:
            by_id[id(orig_obj)] = (orig_obj, patched_obj)
    return by_id


def _active_stdlib_rebind_map() -> dict[int, tuple[Any, Any]]:
    global _STDLIB_REBIND_BY_ID
    rebind_by_id = _STDLIB_REBIND_BY_ID
    if rebind_by_id is None:
        rebind_by_id = _build_stdlib_rebind_map()
        _STDLIB_REBIND_BY_ID = rebind_by_id
    active = dict(rebind_by_id)
    if _PATCHED_DATETIME:
        active[id(_orig.orig_datetime)] = (_orig.orig_datetime, datetime.datetime)
    else:
        active.pop(id(_orig.orig_datetime), None)
    if _PATCHED_DATE:
        active[id(_orig.orig_date)] = (_orig.orig_date, datetime.date)
    else:
        active.pop(id(_orig.orig_date), None)
    return active


def _active_stdlib_reverse_map(
    rebind_by_id: dict[int, tuple[Any, Any]] | None = None,
) -> dict[int, tuple[Any, Any]]:
    active_map = _active_stdlib_rebind_map() if rebind_by_id is None else rebind_by_id
    reverse_by_id: dict[int, tuple[Any, Any]] = {}
    for orig_obj, patched_obj in active_map.values():
        if orig_obj is not None and patched_obj is not None:
            reverse_by_id.setdefault(id(patched_obj), (patched_obj, orig_obj))
    for orig_obj, patched_obj in _iter_stdlib_alias_pairs():
        if orig_obj is None or patched_obj is None:
            continue
        if rebind_by_id is not None:
            if orig_obj is _orig.orig_datetime and not _PATCHED_DATETIME:
                continue
            if orig_obj is _orig.orig_date and not _PATCHED_DATE:
                continue
        reverse_by_id.setdefault(id(patched_obj), (patched_obj, orig_obj))
    return reverse_by_id


def _iter_rebindable_module_dicts() -> Iterator[dict[str, Any]]:
    stdlib_names = getattr(sys, "stdlib_module_names", frozenset())
    for mod_name, mod in list(sys.modules.items()):
        if mod is None:
            continue
        top_pkg = mod_name.split(".", 1)[0]
        if top_pkg in _REBIND_SKIP_TOP_PACKAGES:
            continue
        if mod_name != "__main__" and top_pkg in stdlib_names:
            continue
        if mod_name == "__main__":
            mod_file = getattr(mod, "__file__", None) or ""
            if "rewindpy" in mod_file or "_pytest" in mod_file:
                continue
        mod_dict = getattr(mod, "__dict__", None)
        if isinstance(mod_dict, dict):
            yield mod_dict


def _rebind_imported_stdlib_refs() -> None:
    """Rebind already-imported module-level stdlib references to active Rewind wrappers."""
    _PATCHED_MODULE_REFS.clear()
    _PREEXISTING_PATCHED_MODULE_REFS.clear()
    rebind_by_id = _active_stdlib_rebind_map()
    reverse_by_id = _active_stdlib_reverse_map(rebind_by_id)
    _ACTIVE_STDLIB_REVERSE_BY_ID.clear()
    _ACTIVE_STDLIB_REVERSE_BY_ID.update(reverse_by_id)
    for mod_dict in _iter_rebindable_module_dicts():
        pending: list[tuple[str, Any, Any]] | None = None
        for attr_name, cur_val in list(mod_dict.items()):
            if attr_name.startswith(("orig_", "_orig_", "real_", "_real_")):
                continue
            entry = rebind_by_id.get(id(cur_val))
            if entry is not None and cur_val is entry[0]:
                if pending is None:
                    pending = []
                pending.append((attr_name, entry[0], entry[1]))
            else:
                rev_entry = reverse_by_id.get(id(cur_val))
                if rev_entry is not None and cur_val is rev_entry[0]:
                    pre_entry = _PREEXISTING_PATCHED_MODULE_REFS.get(id(mod_dict))
                    if pre_entry is None:
                        _PREEXISTING_PATCHED_MODULE_REFS[id(mod_dict)] = (
                            mod_dict,
                            {attr_name: cur_val},
                        )
                    else:
                        pre_entry[1][attr_name] = cur_val
        if pending is not None:
            for attr_name, orig_obj, patched_obj in pending:
                try:
                    mod_dict[attr_name] = patched_obj
                    _PATCHED_MODULE_REFS.append((mod_dict, attr_name, orig_obj, patched_obj))
                except Exception:
                    pass


def _restore_imported_stdlib_refs() -> None:
    """Restore module-level stdlib references rebound or imported during patching."""
    for mod_dict, attr_name, orig_obj, patched_obj in _PATCHED_MODULE_REFS:
        try:
            if mod_dict.get(attr_name) is patched_obj:
                mod_dict[attr_name] = orig_obj
        except Exception:
            pass
    _PATCHED_MODULE_REFS.clear()
    reverse_by_id = dict(_ACTIVE_STDLIB_REVERSE_BY_ID)
    if not reverse_by_id:
        reverse_by_id = _active_stdlib_reverse_map()
    preexisting = dict(_PREEXISTING_PATCHED_MODULE_REFS)
    _PREEXISTING_PATCHED_MODULE_REFS.clear()
    _ACTIVE_STDLIB_REVERSE_BY_ID.clear()
    if not reverse_by_id:
        return
    for mod_dict in _iter_rebindable_module_dicts():
        pre_entry = preexisting.get(id(mod_dict))
        pre_attrs = pre_entry[1] if pre_entry is not None and pre_entry[0] is mod_dict else None
        pending: list[tuple[str, Any, Any]] | None = None
        for attr_name, cur_val in list(mod_dict.items()):
            if attr_name.startswith(("orig_", "_orig_", "real_", "_real_")):
                continue
            if pre_attrs is not None and attr_name in pre_attrs and cur_val is pre_attrs[attr_name]:
                continue
            rev_entry = reverse_by_id.get(id(cur_val))
            if rev_entry is not None and cur_val is rev_entry[0]:
                if pending is None:
                    pending = []
                pending.append((attr_name, rev_entry[0], rev_entry[1]))
        if pending is not None:
            for attr_name, patched_obj, orig_obj in pending:
                try:
                    if mod_dict.get(attr_name) is patched_obj:
                        mod_dict[attr_name] = orig_obj
                except Exception:
                    pass


class _DeterministicTaskSet(_orig.orig_builtins_set):  # type: ignore[misc]
    """``set`` subclass iterating elements in a fixed deterministic order."""

    _rewind_deterministic_set = True
    __slots__ = ("_ordered",)

    def __init__(self, ordered_items: Iterable[Any] = ()) -> None:
        items: list[Any] = []
        seen: set[Any] = _orig.orig_builtins_set()
        for item in ordered_items:
            if item not in seen:
                seen.add(item)
                items.append(item)
        _orig.orig_builtins_set.__init__(self, items)
        self._ordered: list[Any] = items

    def __iter__(self) -> Iterator[Any]:
        present = _orig.orig_builtins_set.__contains__
        ordered = [x for x in self._ordered if present(self, x)]
        set_len = _orig.orig_builtins_set.__len__(self)
        if len(ordered) < set_len:
            seen = _orig.orig_builtins_set(ordered)
            for x in _orig.orig_builtins_set.__iter__(self):
                if x not in seen:
                    ordered.append(x)
        return iter(ordered)

    def add(self, elem: Any) -> None:
        if elem not in self:
            _orig.orig_builtins_set.add(self, elem)
            self._ordered.append(elem)

    def discard(self, elem: Any) -> None:
        if elem in self:
            _orig.orig_builtins_set.discard(self, elem)
            try:
                self._ordered.remove(elem)
            except ValueError:
                pass

    def remove(self, elem: Any) -> None:
        _orig.orig_builtins_set.remove(self, elem)
        try:
            self._ordered.remove(elem)
        except ValueError:
            pass

    def pop(self) -> Any:
        if not self:
            raise KeyError("pop from an empty set")
        while self._ordered:
            elem = self._ordered.pop(0)
            if elem in self:
                _orig.orig_builtins_set.discard(self, elem)
                return elem
        return _orig.orig_builtins_set.pop(self)

    def clear(self) -> None:
        _orig.orig_builtins_set.clear(self)
        self._ordered.clear()

    def copy(self) -> _DeterministicTaskSet:
        return _DeterministicTaskSet(list(self))

    @staticmethod
    def _to_membership_set(other: Iterable[Any]) -> Any:
        if isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset, dict)):
            return other
        return _orig.orig_builtins_set(other)

    def difference(self, *others: Iterable[Any]) -> _DeterministicTaskSet:
        if not others:
            return self.copy()
        other_sets = [self._to_membership_set(o) for o in others]
        return _DeterministicTaskSet(x for x in self if not any(x in s for s in other_sets))

    def __sub__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        return self.difference(other)

    def __rsub__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        return _DeterministicTaskSet(x for x in other if x not in self)

    def intersection(self, *others: Iterable[Any]) -> _DeterministicTaskSet:
        if not others:
            return self.copy()
        other_sets = [self._to_membership_set(o) for o in others]
        return _DeterministicTaskSet(x for x in self if all(x in s for s in other_sets))

    def __and__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        return self.intersection(other)

    def __rand__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        return self.intersection(other)

    def _iter_union(self, others: tuple[Iterable[Any], ...]) -> Iterator[Any]:
        yield from self
        for other in others:
            yield from other

    def union(self, *others: Iterable[Any]) -> _DeterministicTaskSet:
        return _DeterministicTaskSet(self._iter_union(others))

    def __or__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        return self.union(other)

    def __ror__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        res = _DeterministicTaskSet(other)
        res.update(self)
        return res

    def symmetric_difference(self, other: Iterable[Any]) -> _DeterministicTaskSet:
        other_items = list(other)
        other_set = _orig.orig_builtins_set(other_items)
        items = [x for x in self if x not in other_set]
        items.extend(x for x in other_items if x not in self)
        return _DeterministicTaskSet(items)

    def __xor__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        return self.symmetric_difference(other)

    def __rxor__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        other_items = list(other)
        other_set = _orig.orig_builtins_set(other_items)
        items = [x for x in other_items if x not in self]
        items.extend(x for x in self if x not in other_set)
        return _DeterministicTaskSet(items)

    def update(self, *others: Iterable[Any]) -> None:
        for other in others:
            for elem in other:
                self.add(elem)

    def difference_update(self, *others: Iterable[Any]) -> None:
        if not others:
            return
        for other in others:
            if other is self:
                self.clear()
                return
        other_sets = [self._to_membership_set(o) for o in others]
        kept = [x for x in self if not any(x in s for s in other_sets)]
        _orig.orig_builtins_set.clear(self)
        _orig.orig_builtins_set.update(self, kept)
        self._ordered = kept

    def intersection_update(self, *others: Iterable[Any]) -> None:
        if not others:
            return
        other_sets = [self._to_membership_set(o) for o in others]
        kept = [x for x in self if all(x in s for s in other_sets)]
        _orig.orig_builtins_set.clear(self)
        _orig.orig_builtins_set.update(self, kept)
        self._ordered = kept

    def symmetric_difference_update(self, other: Iterable[Any]) -> None:
        if other is self:
            self.clear()
            return
        other_items: list[Any] = []
        other_set: set[Any] = _orig.orig_builtins_set()
        for elem in other:
            if elem not in other_set:
                other_set.add(elem)
                other_items.append(elem)
        kept = [x for x in self if x not in other_set]
        kept.extend(x for x in other_items if x not in self)
        _orig.orig_builtins_set.clear(self)
        _orig.orig_builtins_set.update(self, kept)
        self._ordered = kept

    def __ior__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        self.update(other)
        return self

    def __isub__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        self.difference_update(other)
        return self

    def __iand__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        self.intersection_update(other)
        return self

    def __ixor__(self, other: Any) -> _DeterministicTaskSet:
        if not isinstance(other, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            return NotImplemented
        self.symmetric_difference_update(other)
        return self


def _patched_asyncio_all_tasks(loop: Any = None) -> Any:
    tasks = _orig.orig_asyncio_all_tasks(loop)
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return tasks
    ordered = sched.sort_asyncio_tasks(tasks)
    return _DeterministicTaskSet(ordered)


def _mark_zero_delay_timer(timer: Any) -> None:
    """Record a TimerHandle created with zero/non-positive delay."""
    try:
        timer._rewind_zero_delay = True
    except AttributeError:
        tid = id(timer)
        _ZERO_DELAY_TIMER_REFS[tid] = weakref.ref(
            timer, lambda _ref, _tid=tid: _ZERO_DELAY_TIMER_REFS.pop(_tid, None)
        )


def _is_zero_delay_timer(timer: Any) -> bool:
    """Return True if timer was marked as zero-delay."""
    if getattr(timer, "_rewind_zero_delay", False):
        return True
    ref = _ZERO_DELAY_TIMER_REFS.get(id(timer))
    return ref is not None and ref() is timer


class _HookedCoroutineAwaitable:
    """Awaitable wrapper keeping _IN_ASYNCIO_SLEEP_HOOK active only during coroutine steps."""

    def __init__(self, coro: Any, ident: int) -> None:
        self._coro = coro
        self._ident = ident

    def __await__(self) -> Iterator[Any]:
        coro = self._coro
        ident = self._ident
        pending_exc: BaseException | None = None
        send_val: Any = None
        while True:
            _IN_ASYNCIO_SLEEP_HOOK.add(ident)
            try:
                if pending_exc is not None:
                    exc = pending_exc
                    pending_exc = None
                    yielded = coro.throw(exc)
                else:
                    yielded = coro.send(send_val)
            except StopIteration as stop:
                return stop.value
            finally:
                _IN_ASYNCIO_SLEEP_HOOK.discard(ident)
            try:
                send_val = yield yielded
            except BaseException as exc:
                pending_exc = exc


async def _patched_asyncio_sleep(delay: float, result: Any = None) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync() or delay is None or delay <= 0:
        return await _orig.orig_asyncio_sleep(delay, result)
    loc = _external_caller_loc(sched)
    eff_delay = sched.prepare_asyncio_sleep(delay, op="asyncio.sleep", loc=loc)
    if eff_delay <= 0:
        return await _orig.orig_asyncio_sleep(0, result)
    ident = _orig.orig_get_ident()
    return await _HookedCoroutineAwaitable(
        _orig.orig_asyncio_sleep(eff_delay, result), ident
    )


def _patched_BaseEventLoop_time(self: Any) -> float:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_BaseEventLoop_time(self)
    sched._clock_read_seq += 1  # resets an asyncio spin's clock-advance quantum (F-PY-13)
    return (sched.virtual_time_ns + sched._clock_read_offset_ns) / 1e9


def _virtual_loop_time_no_poll(loop: Any, sched: Any) -> float:
    """Read virtual loop time for internal scheduler bookkeeping without counting as a clock poll."""
    if getattr(getattr(loop, "time", None), "__func__", None) is _patched_BaseEventLoop_time:
        return (sched.virtual_time_ns + sched._clock_read_offset_ns) / 1e9
    return loop.time()


def _ceil_when_after(now: float, delay: float, when: float) -> float:
    """Ensure virtual `when` satisfies `(target_ns / 1e9) - now >= delay` under IEEE-754."""
    if delay <= 0:
        return when
    target_ns = math.ceil(when * 1_000_000_000)
    while (target_ns / 1_000_000_000.0) - now < delay:
        target_ns += 1
    return target_ns / 1_000_000_000.0


def _patched_BaseEventLoop_call_at(self: Any, when: float, callback: Any, *args: Any,
                                   context: Any = None) -> Any:
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync() and when is not None:
        now = _virtual_loop_time_no_poll(self, sched)
        if when > now:
            delay_est = round((when - now) * 1_000_000_000) / 1_000_000_000.0
            if delay_est > 0:
                when = _ceil_when_after(now, delay_est, when)
        timer = _orig.orig_BaseEventLoop_call_at(self, when, callback, *args, context=context)
        loc = "" if sched._in_turbo_prefix else _external_caller_loc(sched)
        sched.record_asyncio_call_at(self, timer, when, now, callback, args, loc=loc)
        return timer
    return _orig.orig_BaseEventLoop_call_at(self, when, callback, *args, context=context)


def _patched_asyncio_timeout(delay: float | None) -> Any:
    sched = get_active_scheduler()
    if sched is not None and delay is not None and delay > 0 and not sched._should_bypass_sync():
        if sched.should_timeout_chaos_asyncio(delay, loc=_external_caller_loc(sched)):
            delay = 0
    return _orig.orig_asyncio_timeout(delay)


def _patched_asyncio_timeout_at(when: float | None) -> Any:
    sched = get_active_scheduler()
    if sched is not None and when is not None and not sched._should_bypass_sync():
        now = _virtual_loop_time_no_poll(asyncio.get_running_loop(), sched)
        if when > now and sched.should_timeout_chaos_asyncio(when - now, loc=_external_caller_loc(sched)):
            when = now
    return _orig.orig_asyncio_timeout_at(when)


def _patched_asyncio_shield(arg: Any) -> Any:
    if get_active_scheduler() is None:
        return _orig.orig_asyncio_shield(arg)
    inner = asyncio.ensure_future(arg)
    if not inner.done():
        _SHIELDED_TASKS.add(inner)
        inner.add_done_callback(_SHIELDED_TASKS.discard)
    return _orig.orig_asyncio_shield(inner)


def _patched_BaseEventLoop_run_in_executor(self: Any, executor: Any, func: Any, *args: Any) -> Any:
    run = _orig.orig_BaseEventLoop_run_in_executor
    sched = get_active_scheduler()
    interp_executor_cls = getattr(concurrent.futures, "InterpreterPoolExecutor", None)
    excluded_executors: tuple[type[Any], ...] = (
        (_orig.orig_ProcessPoolExecutor, interp_executor_cls)
        if isinstance(interp_executor_cls, type)
        else (_orig.orig_ProcessPoolExecutor,)
    )
    if (
        sched is None
        or sched._should_bypass_sync()
        or not (sched.detect_races or sched.detect_check_then_act)
        or isinstance(executor, excluded_executors)
    ):
        return run(self, executor, func, *args)
    caller = sched.get_managed_thread()
    if caller is None:
        return run(self, executor, func, *args)
    submitted = sched.hb_snapshot_put()
    completed: list[Any] = [None]

    def invoke() -> Any:
        if submitted is not None:
            sched.hb_merge_get(submitted)
        try:
            return func(*args)
        finally:
            completed[0] = sched.hb_snapshot_put()

    # Ready callbacks can be permuted. Publish the result only after merging
    # the worker clock, so an awaiting task cannot overtake the merge.
    source = run(self, executor, invoke)
    future = self.create_future()

    def publish(done: Any) -> None:
        if done.cancelled():
            future.cancel()
            return
        error = done.exception()
        if future.cancelled():
            return
        if completed[0] is not None:
            future._rewind_done_vc = completed[0]
            sched.record_asyncio_future_done_vc(future, completed[0])
            sched.hb_merge_get(completed[0])
        if error is None:
            future.set_result(done.result())
        else:
            future.set_exception(error)

    source.add_done_callback(publish)
    future.add_done_callback(lambda f: source.cancel() if f.cancelled() else None)
    return future


def _patched_BaseEventLoop_call_later(
    self: Any,
    delay: float,
    callback: Any,
    *args: Any,
    context: Any = None,
) -> Any:
    ident = _orig.orig_get_ident()
    sched = get_active_scheduler()
    is_zero_delay = delay is not None and delay <= 0
    if (
        sched is not None
        and not sched._should_bypass_sync()
        and ident not in _IN_ASYNCIO_SLEEP_HOOK
        and delay is not None
        and delay > 0
    ):
        loc = _external_caller_loc(sched)
        delay = sched.prepare_asyncio_sleep(delay, op="asyncio.call_later", loc=loc)
        if delay <= 0:
            is_zero_delay = True
    if sched is None or delay is None or sched._should_bypass_sync():
        return _orig.orig_BaseEventLoop_call_later(self, delay, callback, *args, context=context)
    # call_later already applied scaling, so bypass the patched call_at.
    now = _virtual_loop_time_no_poll(self, sched)
    when = _ceil_when_after(now, delay, now + delay) if delay > 0 else now + delay
    timer = _orig.orig_BaseEventLoop_call_at(self, when, callback, *args, context=context)
    if is_zero_delay:
        _mark_zero_delay_timer(timer)
    if when is not None:
        when_ns = sched._safe_seconds_to_ns(when) if hasattr(sched, "_safe_seconds_to_ns") else 0
        sched.tag_asyncio_timer(self, timer, when_ns, callback, args)
    return timer


async def _patched_asyncio_wait_for(fut: Any, timeout: float | None) -> Any:
    sched = get_active_scheduler()
    if (
        sched is not None
        and timeout is not None
        and timeout > 0
        and sched.should_timeout_chaos_asyncio(timeout, loc=_external_caller_loc(sched))
    ):
        return await _orig.orig_asyncio_wait_for(fut, 0)
    return await _orig.orig_asyncio_wait_for(fut, timeout)


def _is_unordered_awaitable_input(fs: Any) -> bool:
    return isinstance(fs, _SET_ITERATOR_TYPES) or (
        isinstance(fs, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset))
        and not isinstance(fs, _DeterministicTaskSet)
    )


def _materialize_raw_awaitable_list(fs: Any) -> list[Any]:
    if (
        isinstance(fs, _orig.orig_builtins_set)
        and not isinstance(fs, _DeterministicTaskSet)
    ):
        return _orig.orig_builtins_list(_orig.orig_builtins_set.__iter__(fs))
    if isinstance(fs, _orig.orig_builtins_frozenset):
        return _orig.orig_builtins_list(_orig.orig_builtins_frozenset.__iter__(fs))
    return _orig.orig_builtins_list(fs)


def _deduplicate_ordered_items(items: list[Any]) -> list[Any]:
    try:
        return _orig.orig_builtins_list(dict.fromkeys(items))
    except TypeError:
        out: list[Any] = []
        for item in items:
            if item not in out:
                out.append(item)
        return out


async def _patched_asyncio_wait(
    fs: Any,
    *,
    timeout: float | None = None,
    return_when: str = asyncio.ALL_COMPLETED,
    **kwargs: Any,
) -> tuple[Any, Any]:
    sched = get_active_scheduler()
    py310_loop_kwarg = (
        sys.version_info < (3, 11)
        and set(kwargs.keys()) <= {"loop"}
    )
    if (
        sched is not None
        and not sched._should_bypass_sync()
        and (not kwargs or py310_loop_kwarg)
        and _orig.orig_asyncio_tasks_wait_impl is not None
    ):
        if asyncio.isfuture(fs) or asyncio.iscoroutine(fs):
            raise TypeError(f"expect a list of futures, not {type(fs).__name__}")
        if not fs:
            raise ValueError(
                "Set of coroutines/Futures is empty."
                if sys.version_info < (3, 11)
                else "Set of Tasks/Futures is empty."
            )
        if return_when not in (
            asyncio.FIRST_COMPLETED,
            asyncio.FIRST_EXCEPTION,
            asyncio.ALL_COMPLETED,
        ):
            raise ValueError(f"Invalid return_when value: {return_when}")
        explicit_loop = kwargs.pop("loop", None) if py310_loop_kwarg else None
        if explicit_loop is not None:
            warnings.warn(
                "The loop argument is deprecated since Python 3.8, "
                "and scheduled for removal in Python 3.10.",
                DeprecationWarning,
                stacklevel=2,
            )
        loop = explicit_loop if explicit_loop is not None else asyncio.get_running_loop()
        is_unordered = _is_unordered_awaitable_input(fs)
        raw_fs = _materialize_raw_awaitable_list(fs)
        if not raw_fs:
            raise ValueError(
                "Set of coroutines/Futures is empty."
                if sys.version_info < (3, 11)
                else "Set of Tasks/Futures is empty."
            )
        loc = _external_caller_loc(sched)
        if any(asyncio.iscoroutine(f) for f in raw_fs):
            if sys.version_info >= (3, 11):
                raise TypeError("Passing coroutines is forbidden, use tasks explicitly.")
            warnings.warn(
                "The explicit passing of coroutine objects to "
                "asyncio.wait() is deprecated since Python 3.8, and "
                "scheduled for removal in Python 3.11.",
                DeprecationWarning,
                stacklevel=2,
            )
        if sys.version_info < (3, 11):
            if is_unordered:
                ordered_inputs = _sort_unordered_awaitables(
                    raw_fs, sched, op="asyncio.wait"
                )
            else:
                ordered_inputs = _deduplicate_ordered_items(raw_fs)
            wrapped_fs: list[Any] = []
            seen_wrapped: set[Any] = _orig.orig_builtins_set()
            for item in ordered_inputs:
                fut = asyncio.ensure_future(item, loop=loop)
                if fut not in seen_wrapped:
                    seen_wrapped.add(fut)
                    wrapped_fs.append(fut)
            ordered_fs = _DeterministicTaskSet(
                sched.sort_asyncio_tasks(
                    wrapped_fs, unordered=False, op="asyncio.wait", loc=loc
                )
            )
        else:
            ordered_fs = _DeterministicTaskSet(
                sched.sort_asyncio_tasks(
                    raw_fs, unordered=is_unordered, op="asyncio.wait", loc=loc
                )
            )
        done, pending = await _orig.orig_asyncio_tasks_wait_impl(
            ordered_fs, timeout, return_when, loop
        )
    else:
        done, pending = await _orig.orig_asyncio_wait(
            fs, timeout=timeout, return_when=return_when, **kwargs
        )
    if sched is not None and not sched._should_bypass_sync():
        sorted_done = sched.sort_asyncio_tasks(done)
        if sched.detect_races or sched.detect_check_then_act:
            for f in sorted_done:
                sched.on_asyncio_future_observed(f)
        return (
            _DeterministicTaskSet(sorted_done),
            _DeterministicTaskSet(sched.sort_asyncio_tasks(pending)),
        )
    return done, pending


_AWAITABLE_KEY_MAX_DEPTH = 4
_AWAITABLE_KEY_MAX_ITEMS = 64
_AWAITABLE_KEY_MAX_BUDGET = 256
_NON_ORDINARY_KEY_TYPES = (
    type,
    types.ModuleType,
    types.FrameType,
    asyncio.AbstractEventLoop,
)
_DESCRIPTOR_KEY_TYPES = tuple(
    t
    for t in (
        getattr(types, "MethodDescriptorType", None),
        getattr(types, "WrapperDescriptorType", None),
        getattr(types, "ClassMethodDescriptorType", None),
        getattr(types, "GetSetDescriptorType", None),
        getattr(types, "MemberDescriptorType", None),
    )
    if t is not None
)
_extract_deterministic_instance_attrs = _extract_instance_attrs


def _deterministic_code_key(
    code: Any,
    sched: Any,
    fut_rank: dict[int, int],
    depth: int,
    _seen: dict[int, int],
    _budget: list[int],
) -> tuple[Any, ...]:
    if code is None:
        return (0, "", 0, "", b"", (), (), 0)
    filename = str(getattr(code, "co_filename", "") or "")
    lineno = int(getattr(code, "co_firstlineno", 0) or 0)
    qualname = str(getattr(code, "co_qualname", getattr(code, "co_name", "")) or "")
    raw_bytecode = getattr(code, "co_code", b"") or b""
    code_digest = hashlib.sha256(bytes(raw_bytecode)).digest()[:16]
    raw_freevars = getattr(code, "co_freevars", ()) or ()
    freevars = tuple(str(fv) for fv in raw_freevars[:_AWAITABLE_KEY_MAX_ITEMS])
    raw_consts = getattr(code, "co_consts", ()) or ()
    if depth + 1 < _AWAITABLE_KEY_MAX_DEPTH and _budget[0] > 0:
        consts_key = tuple(
            _deterministic_awaitable_value_key(
                c, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
            )
            for c in raw_consts[:_AWAITABLE_KEY_MAX_ITEMS]
        )
    else:
        consts_key = ()
    return (
        1,
        filename,
        lineno,
        qualname,
        code_digest,
        freevars,
        consts_key,
        len(raw_consts),
    )


def _deterministic_awaitable_value_key(
    val: Any,
    sched: Any,
    fut_rank: dict[int, int],
    depth: int = 0,
    *,
    _seen: dict[int, int] | None = None,
    _budget: list[int] | None = None,
) -> tuple[Any, ...]:
    """Address-independent, cycle-safe, bounded key for sorting unordered awaitables."""
    if val is None:
        return (0,)
    if val is _UNSET_SLOT_SENTINEL:
        return (16, "unset")
    if val is _UNREADABLE_ATTR_SENTINEL:
        return (16, "error")
    if isinstance(val, bool):
        return (1, int(val))
    if isinstance(val, int):
        iv = int(val)
        bl = iv.bit_length()
        if bl <= 512:
            return (2, 0, iv, b"")
        nbytes = max(1, (bl + 7) // 8)
        digest = hashlib.sha256(abs(iv).to_bytes(nbytes, "big")).digest()[:16]
        if iv < 0:
            return (2, -1, -bl, digest)
        return (2, 1, bl, digest)
    if isinstance(val, float):
        return (3, repr(val))
    if isinstance(val, str):
        return (4, str(val))
    if isinstance(val, (bytes, bytearray, memoryview)):
        cls = type(val)
        type_name = f"{cls.__module__}.{cls.__qualname__}"
        if isinstance(val, memoryview):
            try:
                return (
                    5,
                    type_name,
                    0,
                    val.tobytes(),
                    str(val.format),
                    tuple(val.shape) if val.shape is not None else (),
                )
            except (ValueError, BufferError, TypeError):
                return (5, type_name, 1, b"", "", ())
        return (5, type_name, 0, bytes(val), "", ())
    if isinstance(val, (datetime.datetime, datetime.date, datetime.time, datetime.timedelta)):
        cls = type(val)
        return (17, f"{cls.__module__}.{cls.__qualname__}", repr(val))
    rid = id(val)
    if rid in fut_rank:
        return (8, 0, fut_rank[rid])
    is_task = sched._is_asyncio_task_obj(val)
    if is_task or sched._is_asyncio_future_obj(val):
        seq = sched.peek_asyncio_waitable_seq(val)
        if seq is not None:
            return (8, 1 if is_task else 2, int(seq))
        cls = type(val)
        cls_name = f"{cls.__module__}.{cls.__qualname__}"
        if is_task:
            t_name = str(val.get_name()) if callable(getattr(val, "get_name", None)) else ""
            return (8, 3, cls_name, t_name, sched._asyncio_coro_name(val))
        return (8, 4, cls_name)
    if _seen is not None and rid in _seen:
        return (12, _seen[rid])
    if isinstance(val, type):
        return (9, 2, "type", f"{val.__module__}.{val.__qualname__}")
    if isinstance(val, types.ModuleType):
        return (9, 2, "module", str(getattr(val, "__name__", "")))
    if isinstance(val, _orig.orig_environ_cls):
        return (9, 2, "environ", "os.environ")
    if isinstance(val, _NON_ORDINARY_KEY_TYPES) or inspect.isgenerator(val) or inspect.isasyncgen(val):
        cls = type(val)
        return (9, 0, f"{cls.__module__}.{cls.__qualname__}")

    if _seen is None:
        _seen = {}
    if _budget is None:
        _budget = [_AWAITABLE_KEY_MAX_BUDGET]
    cls = type(val)
    if depth >= _AWAITABLE_KEY_MAX_DEPTH or _budget[0] <= 0:
        return (9, 0, f"{cls.__module__}.{cls.__qualname__}")

    _budget[0] -= 1
    _seen[rid] = depth
    try:
        if isinstance(val, (types.BuiltinFunctionType, types.MethodWrapperType)):
            fn_mod = getattr(val, "__module__", None) or ""
            fn_qual = getattr(val, "__qualname__", getattr(val, "__name__", "")) or ""
            fn_name = f"{fn_mod}.{fn_qual}"
            self_obj = getattr(val, "__self__", _UNSET_SLOT_SENTINEL)
            if self_obj is _UNSET_SLOT_SENTINEL or isinstance(self_obj, types.ModuleType):
                mod_name = (
                    str(getattr(self_obj, "__name__", ""))
                    if isinstance(self_obj, types.ModuleType)
                    else ""
                )
                return (9, 2, "func", fn_name, mod_name)
            self_key = _deterministic_awaitable_value_key(
                self_obj, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
            )
            kind_tag = (
                "method_wrapper"
                if isinstance(val, types.MethodWrapperType)
                else "builtin_method"
            )
            return (9, 2, kind_tag, fn_name, self_key)
        if _DESCRIPTOR_KEY_TYPES and isinstance(val, _DESCRIPTOR_KEY_TYPES):
            objcls = getattr(val, "__objclass__", None)
            cls_name = (
                f"{getattr(objcls, '__module__', '')}.{getattr(objcls, '__qualname__', '')}"
                if objcls is not None
                else ""
            )
            desc_name = getattr(val, "__qualname__", getattr(val, "__name__", "")) or ""
            return (9, 2, "descriptor", cls_name, str(desc_name))
        if isinstance(val, types.CodeType):
            return (19, _deterministic_code_key(val, sched, fut_rank, depth, _seen, _budget))
        if isinstance(val, types.FunctionType):
            mod_qual = (
                f"{getattr(val, '__module__', '')}."
                f"{getattr(val, '__qualname__', getattr(val, '__name__', ''))}"
            )
            code = getattr(val, "__code__", None)
            code_key = _deterministic_code_key(code, sched, fut_rank, depth, _seen, _budget)
            raw_defaults = getattr(val, "__defaults__", None)
            if isinstance(raw_defaults, tuple) and raw_defaults:
                defaults_key: tuple[Any, int] = (
                    tuple(
                        _deterministic_awaitable_value_key(
                            d, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
                        )
                        for d in raw_defaults[:_AWAITABLE_KEY_MAX_ITEMS]
                    ),
                    len(raw_defaults),
                )
            else:
                defaults_key = ((), 0)
            raw_kwdefaults = getattr(val, "__kwdefaults__", None)
            if isinstance(raw_kwdefaults, dict) and raw_kwdefaults:
                kw_keys = sorted(raw_kwdefaults.keys(), key=_safe_attr_key_str)
                kwdefaults_key: tuple[Any, int] = (
                    tuple(
                        (
                            _safe_attr_key_str(k),
                            _deterministic_awaitable_value_key(
                                raw_kwdefaults[k],
                                sched,
                                fut_rank,
                                depth + 1,
                                _seen=_seen,
                                _budget=_budget,
                            ),
                        )
                        for k in kw_keys[:_AWAITABLE_KEY_MAX_ITEMS]
                    ),
                    len(kw_keys),
                )
            else:
                kwdefaults_key = ((), 0)
            raw_closure = getattr(val, "__closure__", None)
            if isinstance(raw_closure, tuple) and raw_closure:
                freevars = getattr(code, "co_freevars", ()) if code is not None else ()
                cl_entries: list[tuple[str, int, tuple[Any, ...]]] = []
                for idx, cell in enumerate(raw_closure[:_AWAITABLE_KEY_MAX_ITEMS]):
                    var_name = str(freevars[idx]) if idx < len(freevars) else f"c{idx}"
                    try:
                        cell_val = cell.cell_contents
                    except ValueError:
                        cl_entries.append((var_name, 0, ()))
                    else:
                        cl_entries.append(
                            (
                                var_name,
                                1,
                                _deterministic_awaitable_value_key(
                                    cell_val,
                                    sched,
                                    fut_rank,
                                    depth + 1,
                                    _seen=_seen,
                                    _budget=_budget,
                                ),
                            )
                        )
                closure_key: tuple[Any, int] = (tuple(cl_entries), len(raw_closure))
            else:
                closure_key = ((), 0)
            return (18, mod_qual, code_key, defaults_key, kwdefaults_key, closure_key)
        if isinstance(val, tuple):
            items = tuple(
                _deterministic_awaitable_value_key(
                    x, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
                )
                for x in val[:_AWAITABLE_KEY_MAX_ITEMS]
            )
            return (6, items, len(val))
        if isinstance(val, list):
            items = tuple(
                _deterministic_awaitable_value_key(
                    x, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
                )
                for x in val[:_AWAITABLE_KEY_MAX_ITEMS]
            )
            return (7, items, len(val))
        if isinstance(val, collections.abc.Mapping):
            raw_entries: list[tuple[tuple[Any, ...], Any, Any]] = []
            for k, v in val.items():
                k_sig = _deterministic_awaitable_value_key(
                    k, sched, fut_rank, depth + 1, _seen=_seen, _budget=[32]
                )
                raw_entries.append((k_sig, k, v))
            raw_entries.sort(key=lambda entry: entry[0])
            resolved: list[tuple[tuple[Any, ...], tuple[Any, ...]]] = []
            idx = 0
            n_entries = len(raw_entries)
            while idx < n_entries and len(resolved) < _AWAITABLE_KEY_MAX_ITEMS:
                j = idx + 1
                k_sig = raw_entries[idx][0]
                while j < n_entries and raw_entries[j][0] == k_sig:
                    j += 1
                if j - idx == 1:
                    v_sig = _deterministic_awaitable_value_key(
                        raw_entries[idx][2], sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
                    )
                    resolved.append((k_sig, v_sig))
                else:
                    tied = sorted(
                        (
                            k_sig,
                            _deterministic_awaitable_value_key(
                                raw_entries[t][2], sched, fut_rank, depth + 1, _seen=_seen, _budget=[32]
                            ),
                        )
                        for t in range(idx, j)
                    )
                    for entry in tied[: _AWAITABLE_KEY_MAX_ITEMS - len(resolved)]:
                        resolved.append(entry)
                idx = j
            return (10, tuple(resolved), n_entries)
        if isinstance(val, (_orig.orig_builtins_set, _orig.orig_builtins_frozenset)):
            raw_elems = (
                _orig.orig_builtins_set.__iter__(val)
                if isinstance(val, _orig.orig_builtins_set)
                else _orig.orig_builtins_frozenset.__iter__(val)
            )
            elem_sigs = sorted(
                _deterministic_awaitable_value_key(
                    x, sched, fut_rank, depth + 1, _seen=_seen, _budget=[32]
                )
                for x in raw_elems
            )
            return (11, tuple(elem_sigs[:_AWAITABLE_KEY_MAX_ITEMS]), len(elem_sigs))
        if isinstance(val, types.MethodType):
            fn = getattr(val, "__func__", None)
            fn_name = (
                f"{getattr(fn, '__module__', '')}."
                f"{getattr(fn, '__qualname__', getattr(fn, '__name__', ''))}"
            )
            fn_key = _deterministic_awaitable_value_key(
                fn, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
            )
            self_key = _deterministic_awaitable_value_key(
                val.__self__, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
            )
            return (13, fn_name, fn_key, self_key)
        if isinstance(val, functools.partial):
            fn_key = _deterministic_awaitable_value_key(
                val.func, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
            )
            args_key = _deterministic_awaitable_value_key(
                val.args, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
            )
            kw_key = _deterministic_awaitable_value_key(
                val.keywords or {}, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
            )
            return (14, fn_key, args_key, kw_key)
        if inspect.iscoroutine(val):
            code = getattr(val, "cr_code", None)
            filename = str(getattr(code, "co_filename", "")) if code is not None else ""
            lineno = int(getattr(code, "co_firstlineno", 0)) if code is not None else 0
            qualname = (
                str(getattr(code, "co_qualname", getattr(code, "co_name", "")))
                if code is not None
                else ""
            )
            frame = getattr(val, "cr_frame", None)
            f_locals = getattr(frame, "f_locals", None) if frame is not None else None
            if isinstance(f_locals, collections.abc.Mapping):
                local_items = sorted(f_locals.items(), key=lambda kv: _safe_attr_key_str(kv[0]))
                locals_key = tuple(
                    (
                        _safe_attr_key_str(k),
                        _deterministic_awaitable_value_key(
                            v, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
                        ),
                    )
                    for k, v in local_items[:_AWAITABLE_KEY_MAX_ITEMS]
                )
            else:
                locals_key = ()
            return (15, filename, lineno, qualname, locals_key)

        attrs = _extract_deterministic_instance_attrs(val)
        if attrs is not None:
            attr_entries = tuple(
                (
                    k,
                    _deterministic_awaitable_value_key(
                        v, sched, fut_rank, depth + 1, _seen=_seen, _budget=_budget
                    ),
                )
                for k, v in attrs[:_AWAITABLE_KEY_MAX_ITEMS]
            )
            return (9, 1, f"{cls.__module__}.{cls.__qualname__}", attr_entries, len(attrs))
    finally:
        _seen.pop(rid, None)

    return (9, 0, f"{cls.__module__}.{cls.__qualname__}")


def _close_unawaited_coroutines(items: Iterable[Any]) -> None:
    for aw in items:
        if inspect.iscoroutine(aw):
            try:
                aw.close()
            except Exception:
                pass


def _sort_unordered_awaitables(
    raw_items: list[Any],
    sched: Any,
    *,
    op: str = "asyncio.as_completed",
) -> list[Any]:
    """Canonically sort awaitables extracted from an unordered set/frozenset."""
    if len(raw_items) <= 1:
        return raw_items
    loc = _external_caller_loc(sched)
    futs = [
        x
        for x in raw_items
        if sched._is_asyncio_task_obj(x) or sched._is_asyncio_future_obj(x)
    ]
    if futs:
        try:
            ordered_futs = sched.sort_asyncio_tasks(
                futs, unordered=True, op=op, loc=loc
            )
        except RewindAbortError:
            _close_unawaited_coroutines(raw_items)
            raise
    else:
        ordered_futs = []
    if len(ordered_futs) == len(raw_items):
        return ordered_futs
    fut_rank = {id(f): idx for idx, f in enumerate(ordered_futs)}

    def _key(aw: Any) -> tuple[Any, ...]:
        rid = id(aw)
        if rid in fut_rank:
            return (0, fut_rank[rid], "", 0, "", ())
        if inspect.iscoroutine(aw):
            code = getattr(aw, "cr_code", None)
            filename = getattr(code, "co_filename", "") if code is not None else ""
            lineno = getattr(code, "co_firstlineno", 0) if code is not None else 0
            qualname = (
                getattr(code, "co_qualname", getattr(code, "co_name", ""))
                if code is not None
                else ""
            )
            frame = getattr(aw, "cr_frame", None)
            f_locals = getattr(frame, "f_locals", None) if frame is not None else None
            if isinstance(f_locals, collections.abc.Mapping):
                local_items = sorted(f_locals.items(), key=lambda kv: _safe_attr_key_str(kv[0]))
                locals_key = tuple(
                    (
                        _safe_attr_key_str(k),
                        _deterministic_awaitable_value_key(
                            v,
                            sched,
                            fut_rank,
                            _seen={rid: 0},
                            _budget=[_AWAITABLE_KEY_MAX_BUDGET],
                        ),
                    )
                    for k, v in local_items[:_AWAITABLE_KEY_MAX_ITEMS]
                )
            else:
                locals_key = ()
            return (1, 0, str(filename), int(lineno), str(qualname), locals_key)
        cls = type(aw)
        attrs = _extract_deterministic_instance_attrs(aw)
        if attrs is not None:
            attrs_key = tuple(
                (
                    k,
                    _deterministic_awaitable_value_key(
                        v,
                        sched,
                        fut_rank,
                        depth=1,
                        _seen={rid: 0},
                        _budget=[_AWAITABLE_KEY_MAX_BUDGET],
                    ),
                )
                for k, v in attrs[:_AWAITABLE_KEY_MAX_ITEMS]
            )
        else:
            attrs_key = ()
        return (2, 0, cls.__module__, cls.__qualname__, "", attrs_key)

    keyed = [(_key(aw), aw) for aw in raw_items]
    keyed.sort(key=lambda entry: entry[0])
    tied_items = 0
    idx = 0
    n_items = len(keyed)
    while idx < n_items:
        j = idx + 1
        k_val = keyed[idx][0]
        while j < n_items and keyed[j][0] == k_val:
            j += 1
        distinct_in_group: list[Any] = []
        for _, item in keyed[idx:j]:
            if not any(item is seen_item for seen_item in distinct_in_group):
                distinct_in_group.append(item)
        if len(distinct_in_group) >= 2:
            tied_items += len(distinct_in_group)
        idx = j
    if tied_items >= 2:
        _close_unawaited_coroutines(raw_items)
        report_fn = getattr(sched, "report_non_replayable_awaitables", None)
        if callable(report_fn):
            report_fn(
                count=tied_items,
                op=op,
                loc=loc,
            )
        else:
            sched.replayable = False
            if hasattr(sched, "had_unmanaged"):
                sched.had_unmanaged = True
            raise RewindAbortError()
    return [aw for _, aw in keyed]


def _materialize_deterministic_awaitables(fs: Any, sched: Any) -> list[Any]:
    """Materialize and deduplicate awaitables for as_completed without hash-order sets."""
    if _is_unordered_awaitable_input(fs):
        return _sort_unordered_awaitables(_materialize_raw_awaitable_list(fs), sched)
    raw_items = _orig.orig_builtins_list(fs)
    return _orig.orig_builtins_list(dict.fromkeys(raw_items))


class _RewindAsCompletedIterator(
    getattr(asyncio.tasks, "_AsCompletedIterator", object)  # type: ignore[misc]
):
    """Deterministic asyncio.as_completed iterator preserving task creation and completion order."""

    def __init__(self, aws: Any, timeout: float | None, sched: Any) -> None:
        self._sched = sched
        self._done: asyncio.queues.Queue[Any] = asyncio.queues.Queue()
        self._timeout_handle: Any = None
        loop = asyncio.events.get_event_loop()
        ordered_aws = _materialize_deterministic_awaitables(aws, sched)
        todo_list: list[Any] = []
        seen_futures: set[Any] = _orig.orig_builtins_set()
        for aw in ordered_aws:
            f = asyncio.ensure_future(aw, loop=loop)
            if f not in seen_futures:
                seen_futures.add(f)
                todo_list.append(f)
        todo = _DeterministicTaskSet(todo_list)
        for f in todo:
            f.add_done_callback(self._handle_completion)
        if todo and timeout is not None:
            self._timeout_handle = loop.call_later(timeout, self._handle_timeout)
        self._todo = todo
        self._todo_left = len(todo)

    def __aiter__(self) -> _RewindAsCompletedIterator:
        return self

    def __iter__(self) -> _RewindAsCompletedIterator:
        return self

    async def __anext__(self) -> Any:
        if not self._todo_left:
            raise StopAsyncIteration
        assert self._todo_left > 0
        self._todo_left -= 1
        return await self._wait_for_one()

    def __next__(self) -> Any:
        if not self._todo_left:
            raise StopIteration
        assert self._todo_left > 0
        self._todo_left -= 1
        return self._wait_for_one(resolve=True)

    def _handle_timeout(self) -> None:
        for f in self._todo:
            f.remove_done_callback(self._handle_completion)
            self._done.put_nowait(None)
        self._todo.clear()

    def _handle_completion(self, f: Any) -> None:
        if not self._todo:
            return
        self._todo.remove(f)
        self._done.put_nowait(f)
        if not self._todo and self._timeout_handle is not None:
            self._timeout_handle.cancel()

    async def _wait_for_one(self, resolve: bool = False) -> Any:
        f = await self._done.get()
        if f is None:
            raise asyncio.exceptions.TimeoutError
        sched = self._sched
        if (
            sched is not None
            and (sched.detect_races or sched.detect_check_then_act)
            and not sched._should_bypass_sync()
        ):
            sched.on_asyncio_future_observed(f)
        return f.result() if resolve else f


def _patched_asyncio_as_completed(
    fs: Any,
    *,
    timeout: float | None = None,
    **kwargs: Any,
) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync() or kwargs:
        return _orig.orig_asyncio_as_completed(fs, timeout=timeout, **kwargs)
    if inspect.isawaitable(fs):
        raise TypeError(f"expects an iterable of awaitables, not {type(fs).__name__}")
    return _RewindAsCompletedIterator(fs, timeout, sched)


def _patched_BaseSelectorEventLoop_make_self_pipe(self: Any) -> Any:
    assert _orig.orig_BaseSelectorEventLoop_make_self_pipe is not None
    ident = _orig.orig_get_ident()
    _IN_MAKE_SELF_PIPE.add(ident)
    try:
        res = _orig.orig_BaseSelectorEventLoop_make_self_pipe(self)
    finally:
        _IN_MAKE_SELF_PIPE.discard(ident)
    _register_loop_self_pipe_sockets(self)
    return res


def _patched_BaseSelectorEventLoop_close_self_pipe(self: Any) -> Any:
    assert _orig.orig_BaseSelectorEventLoop_close_self_pipe is not None
    ssock = getattr(self, "_ssock", None)
    csock = getattr(self, "_csock", None)
    try:
        return _orig.orig_BaseSelectorEventLoop_close_self_pipe(self)
    finally:
        _unregister_loop_self_pipe_sockets(ssock, csock)


def _patched_BaseEventLoop_close(self: Any) -> Any:
    ssock = getattr(self, "_ssock", None)
    csock = getattr(self, "_csock", None)
    sched = get_active_scheduler()
    if sched is not None and sched.cancel_chaos and not sched._should_bypass_sync():
        sched.check_orphan_asyncio_tasks(self, loc=_external_caller_loc(sched))
    if sched is not None and not sched._should_bypass_sync():
        sched.set_asyncio_loop_task_count(self, 0)
    try:
        return _orig.orig_BaseEventLoop_close(self)
    finally:
        _unregister_loop_self_pipe_sockets(ssock, csock)


def _register_loop_asyncgens(sched: Any, loop: Any) -> None:
    reg_agen = getattr(sched, "register_asyncgen", None)
    if reg_agen is None:
        return
    asyncgens = getattr(loop, "_asyncgens", None)
    if not asyncgens:
        return
    for ag in _orig.orig_builtins_list(asyncgens):
        reg_agen(ag)


async def _patched_BaseEventLoop_shutdown_asyncgens(self: Any) -> None:
    sched = get_active_scheduler()
    permute_fn = getattr(sched, "permute_asyncgens", None) if sched is not None else None
    if (
        sched is None
        or permute_fn is None
        or sched._should_bypass_sync()
        or len(self._asyncgens) <= 1
    ):
        await _orig.orig_BaseEventLoop_shutdown_asyncgens(self)
        return

    self._asyncgens_shutdown_called = True
    closing_agens = _orig.orig_builtins_list(self._asyncgens)
    self._asyncgens.clear()
    if not closing_agens:
        return
    ordered = permute_fn(closing_agens, loc=_external_caller_loc(sched))
    for agen in ordered:
        try:
            await agen.aclose()
        except Exception as exc:
            self.call_exception_handler(
                {
                    "message": (
                        f"an error occurred during closing of asynchronous generator {agen!r}"
                    ),
                    "exception": exc,
                    "asyncgen": agen,
                }
            )


def _asyncio_when_to_ns(when: float) -> int:
    """Smallest integer ns whose float seconds value is >= `when`."""
    target_ns = math.ceil(when * 1_000_000_000)
    while (target_ns / 1_000_000_000.0) < when:
        target_ns += 1
    return target_ns


def _pop_scheduled_head(loop: Any) -> Any:
    """heappop the timer heap head; a cancelled handle decrements the cancelled count once (A05)."""
    handle = heapq.heappop(loop._scheduled)
    handle._scheduled = False
    if handle._cancelled:
        loop._timer_cancelled_count -= 1
    return handle


def _permute_timer_ties(sched: Any, handles: list[Any]) -> list[Any]:
    """Keep `when` order; seeded-permute only runs of exactly equal deadlines (order undefined in CPython)."""
    out: list[Any] = []
    n = len(handles)
    i = 0
    loc: str | None = None
    while i < n:
        j = i + 1
        when = handles[i]._when
        while j < n and handles[j]._when == when:
            j += 1
        if j - i > 1:
            if loc is None:
                loc = _external_caller_loc(sched)
            out.extend(sched.permute_asyncio_timers(handles[i:j], loc=loc))
        else:
            out.append(handles[i])
        i = j
    return out


def _count_loop_asyncio_tasks(loop: Any) -> int:
    all_tasks_set = getattr(asyncio.tasks, "_all_tasks", None)
    get_loop = getattr(asyncio.futures, "_get_loop", None)
    if all_tasks_set is None or get_loop is None:
        return len(_orig.orig_asyncio_all_tasks(loop))
    for _ in range(100):
        try:
            count = 0
            for t in all_tasks_set:
                if get_loop(t) is loop and not t.done():
                    count += 1
            return count
        except RuntimeError:
            continue
    return len(_orig.orig_asyncio_all_tasks(loop))


def _patched_BaseEventLoop_run_once(self: Any) -> None:
    _register_loop_self_pipe_sockets(self)
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_BaseEventLoop_run_once(self)
        return

    sched.register_asyncio_loop(self)
    sched.set_asyncio_loop_task_count(self, _count_loop_asyncio_tasks(self))
    _register_loop_asyncgens(sched, self)
    maybe_cleanup = getattr(sched, "maybe_run_deterministic_cleanups", None)
    if maybe_cleanup is not None:
        has_pending = bool(getattr(sched, "_tracked_finalizers", None))
        maybe_cleanup(loc=_external_caller_loc(sched) if has_pending else "")

    min_sched = getattr(asyncio.base_events, "_MIN_SCHEDULED_TIMER_HANDLES", 100)
    min_frac = getattr(asyncio.base_events, "_MIN_CANCELLED_TIMER_HANDLES_FRACTION", 0.5)
    max_sel_timeout = getattr(asyncio.base_events, "MAXIMUM_SELECT_TIMEOUT", 86400)

    step_cost_charged = 0
    if getattr(sched, "step_cost_ns", 0) > 0 and self._ready:
        step_cost_charged = sched.advance_step_cost_for_asyncio(had_ready=True) or 0

    sched_count = len(self._scheduled)
    if sched_count > min_sched and self._timer_cancelled_count / sched_count > min_frac:
        new_scheduled = []
        for handle in self._scheduled:
            if handle._cancelled:
                handle._scheduled = False
            else:
                new_scheduled.append(handle)
        heapq.heapify(new_scheduled)
        self._scheduled = new_scheduled
        self._timer_cancelled_count = 0
    else:
        while self._scheduled and self._scheduled[0]._cancelled:
            _pop_scheduled_head(self)

    # A03 liveness: turn budget plus a deterministic clock advance when the loop
    # keeps spinning on ready callbacks while something waits on virtual time.
    ready_spin = bool(self._ready)
    sched.note_asyncio_loop_turn(
        self,
        ready_spin=ready_spin,
        step_cost_charged_ns=step_cost_charged,
        loop_deadline_ns=(
            _asyncio_when_to_ns(self._scheduled[0]._when) if ready_spin and self._scheduled else None
        ),
    )

    timeout: float | None = None
    if self._ready or self._stopping:
        timeout = 0
    elif self._scheduled:
        timeout = self._scheduled[0]._when - _virtual_loop_time_no_poll(self, sched)
        if timeout > max_sel_timeout:
            timeout = max_sel_timeout
        elif timeout < 0:
            timeout = 0

    ident = _orig.orig_get_ident()
    prev_entry = _ACTIVE_LOOP_SELECTOR_INTERNAL_FDS.get(ident, _SENTINEL)
    _ACTIVE_LOOP_SELECTOR_INTERNAL_FDS[ident] = (
        self._selector,
        _collect_loop_internal_fds(self),
    )
    try:
        event_list = self._selector.select(timeout)
    finally:
        if prev_entry is _SENTINEL:
            _ACTIVE_LOOP_SELECTOR_INTERNAL_FDS.pop(ident, None)
        else:
            _ACTIVE_LOOP_SELECTOR_INTERNAL_FDS[ident] = prev_entry  # type: ignore[assignment]
    self._process_events(event_list)
    event_list = None

    order_chaos = getattr(sched, "asyncio_order_chaos", False)
    had_ready_before_timers = bool(self._ready)
    end_time = _virtual_loop_time_no_poll(self, sched)
    timers_fired = False
    if self._scheduled and self._scheduled[0]._when <= end_time:
        earliest_when = self._scheduled[0]._when
        window_limit = min(earliest_when + 0.002, sched.timeout_virtual_ns / 1_000_000_000.0)
        fired_handles: list[Any] = []
        # Heap pops come out in `when` order; ties keep heap order (CPython's).
        while self._scheduled and self._scheduled[0]._when <= end_time:
            handle = _pop_scheduled_head(self)
            if not handle._cancelled:
                fired_handles.append(handle)
        # The 2 ms window models a stalled loop finding several timers due at once.
        # It changes which deadlines share a turn, so it runs only under explicit
        # timing perturbation (jitter, clock chaos) or asyncio-order-chaos, not for
        # every seed > 0 (a 1 ms completion must not lose to a 2 ms timeout).
        perturb = getattr(sched, "sleep_jitter_pct", 0) > 0 or sched.clock_chaos
        legacy_coalesce = perturb or sched.seed > 0
        coalesce = legacy_coalesce if order_chaos else perturb
        if coalesce and fired_handles and not any(_is_zero_delay_timer(h) for h in fired_handles):
            while (
                self._scheduled
                and self._scheduled[0]._when <= window_limit
                and not _is_zero_delay_timer(self._scheduled[0])
            ):
                handle = _pop_scheduled_head(self)
                if not handle._cancelled:
                    fired_handles.append(handle)
        if fired_handles:
            timers_fired = True
            max_when = max(h._when for h in fired_handles)
            cur_ns = sched.virtual_time_ns
            target_ns = _asyncio_when_to_ns(max_when)
            if target_ns > cur_ns:
                sched.advance_virtual_time_ns(target_ns - cur_ns)
            if had_ready_before_timers and getattr(sched, "step_cost_ns", 0) > 0:
                sched.note_timing_margin_asyncio("asyncio.timer")
            if len(fired_handles) > 1:
                if order_chaos:
                    # Legacy exploration: shuffle the whole due batch.
                    fired_handles = sched.permute_asyncio_timers(
                        fired_handles, loc=_external_caller_loc(sched)
                    )
                    if not legacy_coalesce:
                        fired_handles.sort(key=lambda h: h._when)
                elif sched.seed > 0:
                    fired_handles = _permute_timer_ties(sched, fired_handles)
            sched.record_asyncio_timers_fired(self, fired_handles)
            self._ready.extend(fired_handles)

    if order_chaos:
        _run_once_dispatch_order_chaos(self, sched, timers_fired=timers_fired)
        return

    _maybe_asyncio_cancel_chaos(self, sched)

    # CPython semantics: run exactly the batch that is ready now, FIFO. Callbacks
    # scheduled by this batch run next turn; stop() still lets siblings run.
    ntodo = len(self._ready)
    if ntodo:
        # F-PY-13: a turn that runs handles is one recorded scheduler step.
        sched.note_asyncio_turn_step(self, timers_fired=timers_fired)
        ready = self._ready
        try:
            for _ in range(ntodo):
                handle = ready.popleft()
                if handle._cancelled:
                    continue
                _run_asyncio_handle(self, handle)
        finally:
            sched.latch_asyncio_clock_read_seq(self)
    handle = None
    _register_loop_asyncgens(sched, self)


_CANCEL_CHAOS_HARNESS_ANY_PREFIXES = ("_pytest", "pluggy")
_CANCEL_CHAOS_ANYIO_PREFIXES = ("anyio._backends",)


def _frame_or_code_matches_prefix(mod_name: str, filename: str, prefixes: tuple[str, ...]) -> bool:
    if mod_name and _is_module_in(mod_name, prefixes):
        return True
    if filename:
        norm_fn = filename.replace("\\", "/")
        for prefix in prefixes:
            pkg_path = prefix.replace(".", "/")
            if (
                f"/{pkg_path}/" in norm_fn
                or norm_fn.endswith(f"/{pkg_path}.py")
                or norm_fn.startswith(f"{pkg_path}/")
                or norm_fn == f"{pkg_path}.py"
            ):
                return True
    return False


def _is_cancel_chaos_harness_task(task: Any) -> bool:
    get_coro = getattr(task, "get_coro", None)
    coro = get_coro() if callable(get_coro) else getattr(task, "_coro", None)
    chain_entries: list[tuple[str, str]] = []
    cur = coro
    for _ in range(32):
        if cur is None:
            break
        frame = (
            getattr(cur, "cr_frame", None)
            or getattr(cur, "gi_frame", None)
            or getattr(cur, "ag_frame", None)
        )
        if frame is not None:
            f_globals = getattr(frame, "f_globals", None)
            mod_name = f_globals.get("__name__", "") if isinstance(f_globals, dict) else ""
            code = getattr(frame, "f_code", None)
            filename = (getattr(code, "co_filename", "") or "") if code is not None else ""
            chain_entries.append((mod_name, filename))
        else:
            code = (
                getattr(cur, "cr_code", None)
                or getattr(cur, "gi_code", None)
                or getattr(cur, "ag_code", None)
            )
            if code is not None:
                filename = getattr(code, "co_filename", "") or ""
                chain_entries.append(("", filename))
        nxt = (
            getattr(cur, "cr_await", None)
            or getattr(cur, "ag_await", None)
            or getattr(cur, "gi_yieldfrom", None)
        )
        if nxt is cur:
            break
        cur = nxt

    stack_entries: list[tuple[str, str]] = []
    get_stack = getattr(task, "get_stack", None)
    if callable(get_stack):
        try:
            frames = get_stack()
        except Exception:
            frames = ()
        for frame in frames or ():
            f_globals = getattr(frame, "f_globals", None)
            mod_name = f_globals.get("__name__", "") if isinstance(f_globals, dict) else ""
            code = getattr(frame, "f_code", None)
            filename = (getattr(code, "co_filename", "") or "") if code is not None else ""
            stack_entries.append((mod_name, filename))

    for mod_name, filename in chain_entries:
        if _frame_or_code_matches_prefix(mod_name, filename, _CANCEL_CHAOS_HARNESS_ANY_PREFIXES):
            return True
    for mod_name, filename in stack_entries:
        if _frame_or_code_matches_prefix(mod_name, filename, _CANCEL_CHAOS_HARNESS_ANY_PREFIXES):
            return True

    if chain_entries:
        root_mod, root_fn = chain_entries[0]
        if _frame_or_code_matches_prefix(root_mod, root_fn, _CANCEL_CHAOS_ANYIO_PREFIXES):
            return True
        inner_mod, inner_fn = chain_entries[-1]
        if _frame_or_code_matches_prefix(inner_mod, inner_fn, _CANCEL_CHAOS_ANYIO_PREFIXES):
            return True
    elif stack_entries:
        root_mod, root_fn = stack_entries[0]
        if _frame_or_code_matches_prefix(root_mod, root_fn, _CANCEL_CHAOS_ANYIO_PREFIXES):
            return True
    if stack_entries:
        inner_mod, inner_fn = stack_entries[-1]
        if _frame_or_code_matches_prefix(inner_mod, inner_fn, _CANCEL_CHAOS_ANYIO_PREFIXES):
            return True
    return False


def _maybe_asyncio_cancel_chaos(self: Any, sched: Any) -> None:
    if sched.cancel_chaos and len(self._ready) > 0:
        main_task = getattr(self, "_rewind_main_task", None)
        try:
            all_tasks = asyncio.all_tasks(self)
        except Exception:
            all_tasks = ()
        candidates = [
            t
            for t in all_tasks
            if t is not main_task
            and t not in _SHIELDED_TASKS
            and not t.done()
            and not (hasattr(t, "cancelling") and t.cancelling() > 0)
            and _is_task_suspended_at_await(t)
            and not _is_cancel_chaos_harness_task(t)
        ]
        if candidates:
            candidates.sort(key=lambda t: sched.get_asyncio_task_label(t))
            sched.maybe_asyncio_cancel_chaos(self, candidates, loc=_external_caller_loc(sched))


def _run_once_dispatch_order_chaos(self: Any, sched: Any, *, timers_fired: bool = False) -> None:
    """Opt-in `asyncio-order-chaos`: run ONE ready handle chosen at a recorded random index.

    This explores callback orders CPython never produces (call_soon FIFO is documented).
    """
    ready_count = len(self._ready)
    if ready_count > 1:
        for _ in range(ready_count):
            h = self._ready.popleft()
            if not h._cancelled:
                self._ready.append(h)

    _maybe_asyncio_cancel_chaos(self, sched)

    ready_len = len(self._ready)
    if ready_len == 0:
        _register_loop_asyncgens(sched, self)
        return
    sched.note_asyncio_turn_step(self, timers_fired=timers_fired)  # F-PY-13
    if ready_len == 1:
        handle = self._ready.popleft()
        try:
            if not handle._cancelled:
                _run_asyncio_handle(self, handle)
        finally:
            sched.latch_asyncio_clock_read_seq(self)
        handle = None
        _register_loop_asyncgens(sched, self)
        return

    loc = _external_caller_loc(sched)
    idx = sched.pick_asyncio_ready_index(ready_len, loc=loc)
    if idx == 0:
        handle = self._ready.popleft()
    else:
        self._ready.rotate(-idx)
        handle = self._ready.popleft()
        self._ready.rotate(idx)
    try:
        if not handle._cancelled:
            _run_asyncio_handle(self, handle)
    finally:
        sched.latch_asyncio_clock_read_seq(self)
    handle = None
    _register_loop_asyncgens(sched, self)


# ----------------------------------------------------------------------
# Install / Uninstall
# ----------------------------------------------------------------------


def install_patches(
    *,
    virtual_cpus: int = 4,
    timezone: str = "UTC",
    locale: str = "ROOT",
    granularity: str = "full",
) -> None:
    """Idempotently install cooperative and deterministic stdlib patches."""
    del virtual_cpus, timezone, locale, granularity
    global _PATCHED, _PATCHED_DATE, _PATCHED_DATETIME, _SAVED_TEMPFILE_NAME_SEQUENCE, _SAVED_UUID_LAST_TIMESTAMP
    if _PATCHED:
        return
    _PATCHED = True

    _thread.allocate_lock = _patched_allocate_lock
    _thread.start_new_thread = _patched_start_new_thread
    if _orig.orig_raw_RLock is not None:
        _thread.RLock = _patched_raw_RLock
    if _orig.orig_c_SimpleQueue is not None:
        _orig._c_queue.SimpleQueue = RewindSimpleQueue
    if _orig.orig_sqlite3_connect is not None:
        _orig._sqlite3.connect = _patched_sqlite3_connect
    for name, method in _orig.orig_ssl_methods.items():
        setattr(ssl.SSLSocket, name, _cooperative_ssl_method(method))
    concurrent.futures.ProcessPoolExecutor = RewindProcessPoolExecutor
    concurrent.futures.process.ProcessPoolExecutor = RewindProcessPoolExecutor
    concurrent.futures.process._ExecutorManagerThread = _ProcessManager
    concurrent.futures.process.threading = _UNPATCHED_MP_THREADING

    # threading
    threading.Thread = RewindThread  # type: ignore[misc]
    _orig.orig_Thread.start = _patched_orig_Thread_start  # type: ignore[method-assign]
    _orig.orig_Thread.join = _patched_orig_Thread_join  # type: ignore[method-assign]
    _orig.orig_Thread.is_alive = _patched_orig_Thread_is_alive  # type: ignore[method-assign]
    threading.Timer = RewindTimer  # type: ignore[misc]
    threading.Lock = RewindLock  # type: ignore[misc]
    threading.RLock = RewindRLock  # type: ignore[misc]
    threading.Condition = RewindCondition  # type: ignore[misc]
    threading.Semaphore = RewindSemaphore  # type: ignore[misc]
    threading.BoundedSemaphore = RewindBoundedSemaphore  # type: ignore[misc]
    threading.Event = RewindEvent  # type: ignore[misc]
    threading.Barrier = RewindBarrier  # type: ignore[misc]

    # queue
    queue.Queue = RewindQueue  # type: ignore[misc]
    queue.LifoQueue = RewindLifoQueue  # type: ignore[misc]
    queue.PriorityQueue = RewindPriorityQueue  # type: ignore[misc]
    queue.SimpleQueue = RewindSimpleQueue  # type: ignore[misc]
    queue.time = _rewind_monotonic  # type: ignore[attr-defined]

    # concurrent.futures
    concurrent.futures.ThreadPoolExecutor = RewindThreadPoolExecutor  # type: ignore[misc]
    concurrent.futures.thread.ThreadPoolExecutor = RewindThreadPoolExecutor  # type: ignore[misc]
    concurrent.futures.thread.threading = threading  # type: ignore[attr-defined]
    concurrent.futures.thread.queue = queue  # type: ignore[attr-defined]
    concurrent.futures.thread._global_shutdown_lock = RewindLock()  # type: ignore[attr-defined]
    concurrent.futures._base.threading = threading  # type: ignore[attr-defined]
    concurrent.futures.Future.result = _wrap_future_wait(_orig.orig_Future_result)
    concurrent.futures.Future.exception = _wrap_future_wait(_orig.orig_Future_exception)
    concurrent.futures.Future.set_result = _patched_Future_set_result  # type: ignore[method-assign]
    concurrent.futures.Future.set_exception = _patched_Future_set_exception  # type: ignore[method-assign]
    concurrent.futures.Future.cancel = _patched_Future_cancel  # type: ignore[method-assign]
    concurrent.futures.Future.set_running_or_notify_cancel = _patched_Future_set_running_or_notify_cancel  # type: ignore[method-assign]
    concurrent.futures._base.Future.__init__ = _patched_Future_init  # type: ignore[method-assign]
    concurrent.futures._base.Future._invoke_callbacks = _patched_Future_invoke_callbacks  # type: ignore[method-assign]
    concurrent.futures._base._AcquireFutures.__init__ = _patched_AcquireFutures_init  # type: ignore[method-assign]
    concurrent.futures._base._AcquireFutures.__enter__ = _patched_AcquireFutures_enter  # type: ignore[method-assign]
    concurrent.futures._base._AcquireFutures.__exit__ = _patched_AcquireFutures_exit  # type: ignore[method-assign]
    if _orig.orig_cf_yield_finished_futures is not None:
        concurrent.futures._base._yield_finished_futures = _patched_yield_finished_futures  # type: ignore[attr-defined]
    concurrent.futures._base._create_and_install_waiters = _patched_create_and_install_waiters
    concurrent.futures.wait = _patched_cf_wait
    concurrent.futures._base.wait = _patched_cf_wait
    concurrent.futures.as_completed = _patched_cf_as_completed
    concurrent.futures._base.as_completed = _patched_cf_as_completed

    # time & datetime
    time.sleep = _rewind_sleep
    time.monotonic = _rewind_monotonic
    time.monotonic_ns = _rewind_monotonic_ns
    time.perf_counter = _rewind_perf_counter
    time.perf_counter_ns = _rewind_perf_counter_ns
    time.time = _rewind_time
    time.time_ns = _rewind_time_ns
    time.localtime = _rewind_localtime
    time.gmtime = _rewind_gmtime
    time.ctime = _rewind_ctime
    if _orig.orig_clock_gettime is not None:
        time.clock_gettime = _rewind_clock_gettime
    if _orig.orig_clock_gettime_ns is not None:
        time.clock_gettime_ns = _rewind_clock_gettime_ns
    time.asctime = _rewind_asctime
    time.strftime = _rewind_strftime
    use_plain_dt = _should_use_plain_datetime()
    cur_dt = datetime.datetime
    if type(cur_dt) is type or cur_dt in _REWIND_DATETIME_CLASSES:
        datetime.datetime = _RewindDatetimePlain if use_plain_dt else _RewindDatetime  # type: ignore[misc]
        _PATCHED_DATETIME = True
    else:
        _PATCHED_DATETIME = False
    cur_date = datetime.date
    if type(cur_date) is type or cur_date in _REWIND_DATE_CLASSES:
        datetime.date = _RewindDatePlain if use_plain_dt else _RewindDate  # type: ignore[misc]
        _PATCHED_DATE = True
    else:
        _PATCHED_DATE = False

    # random
    _SAVED_TEMPFILE_NAME_SEQUENCE = getattr(tempfile, "_name_sequence", None)
    reset_tempfile_name_sequence()
    random.Random.__init__ = _patched_Random_init  # type: ignore[method-assign]
    random.Random.seed = _patched_Random_seed  # type: ignore[method-assign]
    if _ORIG_RANDOM_URANDOM is not None:
        random._urandom = _rewind_os_urandom  # type: ignore[attr-defined]
    random._inst = _rewind_random_inst  # type: ignore[attr-defined]
    for name, patched_rfn in _REWIND_RANDOM_FUNCS.items():
        setattr(random, name, patched_rfn)

    # uuid, secrets, & os.urandom
    _SAVED_UUID_LAST_TIMESTAMP = getattr(uuid, "_last_timestamp", _SENTINEL)
    reset_uuid_state()
    os.urandom = _rewind_os_urandom
    uuid.uuid1 = _rewind_uuid1
    uuid.uuid4 = _rewind_uuid4
    if _ORIG_UUID7 is not None:
        uuid.uuid7 = _rewind_uuid7  # type: ignore[attr-defined]
    secrets.token_bytes = _rewind_secrets_token_bytes
    secrets.token_hex = _rewind_secrets_token_hex
    secrets.token_urlsafe = _rewind_secrets_token_urlsafe
    secrets.randbelow = _rewind_secrets_randbelow
    secrets.choice = _rewind_secrets_choice
    if _ORIG_SECRETS_RANDBITS is not None:
        secrets.randbits = _rewind_secrets_randbits  # type: ignore[assignment]

    # socket & subprocess
    socket.socket.__init__ = _patched_socket_init  # type: ignore[method-assign]
    socket.socket.bind = _patched_socket_bind  # type: ignore[method-assign]
    socket.socket.listen = _patched_socket_listen  # type: ignore[method-assign]
    socket.socket.connect = _patched_socket_connect  # type: ignore[method-assign]
    socket.socket.connect_ex = _patched_socket_connect_ex  # type: ignore[method-assign]
    socket.socket.close = _patched_socket_close  # type: ignore[method-assign]
    socket.socket.accept = _patched_socket_accept  # type: ignore[method-assign]
    socket.socket.recv = _patched_socket_recv  # type: ignore[method-assign]
    socket.socket.recv_into = _patched_socket_recv_into  # type: ignore[method-assign]
    socket.socket.send = _patched_socket_send  # type: ignore[method-assign]
    socket.socket.sendall = _patched_socket_sendall  # type: ignore[method-assign]
    socket.getaddrinfo = _patched_getaddrinfo  # type: ignore[assignment]
    socket.create_connection = _patched_create_connection  # type: ignore[assignment]
    if _orig.orig_socket_socketpair is not None:
        socket.socketpair = _patched_socket_socketpair  # type: ignore[assignment]
    subprocess.Popen = _RewindPopen  # type: ignore[misc]

    # multiprocessing
    if _orig.orig_mp_spawnv_passfds is not None:
        mp_util.spawnv_passfds = _patched_mp_spawnv_passfds  # type: ignore[assignment]
    mp_process.BaseProcess.start = _patched_mp_BaseProcess_start  # type: ignore[method-assign]
    mp_process.BaseProcess.join = _patched_mp_BaseProcess_join  # type: ignore[method-assign]
    mp_pool.Pool.__init__ = _patched_mp_Pool_init  # type: ignore[method-assign]
    mp_pool.Pool._terminate_pool = classmethod(_patched_mp_Pool_terminate_pool)  # type: ignore[assignment]
    mp_pool.ApplyResult.__init__ = _patched_mp_ApplyResult_init  # type: ignore[method-assign]
    mp_pool.ApplyResult.wait = _patched_mp_ApplyResult_wait  # type: ignore[method-assign]
    mp_pool.IMapIterator.__init__ = _patched_mp_IMapIterator_init  # type: ignore[method-assign]
    mp_pool.IMapIterator.next = _patched_mp_IMapIterator_next  # type: ignore[method-assign]
    mp_queues.Queue.__init__ = _patched_mp_Queue_init  # type: ignore[method-assign]
    mp_queues.Queue._start_thread = _patched_mp_Queue_start_thread  # type: ignore[method-assign]
    mp_queues.Queue.get = _patched_mp_Queue_get  # type: ignore[method-assign]
    mp_queues.SimpleQueue.get = _patched_mp_SimpleQueue_get  # type: ignore[method-assign]
    mp_connection.wait = _patched_mp_conn_wait  # type: ignore[assignment]
    mp_connection._ConnectionBase.poll = _patched_mp_Conn_poll  # type: ignore[method-assign]
    mp_connection._ConnectionBase.recv = _patched_mp_Conn_recv  # type: ignore[method-assign]
    mp_connection._ConnectionBase.recv_bytes = _patched_mp_Conn_recv_bytes  # type: ignore[method-assign]

    # filesystem ordering, stat/mtime, & hermetic filesystem auditing
    os.listdir = _patched_listdir  # type: ignore[assignment]
    os.scandir = _patched_scandir  # type: ignore[assignment]
    glob.glob = _patched_glob_glob  # type: ignore[assignment]
    glob.iglob = _patched_glob_iglob  # type: ignore[assignment]
    if (
        _orig._glob_StringGlobber is not None
        and _orig.orig_glob_StringGlobber_scandir is not None
        and _orig.orig_glob_StringGlobber_scandir is _orig.orig_scandir
    ):
        _orig._glob_StringGlobber.scandir = staticmethod(_patched_scandir)
    pathlib.Path.iterdir = _patched_Path_iterdir  # type: ignore[method-assign]
    pathlib.Path.glob = _patched_Path_glob  # type: ignore[method-assign]
    pathlib.Path.rglob = _patched_Path_rglob  # type: ignore[method-assign]
    if _orig._pathlib_NormalAccessor is not None:
        if _orig.orig_Path_NormalAccessor_listdir is not None:
            _orig._pathlib_NormalAccessor.listdir = staticmethod(_patched_listdir)
        if _orig.orig_Path_NormalAccessor_scandir is not None:
            _orig._pathlib_NormalAccessor.scandir = staticmethod(_patched_scandir)
    os.stat = _patched_os_stat  # type: ignore[assignment]
    os.path.getmtime = _patched_os_path_getmtime  # type: ignore[assignment]
    builtins.open = _patched_builtins_open  # type: ignore[assignment]
    io.open = _patched_io_open  # type: ignore[assignment]
    os.open = _patched_os_open  # type: ignore[assignment]
    os.close = _patched_os_close  # type: ignore[assignment]
    os.read = _patched_os_read  # type: ignore[assignment]
    os.write = _patched_os_write  # type: ignore[assignment]
    os.remove = _patched_os_remove  # type: ignore[assignment]
    os.unlink = _patched_os_unlink  # type: ignore[assignment]
    os.rmdir = _patched_os_rmdir  # type: ignore[assignment]
    os.mkdir = _patched_os_mkdir  # type: ignore[assignment]
    os.makedirs = _patched_os_makedirs  # type: ignore[assignment]
    os.rename = _patched_os_rename  # type: ignore[assignment]
    os.replace = _patched_os_replace  # type: ignore[assignment]

    # builtins (import, collections) & environ & weakref
    builtins.__import__ = _patched_builtins_import  # type: ignore[assignment]
    builtins.set = _RewindSet  # type: ignore[misc]
    builtins.frozenset = _RewindFrozenSet  # type: ignore[misc]
    builtins.iter = _patched_builtins_iter  # type: ignore[assignment]
    builtins.enumerate = _RewindEnumerate  # type: ignore[misc]
    os.getenv = _patched_os_getenv  # type: ignore[assignment]
    _orig.orig_environ_cls.__getitem__ = _patched_environ_getitem  # type: ignore[method-assign]
    _orig.orig_environ_cls.get = _patched_environ_get  # type: ignore[method-assign]
    _orig.orig_environ_cls.__contains__ = _patched_environ_contains  # type: ignore[method-assign]
    weakref.finalize = _patched_weakref_finalize  # type: ignore[misc]

    # os CPU count & select / selectors
    os.cpu_count = _rewind_cpu_count
    if _orig.orig_process_cpu_count is not None:
        os.process_cpu_count = _rewind_process_cpu_count
    select.select = _patched_select_select
    for sel_cls, orig_select in _orig.orig_selector_selects.items():
        sel_cls.select = _make_patched_selector_select(orig_select)

    # asyncio
    asyncio.BaseEventLoop._run_once = _patched_BaseEventLoop_run_once  # type: ignore[method-assign]
    asyncio.BaseEventLoop.run_until_complete = _patched_BaseEventLoop_run_until_complete  # type: ignore[method-assign]
    asyncio.BaseEventLoop.close = _patched_BaseEventLoop_close  # type: ignore[method-assign]
    if _orig._asyncio_BaseSelectorEventLoop is not None:
        if _orig.orig_BaseSelectorEventLoop_make_self_pipe is not None:
            _orig._asyncio_BaseSelectorEventLoop._make_self_pipe = _patched_BaseSelectorEventLoop_make_self_pipe  # type: ignore[attr-defined]
        if _orig.orig_BaseSelectorEventLoop_close_self_pipe is not None:
            _orig._asyncio_BaseSelectorEventLoop._close_self_pipe = _patched_BaseSelectorEventLoop_close_self_pipe  # type: ignore[attr-defined]
    asyncio.BaseEventLoop.create_task = _patched_BaseEventLoop_create_task  # type: ignore[method-assign]
    asyncio.BaseEventLoop.set_task_factory = _patched_BaseEventLoop_set_task_factory  # type: ignore[method-assign]
    asyncio.BaseEventLoop.create_future = _patched_BaseEventLoop_create_future  # type: ignore[method-assign]
    asyncio.Future = _RewindAsyncioFuture  # type: ignore[misc, assignment]
    asyncio.futures.Future = _RewindAsyncioFuture  # type: ignore[misc, assignment]
    asyncio.Task = _RewindAsyncioTask  # type: ignore[misc, assignment]
    asyncio.tasks.Task = _RewindAsyncioTask  # type: ignore[misc, assignment]
    if _orig.orig_asyncio_PyTask is not None and _orig.orig_asyncio_PyTask_init is not None:
        _orig.orig_asyncio_PyTask.__init__ = _patched_asyncio_PyTask_init  # type: ignore[method-assign]
    if _orig.orig_asyncio_eager_task_factory is not None:
        asyncio.eager_task_factory = _patched_asyncio_eager_task_factory  # type: ignore[attr-defined]
    if _orig.orig_asyncio_tasks_eager_task_factory is not None:
        asyncio.tasks.eager_task_factory = _patched_asyncio_eager_task_factory  # type: ignore[attr-defined]
    if _orig.orig_asyncio_create_eager_task_factory is not None:
        asyncio.create_eager_task_factory = _patched_asyncio_create_eager_task_factory  # type: ignore[attr-defined]
    if _orig.orig_asyncio_tasks_create_eager_task_factory is not None:
        asyncio.tasks.create_eager_task_factory = _patched_asyncio_create_eager_task_factory  # type: ignore[attr-defined]
    asyncio.BaseEventLoop.call_at = _patched_BaseEventLoop_call_at
    asyncio.BaseEventLoop.time = _patched_BaseEventLoop_time
    asyncio.BaseEventLoop.run_in_executor = _patched_BaseEventLoop_run_in_executor
    asyncio.shield = _patched_asyncio_shield
    asyncio.tasks.shield = _patched_asyncio_shield
    if _orig.orig_asyncio_timeout is not None:
        asyncio.timeout = _patched_asyncio_timeout
    if _orig.orig_asyncio_timeout_at is not None:
        asyncio.timeout_at = _patched_asyncio_timeout_at
    asyncio.BaseEventLoop.call_later = _patched_BaseEventLoop_call_later  # type: ignore[method-assign]
    asyncio.BaseEventLoop.shutdown_asyncgens = _patched_BaseEventLoop_shutdown_asyncgens  # type: ignore[method-assign]
    if _orig.orig_asyncio_cancel_all_tasks is not None:
        asyncio.runners._cancel_all_tasks = _patched_asyncio_cancel_all_tasks  # type: ignore[attr-defined]
    asyncio.sleep = _patched_asyncio_sleep  # type: ignore[assignment]
    asyncio.tasks.sleep = _patched_asyncio_sleep  # type: ignore[assignment]
    asyncio.wait_for = _patched_asyncio_wait_for  # type: ignore[assignment]
    asyncio.tasks.wait_for = _patched_asyncio_wait_for  # type: ignore[assignment]
    asyncio.wait = _patched_asyncio_wait  # type: ignore[assignment]
    asyncio.tasks.wait = _patched_asyncio_wait  # type: ignore[assignment]
    asyncio.as_completed = _patched_asyncio_as_completed  # type: ignore[assignment]
    asyncio.tasks.as_completed = _patched_asyncio_as_completed  # type: ignore[assignment]
    asyncio.all_tasks = _patched_asyncio_all_tasks  # type: ignore[assignment]
    asyncio.tasks.all_tasks = _patched_asyncio_all_tasks  # type: ignore[assignment]
    asyncio.gather = _patched_asyncio_gather  # type: ignore[assignment]
    asyncio.tasks.gather = _patched_asyncio_gather  # type: ignore[assignment]
    if _orig.orig_asyncio_GatheringFuture is not None and _orig.orig_asyncio_GatheringFuture_init is not None:
        _orig.orig_asyncio_GatheringFuture.__init__ = _patched_asyncio_GatheringFuture_init  # type: ignore[method-assign]
    _PATCHED_ALL_TASKS_REFS.clear()
    for mod_name, mod in list(sys.modules.items()):
        if mod is None or mod_name in ("asyncio", "asyncio.tasks", "rewindpy._orig", "rewindpy.patch"):
            continue
        mod_dict = getattr(mod, "__dict__", None)
        if not isinstance(mod_dict, dict):
            continue
        cur = mod_dict.get("all_tasks")
        if cur is _orig.orig_asyncio_all_tasks or cur is _orig.orig_asyncio_tasks_all_tasks:
            try:
                setattr(mod, "all_tasks", _patched_asyncio_all_tasks)
                _PATCHED_ALL_TASKS_REFS.append((mod, cur))
            except Exception:
                pass
    asyncio.locks.Lock.__init__ = _patched_asyncio_Lock_init  # type: ignore[method-assign]
    asyncio.locks.Lock.acquire = _patched_asyncio_Lock_acquire  # type: ignore[method-assign]
    asyncio.locks.Lock.release = _patched_asyncio_Lock_release  # type: ignore[method-assign]
    asyncio.locks.Lock._wake_up_first = _patched_asyncio_Lock_wake_up_first  # type: ignore[method-assign]
    asyncio.locks.Event.__init__ = _patched_asyncio_Event_init  # type: ignore[method-assign]
    asyncio.locks.Event.set = _patched_asyncio_Event_set  # type: ignore[method-assign]
    asyncio.locks.Event.wait = _patched_asyncio_Event_wait  # type: ignore[method-assign]
    asyncio.locks.Event.clear = _patched_asyncio_Event_clear  # type: ignore[method-assign]
    asyncio.locks.Event.is_set = _patched_asyncio_Event_is_set  # type: ignore[method-assign]
    asyncio.locks.Condition.__init__ = _patched_asyncio_Condition_init  # type: ignore[method-assign]
    setattr(
        asyncio.locks.Condition,
        _orig.orig_asyncio_Condition_notify_attr,
        _patched_asyncio_Condition_notify
        if _orig.orig_asyncio_Condition_notify_attr == "_notify"
        else _patched_asyncio_Condition_notify_public,
    )
    asyncio.locks.Condition.wait = _patched_asyncio_Condition_wait  # type: ignore[method-assign]
    asyncio.locks.Semaphore.__init__ = _patched_asyncio_Semaphore_init  # type: ignore[method-assign]
    if _patched_asyncio_BoundedSemaphore_init is not None:
        asyncio.locks.BoundedSemaphore.__init__ = _patched_asyncio_BoundedSemaphore_init  # type: ignore[method-assign]
    asyncio.locks.Semaphore.acquire = _patched_asyncio_Semaphore_acquire  # type: ignore[method-assign]
    asyncio.locks.Semaphore.release = _patched_asyncio_Semaphore_release  # type: ignore[method-assign]
    asyncio.locks.Semaphore._wake_up_next = _patched_asyncio_Semaphore_wake_up_next  # type: ignore[method-assign]
    if _orig.orig_asyncio_Barrier_cls is not None:
        if _patched_asyncio_Barrier_init is not None:
            _orig.orig_asyncio_Barrier_cls.__init__ = _patched_asyncio_Barrier_init  # type: ignore[method-assign]
        if _orig.orig_asyncio_Barrier_release is not None:
            _orig.orig_asyncio_Barrier_cls._release = _patched_asyncio_Barrier_release  # type: ignore[attr-defined]
    asyncio.queues.Queue.__init__ = _patched_asyncio_Queue_init  # type: ignore[method-assign]
    if _patched_asyncio_LifoQueue_init is not None:
        asyncio.queues.LifoQueue.__init__ = _patched_asyncio_LifoQueue_init  # type: ignore[method-assign]
    if _patched_asyncio_PriorityQueue_init is not None:
        asyncio.queues.PriorityQueue.__init__ = _patched_asyncio_PriorityQueue_init  # type: ignore[method-assign]
    asyncio.queues.Queue._wakeup_next = _patched_asyncio_Queue_wakeup_next  # type: ignore[method-assign]
    asyncio.queues.Queue.put_nowait = _patched_asyncio_Queue_put_nowait  # type: ignore[method-assign]
    asyncio.queues.Queue.get_nowait = _patched_asyncio_Queue_get_nowait  # type: ignore[method-assign]
    if _orig.orig_asyncio_TaskGroup_cls is not None:
        if _orig.orig_asyncio_TaskGroup_create_task is not None:
            _orig.orig_asyncio_TaskGroup_cls.create_task = _patched_asyncio_TaskGroup_create_task  # type: ignore[attr-defined]
        if _orig.orig_asyncio_TaskGroup_abort is not None:
            _orig.orig_asyncio_TaskGroup_cls._abort = _patched_asyncio_TaskGroup_abort  # type: ignore[attr-defined]
    _rebind_imported_stdlib_refs()


def uninstall_patches() -> None:
    """Restore original stdlib primitives previously patched by install_patches()."""
    global _PATCHED, _PATCHED_DATE, _PATCHED_DATETIME, _SAVED_TEMPFILE_NAME_SEQUENCE, _SAVED_UUID_LAST_TIMESTAMP
    if not _PATCHED:
        return
    _PATCHED = False

    _thread.allocate_lock = _orig.orig_Lock
    _thread.start_new_thread = _orig.orig_start_new_thread
    if _orig.orig_raw_RLock is not None:
        _thread.RLock = _orig.orig_raw_RLock
    if _orig.orig_c_SimpleQueue is not None:
        _orig._c_queue.SimpleQueue = _orig.orig_c_SimpleQueue
    if _orig.orig_sqlite3_connect is not None:
        _orig._sqlite3.connect = _orig.orig_sqlite3_connect
    for name, method in _orig.orig_ssl_methods.items():
        setattr(ssl.SSLSocket, name, method)
    concurrent.futures.ProcessPoolExecutor = _orig.orig_ProcessPoolExecutor
    concurrent.futures.process.ProcessPoolExecutor = _orig.orig_cf_ProcessPoolExecutor
    concurrent.futures.process._ExecutorManagerThread = _orig.orig_ExecutorManagerThread
    concurrent.futures.process.threading = _orig.orig_process_threading

    # threading
    threading.Thread = _orig.orig_Thread  # type: ignore[misc]
    _orig.orig_Thread.start = _orig.orig_Thread_start  # type: ignore[method-assign]
    _orig.orig_Thread.join = _orig.orig_Thread_join  # type: ignore[method-assign]
    _orig.orig_Thread.is_alive = _orig.orig_Thread_is_alive  # type: ignore[method-assign]
    threading.Timer = _orig.orig_Timer  # type: ignore[misc]
    threading.Lock = _orig.orig_stdlib_Lock  # type: ignore[misc]
    threading.RLock = _orig.orig_RLock  # type: ignore[misc]
    threading.Condition = _orig.orig_Condition  # type: ignore[misc]
    threading.Semaphore = _orig.orig_Semaphore  # type: ignore[misc]
    threading.BoundedSemaphore = _orig.orig_BoundedSemaphore  # type: ignore[misc]
    threading.Event = _orig.orig_stdlib_Event  # type: ignore[misc]
    threading.Barrier = _orig.orig_Barrier  # type: ignore[misc]

    # queue
    queue.Queue = _orig.orig_Queue  # type: ignore[misc]
    queue.LifoQueue = _orig.orig_LifoQueue  # type: ignore[misc]
    queue.PriorityQueue = _orig.orig_PriorityQueue  # type: ignore[misc]
    queue.SimpleQueue = _orig.orig_SimpleQueue  # type: ignore[misc]
    queue.time = _orig.orig_queue_time  # type: ignore[attr-defined]

    # concurrent.futures
    concurrent.futures.ThreadPoolExecutor = _orig.orig_ThreadPoolExecutor  # type: ignore[misc]
    concurrent.futures.thread.ThreadPoolExecutor = _orig.orig_cf_ThreadPoolExecutor  # type: ignore[misc]
    concurrent.futures.thread.threading = _orig.orig_cf_thread_threading  # type: ignore[attr-defined]
    concurrent.futures.thread.queue = _orig.orig_cf_thread_queue  # type: ignore[attr-defined]
    concurrent.futures.thread._global_shutdown_lock = _orig.orig_cf_global_shutdown_lock  # type: ignore[attr-defined]
    concurrent.futures._base.threading = _orig.orig_cf_base_threading  # type: ignore[attr-defined]
    concurrent.futures.Future.result = _orig.orig_Future_result
    concurrent.futures.Future.exception = _orig.orig_Future_exception
    concurrent.futures.Future.set_result = _orig.orig_Future_set_result  # type: ignore[method-assign]
    concurrent.futures.Future.set_exception = _orig.orig_Future_set_exception  # type: ignore[method-assign]
    concurrent.futures.Future.cancel = _orig.orig_Future_cancel  # type: ignore[method-assign]
    concurrent.futures.Future.set_running_or_notify_cancel = _orig.orig_Future_set_running_or_notify_cancel  # type: ignore[method-assign]
    concurrent.futures._base.Future.__init__ = _orig.orig_Future_init  # type: ignore[method-assign]
    concurrent.futures._base.Future._invoke_callbacks = _orig.orig_Future_invoke_callbacks  # type: ignore[method-assign]
    concurrent.futures._base._AcquireFutures.__init__ = _orig.orig_AcquireFutures_init  # type: ignore[method-assign]
    concurrent.futures._base._AcquireFutures.__enter__ = _orig.orig_AcquireFutures_enter  # type: ignore[method-assign]
    concurrent.futures._base._AcquireFutures.__exit__ = _orig.orig_AcquireFutures_exit  # type: ignore[method-assign]
    if _orig.orig_cf_yield_finished_futures is not None:
        concurrent.futures._base._yield_finished_futures = _orig.orig_cf_yield_finished_futures  # type: ignore[attr-defined]
    concurrent.futures._base._create_and_install_waiters = _orig.orig_create_and_install_waiters
    concurrent.futures.wait = _orig.orig_cf_wait
    concurrent.futures._base.wait = _orig.orig_cf_base_wait
    concurrent.futures.as_completed = _orig.orig_cf_as_completed
    concurrent.futures._base.as_completed = _orig.orig_cf_base_as_completed

    # time & datetime
    time.sleep = _orig.orig_sleep
    time.monotonic = _orig.orig_monotonic
    time.monotonic_ns = _orig.orig_monotonic_ns
    time.perf_counter = _orig.orig_perf_counter
    time.perf_counter_ns = _orig.orig_perf_counter_ns
    time.time = _orig.orig_time
    time.time_ns = _orig.orig_time_ns
    time.localtime = _orig.orig_localtime
    time.gmtime = _orig.orig_gmtime
    time.ctime = _orig.orig_ctime
    if _orig.orig_clock_gettime is not None:
        time.clock_gettime = _orig.orig_clock_gettime
    if _orig.orig_clock_gettime_ns is not None:
        time.clock_gettime_ns = _orig.orig_clock_gettime_ns
    time.asctime = _orig.orig_asctime
    time.strftime = _orig.orig_strftime
    if _PATCHED_DATETIME:
        datetime.datetime = _orig.orig_datetime  # type: ignore[misc]
        _PATCHED_DATETIME = False
    if _PATCHED_DATE:
        datetime.date = _orig.orig_date  # type: ignore[misc]
        _PATCHED_DATE = False

    # random
    random.Random.__init__ = _orig.orig_Random_init  # type: ignore[method-assign]
    random.Random.seed = _ORIG_RANDOM_SEED  # type: ignore[method-assign]
    if _ORIG_RANDOM_URANDOM is not None:
        random._urandom = _ORIG_RANDOM_URANDOM  # type: ignore[attr-defined]
    random._inst = _orig.orig_random_inst  # type: ignore[attr-defined]
    for name, func in _orig.orig_random_funcs.items():
        setattr(random, name, func)
    if _SAVED_TEMPFILE_NAME_SEQUENCE is not _SENTINEL:
        if hasattr(tempfile, "_name_sequence"):
            tempfile._name_sequence = _SAVED_TEMPFILE_NAME_SEQUENCE  # type: ignore[attr-defined]
        _SAVED_TEMPFILE_NAME_SEQUENCE = _SENTINEL

    # uuid, secrets, & os.urandom
    os.urandom = _orig.orig_os_urandom
    uuid.uuid1 = _orig.orig_uuid1
    uuid.uuid4 = _orig.orig_uuid4
    if _ORIG_UUID7 is not None:
        uuid.uuid7 = _ORIG_UUID7  # type: ignore[attr-defined]
    if _SAVED_UUID_LAST_TIMESTAMP is not _SENTINEL:
        with _UUID1_LOCK:
            if hasattr(uuid, "_last_timestamp"):
                uuid._last_timestamp = _SAVED_UUID_LAST_TIMESTAMP  # type: ignore[attr-defined]
        _SAVED_UUID_LAST_TIMESTAMP = _SENTINEL
    secrets.token_bytes = _orig.orig_secrets_token_bytes
    secrets.token_hex = _orig.orig_secrets_token_hex
    secrets.token_urlsafe = _orig.orig_secrets_token_urlsafe
    secrets.randbelow = _orig.orig_secrets_randbelow
    secrets.choice = _orig.orig_secrets_choice
    if _ORIG_SECRETS_RANDBITS is not None:
        secrets.randbits = _ORIG_SECRETS_RANDBITS  # type: ignore[assignment]

    # socket & subprocess
    socket.socket.__init__ = _orig.orig_socket_init  # type: ignore[method-assign]
    socket.socket.bind = _orig.orig_socket_bind  # type: ignore[method-assign]
    socket.socket.listen = _orig.orig_socket_listen  # type: ignore[method-assign]
    socket.socket.connect = _orig.orig_socket_connect  # type: ignore[method-assign]
    socket.socket.connect_ex = _orig.orig_socket_connect_ex  # type: ignore[method-assign]
    socket.socket.close = _orig.orig_socket_close  # type: ignore[method-assign]
    socket.socket.accept = _orig.orig_socket_accept  # type: ignore[method-assign]
    socket.socket.recv = _orig.orig_socket_recv  # type: ignore[method-assign]
    socket.socket.recv_into = _orig.orig_socket_recv_into  # type: ignore[method-assign]
    socket.socket.send = _ORIG_SOCKET_SEND  # type: ignore[method-assign]
    socket.socket.sendall = _ORIG_SOCKET_SENDALL  # type: ignore[method-assign]
    socket.getaddrinfo = _ORIG_SOCKET_GETADDRINFO  # type: ignore[assignment]
    socket.create_connection = _orig.orig_create_connection  # type: ignore[assignment]
    if _orig.orig_socket_socketpair is not None:
        socket.socketpair = _orig.orig_socket_socketpair  # type: ignore[assignment]
    subprocess.Popen = _orig.orig_Popen  # type: ignore[misc]

    # multiprocessing
    if _orig.orig_mp_spawnv_passfds is not None:
        mp_util.spawnv_passfds = _orig.orig_mp_spawnv_passfds  # type: ignore[assignment]
    mp_process.BaseProcess.start = _orig.orig_mp_BaseProcess_start  # type: ignore[method-assign]
    mp_process.BaseProcess.join = _orig.orig_mp_BaseProcess_join  # type: ignore[method-assign]
    mp_pool.Pool.__init__ = _orig.orig_mp_Pool_init  # type: ignore[method-assign]
    mp_pool.Pool._terminate_pool = classmethod(_orig.orig_mp_Pool_terminate_pool.__func__)  # type: ignore[assignment]
    mp_pool.ApplyResult.__init__ = _orig.orig_mp_ApplyResult_init  # type: ignore[method-assign]
    mp_pool.ApplyResult.wait = _orig.orig_mp_ApplyResult_wait  # type: ignore[method-assign]
    mp_pool.IMapIterator.__init__ = _orig.orig_mp_IMapIterator_init  # type: ignore[method-assign]
    mp_pool.IMapIterator.next = _orig.orig_mp_IMapIterator_next  # type: ignore[method-assign]
    mp_queues.Queue.__init__ = _orig.orig_mp_Queue_init  # type: ignore[method-assign]
    mp_queues.Queue._start_thread = _orig.orig_mp_Queue_start_thread  # type: ignore[method-assign]
    mp_queues.Queue.get = _orig.orig_mp_Queue_get  # type: ignore[method-assign]
    mp_queues.SimpleQueue.get = _orig.orig_mp_SimpleQueue_get  # type: ignore[method-assign]
    mp_connection.wait = _orig.orig_mp_conn_wait  # type: ignore[assignment]
    mp_connection._ConnectionBase.poll = _orig.orig_mp_Conn_poll  # type: ignore[method-assign]
    mp_connection._ConnectionBase.recv = _orig.orig_mp_Conn_recv  # type: ignore[method-assign]
    mp_connection._ConnectionBase.recv_bytes = _orig.orig_mp_Conn_recv_bytes  # type: ignore[method-assign]

    # filesystem ordering, stat/mtime, & hermetic filesystem auditing
    os.listdir = _orig.orig_listdir  # type: ignore[assignment]
    os.scandir = _orig.orig_scandir  # type: ignore[assignment]
    glob.glob = _orig.orig_glob_glob  # type: ignore[assignment]
    glob.iglob = _orig.orig_glob_iglob  # type: ignore[assignment]
    if (
        _orig._glob_StringGlobber is not None
        and _orig.orig_glob_StringGlobber_scandir is not None
        and _orig.orig_glob_StringGlobber_scandir is _orig.orig_scandir
    ):
        _orig._glob_StringGlobber.scandir = staticmethod(_orig.orig_glob_StringGlobber_scandir)
    pathlib.Path.iterdir = _orig.orig_Path_iterdir  # type: ignore[method-assign]
    pathlib.Path.glob = _orig.orig_Path_glob  # type: ignore[method-assign]
    pathlib.Path.rglob = _orig.orig_Path_rglob  # type: ignore[method-assign]
    if _orig._pathlib_NormalAccessor is not None:
        if _orig.orig_Path_NormalAccessor_listdir is not None:
            _orig._pathlib_NormalAccessor.listdir = staticmethod(_orig.orig_Path_NormalAccessor_listdir)
        if _orig.orig_Path_NormalAccessor_scandir is not None:
            _orig._pathlib_NormalAccessor.scandir = staticmethod(_orig.orig_Path_NormalAccessor_scandir)
    os.stat = _orig.orig_os_stat  # type: ignore[assignment]
    os.path.getmtime = _orig.orig_os_path_getmtime  # type: ignore[assignment]
    builtins.open = _orig.orig_builtins_open  # type: ignore[assignment]
    io.open = _orig.orig_io_open  # type: ignore[assignment]
    os.open = _orig.orig_os_open  # type: ignore[assignment]
    os.close = _orig.orig_os_close  # type: ignore[assignment]
    with _TRACKED_FD_LOCK:
        _TRACKED_OPEN_FD_PATHS.clear()
    os.read = _orig.orig_os_read  # type: ignore[assignment]
    os.write = _ORIG_OS_WRITE  # type: ignore[assignment]
    os.remove = _orig.orig_os_remove  # type: ignore[assignment]
    os.unlink = _orig.orig_os_unlink  # type: ignore[assignment]
    os.rmdir = _orig.orig_os_rmdir  # type: ignore[assignment]
    os.mkdir = _orig.orig_os_mkdir  # type: ignore[assignment]
    os.makedirs = _orig.orig_os_makedirs  # type: ignore[assignment]
    os.rename = _orig.orig_os_rename  # type: ignore[assignment]
    os.replace = _orig.orig_os_replace  # type: ignore[assignment]

    # builtins (import, collections) & environ & weakref
    builtins.__import__ = _orig.orig_builtins_import  # type: ignore[assignment]
    builtins.set = _orig.orig_builtins_set  # type: ignore[misc]
    builtins.frozenset = _orig.orig_builtins_frozenset  # type: ignore[misc]
    builtins.iter = _orig.orig_builtins_iter  # type: ignore[assignment]
    builtins.enumerate = _orig.orig_builtins_enumerate  # type: ignore[misc]
    os.getenv = _orig.orig_os_getenv  # type: ignore[assignment]
    _orig.orig_environ_cls.__getitem__ = _orig.orig_environ_getitem  # type: ignore[method-assign]
    _orig.orig_environ_cls.get = _orig.orig_environ_get  # type: ignore[method-assign]
    _orig.orig_environ_cls.__contains__ = _orig.orig_environ_contains  # type: ignore[method-assign]
    weakref.finalize = _orig.orig_weakref_finalize  # type: ignore[misc]

    # os CPU count & select / selectors
    os.cpu_count = _orig.orig_cpu_count
    if _orig.orig_process_cpu_count is not None:
        os.process_cpu_count = _orig.orig_process_cpu_count
    select.select = _orig.orig_select_select
    for sel_cls, orig_select in _orig.orig_selector_selects.items():
        sel_cls.select = orig_select

    # asyncio
    asyncio.BaseEventLoop._run_once = _orig.orig_BaseEventLoop_run_once  # type: ignore[method-assign]
    asyncio.BaseEventLoop.run_until_complete = _orig.orig_BaseEventLoop_run_until_complete  # type: ignore[method-assign]
    asyncio.BaseEventLoop.close = _orig.orig_BaseEventLoop_close  # type: ignore[method-assign]
    if _orig._asyncio_BaseSelectorEventLoop is not None:
        if _orig.orig_BaseSelectorEventLoop_make_self_pipe is not None:
            _orig._asyncio_BaseSelectorEventLoop._make_self_pipe = _orig.orig_BaseSelectorEventLoop_make_self_pipe  # type: ignore[attr-defined]
        if _orig.orig_BaseSelectorEventLoop_close_self_pipe is not None:
            _orig._asyncio_BaseSelectorEventLoop._close_self_pipe = _orig.orig_BaseSelectorEventLoop_close_self_pipe  # type: ignore[attr-defined]
    asyncio.BaseEventLoop.create_task = _orig.orig_BaseEventLoop_create_task  # type: ignore[method-assign]
    asyncio.BaseEventLoop.set_task_factory = _orig.orig_BaseEventLoop_set_task_factory  # type: ignore[method-assign]
    with _TASK_FACTORY_LOCK:
        tracked_loops = list(_TRACKED_TASK_FACTORY_LOOPS.values())
        _TRACKED_TASK_FACTORY_LOOPS.clear()
    for loop_ref in tracked_loops:
        loop = loop_ref()
        if loop is None:
            continue
        try:
            if isinstance(loop, asyncio.BaseEventLoop):
                cur_factory = _orig.orig_BaseEventLoop_get_task_factory(loop)
            else:
                get_tf = getattr(loop, "get_task_factory", None)
                cur_factory = get_tf() if callable(get_tf) else getattr(loop, "_task_factory", None)
        except Exception:
            cur_factory = getattr(loop, "_task_factory", None)
        if getattr(cur_factory, "_rewind_wrapped_task_factory", False):
            orig_factory = getattr(cur_factory, "_rewind_orig_factory", None)
            if orig_factory is _patched_asyncio_eager_task_factory:
                orig_factory = _orig.orig_asyncio_eager_task_factory
            elif getattr(orig_factory, "_rewind_eager_task_factory", False):
                orig_factory = _reconstruct_orig_eager_factory(
                    getattr(orig_factory, "_rewind_custom_task_constructor", None),
                    fallback=orig_factory,
                )
            try:
                if isinstance(loop, asyncio.BaseEventLoop):
                    _orig.orig_BaseEventLoop_set_task_factory(loop, orig_factory)
                else:
                    loop.set_task_factory(orig_factory)
            except Exception:
                pass
    asyncio.BaseEventLoop.create_future = _orig.orig_BaseEventLoop_create_future  # type: ignore[method-assign]
    asyncio.Future = _orig.orig_asyncio_Future  # type: ignore[misc]
    asyncio.futures.Future = _orig.orig_asyncio_futures_Future  # type: ignore[misc]
    asyncio.Task = _orig.orig_asyncio_Task  # type: ignore[misc]
    asyncio.tasks.Task = _orig.orig_asyncio_tasks_Task  # type: ignore[misc]
    if _orig.orig_asyncio_PyTask is not None and _orig.orig_asyncio_PyTask_init is not None:
        _orig.orig_asyncio_PyTask.__init__ = _orig.orig_asyncio_PyTask_init  # type: ignore[method-assign]
    if _orig.orig_asyncio_eager_task_factory is not None:
        asyncio.eager_task_factory = _orig.orig_asyncio_eager_task_factory  # type: ignore[attr-defined]
    if _orig.orig_asyncio_tasks_eager_task_factory is not None:
        asyncio.tasks.eager_task_factory = _orig.orig_asyncio_tasks_eager_task_factory  # type: ignore[attr-defined]
    if _orig.orig_asyncio_create_eager_task_factory is not None:
        asyncio.create_eager_task_factory = _orig.orig_asyncio_create_eager_task_factory  # type: ignore[attr-defined]
    if _orig.orig_asyncio_tasks_create_eager_task_factory is not None:
        asyncio.tasks.create_eager_task_factory = _orig.orig_asyncio_tasks_create_eager_task_factory  # type: ignore[attr-defined]
    asyncio.BaseEventLoop.call_at = _orig.orig_BaseEventLoop_call_at
    asyncio.BaseEventLoop.time = _orig.orig_BaseEventLoop_time
    asyncio.BaseEventLoop.run_in_executor = _orig.orig_BaseEventLoop_run_in_executor
    asyncio.shield = _orig.orig_asyncio_shield
    asyncio.tasks.shield = _orig.orig_asyncio_tasks_shield
    if _orig.orig_asyncio_timeout is not None:
        asyncio.timeout = _orig.orig_asyncio_timeout
    if _orig.orig_asyncio_timeout_at is not None:
        asyncio.timeout_at = _orig.orig_asyncio_timeout_at
    asyncio.BaseEventLoop.call_later = _orig.orig_BaseEventLoop_call_later  # type: ignore[method-assign]
    asyncio.BaseEventLoop.shutdown_asyncgens = _orig.orig_BaseEventLoop_shutdown_asyncgens  # type: ignore[method-assign]
    if _orig.orig_asyncio_cancel_all_tasks is not None:
        asyncio.runners._cancel_all_tasks = _orig.orig_asyncio_cancel_all_tasks  # type: ignore[attr-defined]
    asyncio.sleep = _orig.orig_asyncio_sleep  # type: ignore[assignment]
    asyncio.tasks.sleep = _orig.orig_asyncio_tasks_sleep  # type: ignore[assignment]
    asyncio.wait_for = _orig.orig_asyncio_wait_for  # type: ignore[assignment]
    asyncio.tasks.wait_for = _orig.orig_asyncio_tasks_wait_for  # type: ignore[assignment]
    asyncio.wait = _orig.orig_asyncio_wait  # type: ignore[assignment]
    asyncio.tasks.wait = _orig.orig_asyncio_tasks_wait  # type: ignore[assignment]
    asyncio.as_completed = _orig.orig_asyncio_as_completed  # type: ignore[assignment]
    asyncio.tasks.as_completed = _orig.orig_asyncio_tasks_as_completed  # type: ignore[assignment]
    asyncio.all_tasks = _orig.orig_asyncio_all_tasks  # type: ignore[assignment]
    asyncio.tasks.all_tasks = _orig.orig_asyncio_tasks_all_tasks  # type: ignore[assignment]
    asyncio.gather = _orig.orig_asyncio_gather  # type: ignore[assignment]
    asyncio.tasks.gather = _orig.orig_asyncio_tasks_gather  # type: ignore[assignment]
    if _orig.orig_asyncio_GatheringFuture is not None and _orig.orig_asyncio_GatheringFuture_init is not None:
        _orig.orig_asyncio_GatheringFuture.__init__ = _orig.orig_asyncio_GatheringFuture_init  # type: ignore[method-assign]
    for mod, orig_fn in _PATCHED_ALL_TASKS_REFS:
        try:
            if getattr(mod, "all_tasks", None) is _patched_asyncio_all_tasks:
                setattr(mod, "all_tasks", orig_fn)
        except Exception:
            pass
    _PATCHED_ALL_TASKS_REFS.clear()
    asyncio.locks.Lock.__init__ = _orig.orig_asyncio_Lock_init  # type: ignore[method-assign]
    asyncio.locks.Lock.acquire = _orig.orig_asyncio_Lock_acquire  # type: ignore[method-assign]
    asyncio.locks.Lock.release = _orig.orig_asyncio_Lock_release  # type: ignore[method-assign]
    asyncio.locks.Lock._wake_up_first = _orig.orig_asyncio_Lock_wake_up_first  # type: ignore[method-assign]
    asyncio.locks.Event.__init__ = _orig.orig_asyncio_Event_init  # type: ignore[method-assign]
    asyncio.locks.Event.set = _orig.orig_asyncio_Event_set  # type: ignore[method-assign]
    asyncio.locks.Event.wait = _orig.orig_asyncio_Event_wait  # type: ignore[method-assign]
    asyncio.locks.Event.clear = _orig.orig_asyncio_Event_clear  # type: ignore[method-assign]
    asyncio.locks.Event.is_set = _orig.orig_asyncio_Event_is_set  # type: ignore[method-assign]
    asyncio.locks.Condition.__init__ = _orig.orig_asyncio_Condition_init  # type: ignore[method-assign]
    setattr(asyncio.locks.Condition, _orig.orig_asyncio_Condition_notify_attr, _orig.orig_asyncio_Condition_notify)
    asyncio.locks.Condition.wait = _orig.orig_asyncio_Condition_wait  # type: ignore[method-assign]
    asyncio.locks.Semaphore.__init__ = _orig.orig_asyncio_Semaphore_init  # type: ignore[method-assign]
    if _orig.orig_asyncio_BoundedSemaphore_init is not None:
        asyncio.locks.BoundedSemaphore.__init__ = _orig.orig_asyncio_BoundedSemaphore_init  # type: ignore[method-assign]
    asyncio.locks.Semaphore.acquire = _orig.orig_asyncio_Semaphore_acquire  # type: ignore[method-assign]
    asyncio.locks.Semaphore.release = _orig.orig_asyncio_Semaphore_release  # type: ignore[method-assign]
    asyncio.locks.Semaphore._wake_up_next = _orig.orig_asyncio_Semaphore_wake_up_next  # type: ignore[method-assign]
    if _orig.orig_asyncio_Barrier_cls is not None:
        if _orig.orig_asyncio_Barrier_init is not None:
            _orig.orig_asyncio_Barrier_cls.__init__ = _orig.orig_asyncio_Barrier_init  # type: ignore[method-assign]
        if _orig.orig_asyncio_Barrier_release is not None:
            _orig.orig_asyncio_Barrier_cls._release = _orig.orig_asyncio_Barrier_release  # type: ignore[attr-defined]
    asyncio.queues.Queue.__init__ = _orig.orig_asyncio_Queue_init  # type: ignore[method-assign]
    if _orig.orig_asyncio_LifoQueue_init is not None:
        asyncio.queues.LifoQueue.__init__ = _orig.orig_asyncio_LifoQueue_init  # type: ignore[method-assign]
    if _orig.orig_asyncio_PriorityQueue_init is not None:
        asyncio.queues.PriorityQueue.__init__ = _orig.orig_asyncio_PriorityQueue_init  # type: ignore[method-assign]
    asyncio.queues.Queue._wakeup_next = _orig.orig_asyncio_Queue_wakeup_next  # type: ignore[method-assign]
    asyncio.queues.Queue.put_nowait = _orig.orig_asyncio_Queue_put_nowait  # type: ignore[method-assign]
    asyncio.queues.Queue.get_nowait = _orig.orig_asyncio_Queue_get_nowait  # type: ignore[method-assign]
    with _PRIO_HB_LOCK:
        tracked_prio_refs = list(_TRACKED_PRIO_HB_QUEUES.values())
        _TRACKED_PRIO_HB_QUEUES.clear()
    for pq_ref in tracked_prio_refs:
        pq = pq_ref()
        if pq is None:
            continue
        pq.__dict__.pop("_rewind_prio_hb", None)
        q_list = getattr(pq, "_queue", None)
        if isinstance(q_list, list) and any(
            isinstance(entry, _PriorityHBEnvelope) for entry in q_list
        ):
            unwrapped = [
                entry.item if isinstance(entry, _PriorityHBEnvelope) else entry
                for entry in q_list
            ]
            heapq.heapify(unwrapped)
            q_list[:] = unwrapped
    if _orig.orig_asyncio_TaskGroup_cls is not None:
        if _orig.orig_asyncio_TaskGroup_create_task is not None:
            _orig.orig_asyncio_TaskGroup_cls.create_task = _orig.orig_asyncio_TaskGroup_create_task  # type: ignore[attr-defined]
        if _orig.orig_asyncio_TaskGroup_abort is not None:
            _orig.orig_asyncio_TaskGroup_cls._abort = _orig.orig_asyncio_TaskGroup_abort  # type: ignore[attr-defined]
    _restore_imported_stdlib_refs()


def is_patched() -> bool:
    return _PATCHED


def install_sota_async_hooks() -> None:
    """Install SOTA async generator & coroutine leak detection hooks."""
    detectors = get_active_async_detectors()
    detectors.install_asyncgen_hooks()
    detectors.install_coroutine_tracking()


def uninstall_sota_async_hooks() -> None:
    """Uninstall SOTA async generator & coroutine leak detection hooks."""
    detectors = get_active_async_detectors()
    detectors.uninstall_asyncgen_hooks()
    detectors.uninstall_coroutine_tracking()
