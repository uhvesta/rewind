"""Cooperative & deterministic monkey-patches for threading, queue, concurrent.futures, time, random, uuid, secrets."""

from __future__ import annotations

import asyncio
import asyncio.base_events
import asyncio.locks
import asyncio.queues
import asyncio.runners
import asyncio.tasks
import base64
import builtins
import collections
import concurrent.futures
import concurrent.futures._base
import concurrent.futures.thread
import contextvars
import gc
import heapq
import inspect
import io
import math
import os
import queue
import random
import secrets
import select
import selectors
import socket
import subprocess
import sys
import sysconfig
import threading
import time
import types
import uuid
import weakref
from typing import Any, Callable

from . import _orig
from .protocol import normalize_loc
from .scheduler import ManagedThread, get_active_scheduler

_PATCHED = False
_IN_CREATE_CONNECTION: set[int] = set()
_IN_HERMETIC_FS_HOOK: set[int] = set()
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
_STDLIB_DIRS = tuple(
    os.path.abspath(p)
    for p in (sysconfig.get_path("stdlib"), sysconfig.get_path("platstdlib"))
    if p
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


def _caller_loc(sched: Any, depth: int = 2) -> str:
    try:
        frame = inspect.currentframe()
        for _ in range(depth):
            if frame is None:
                return ""
            frame = frame.f_back
        while frame is not None:
            fn = frame.f_code.co_filename
            if "rewindpy" not in fn:
                return normalize_loc(fn, frame.f_lineno, getattr(sched, "project_root", None))
            frame = frame.f_back
    except Exception:
        pass
    return ""


def _external_caller_loc(sched: Any, depth: int = 2) -> str:
    try:
        frame = inspect.currentframe()
        for _ in range(depth):
            if frame is None:
                return ""
            frame = frame.f_back
        fallback = ""
        project_root = getattr(sched, "project_root", None)
        while frame is not None:
            fn = frame.f_code.co_filename
            if "rewindpy" not in fn:
                if not fallback:
                    fallback = normalize_loc(fn, frame.f_lineno, project_root)
                abs_fn = os.path.abspath(fn) if fn and not fn.startswith("<") else ""
                in_stdlib = any(abs_fn == d or abs_fn.startswith(d + os.sep) for d in _STDLIB_DIRS)
                if not in_stdlib:
                    return normalize_loc(fn, frame.f_lineno, project_root)
            frame = frame.f_back
        return fallback
    except Exception:
        pass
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
    ) -> None:
        if group is not None:
            raise AssertionError("group argument must be None for now")
        self._target = target
        self._args = tuple(args)
        self._kwargs = dict(kwargs) if kwargs is not None else {}
        self._name = str(name) if name is not None else "Thread-rewind"
        self._daemon = bool(daemon) if daemon is not None else False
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
        if self._managed is not None and self._managed.os_thread is not None:
            return self._managed.os_thread.native_id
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
        self.run()

    def start(self) -> None:
        if self._rewind_started:
            raise RuntimeError("threads can only be started once")
        self._rewind_started = True
        self._started.set()
        sched = get_active_scheduler()
        if sched is not None:
            self._managed = sched.start_thread(self, caller_loc=_caller_loc(sched))
        else:
            self._orig_thread = _orig.orig_Thread(
                target=self.run,
                name=self._name,
                daemon=self._daemon,
            )
            self._orig_thread.start()

    def join(self, timeout: float | None = None) -> None:
        if not self._rewind_started:
            raise RuntimeError("cannot join thread before it is started")
        sched = get_active_scheduler()
        if sched is not None and self._managed is not None:
            sched.join_thread(self._managed, timeout=timeout, loc=_caller_loc(sched))
        elif self._orig_thread is not None:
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


class RewindLock:
    """Cooperative replacement for threading.Lock."""

    __module__ = "_thread"

    def __init__(self) -> None:
        self._fallback: Any = None

    def _get_fallback(self) -> Any:
        if self._fallback is None:
            self._fallback = _orig.orig_Lock()
        return self._fallback

    def acquire(self, blocking: bool = True, timeout: float = -1) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.lock_acquire(
                self,
                is_reentrant=False,
                blocking=blocking,
                timeout=timeout,
                loc=_caller_loc(sched),
            )
        return self._get_fallback().acquire(blocking=blocking, timeout=timeout)

    def release(self) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.lock_release(self, is_reentrant=False, loc=_caller_loc(sched))
            return
        self._get_fallback().release()

    def locked(self) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.lock_locked(self, is_reentrant=False)
        return self._get_fallback().locked()

    def _at_fork_reinit(self) -> None:
        self._fallback = None

    def __enter__(self, *args: Any) -> bool:
        return self.acquire()

    def __exit__(self, *args: Any) -> None:
        self.release()


class RewindRLock:
    """Cooperative replacement for threading.RLock."""

    __module__ = "_thread"

    def __init__(self) -> None:
        self._fallback: Any = None

    def _get_fallback(self) -> Any:
        if self._fallback is None:
            self._fallback = _orig.orig_RLock()
        return self._fallback

    def acquire(self, blocking: bool = True, timeout: float = -1) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.lock_acquire(
                self,
                is_reentrant=True,
                blocking=blocking,
                timeout=timeout,
                loc=_caller_loc(sched),
            )
        return self._get_fallback().acquire(blocking=blocking, timeout=timeout)

    def release(self) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.lock_release(self, is_reentrant=True, loc=_caller_loc(sched))
            return
        self._get_fallback().release()

    def _is_owned(self) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.rlock_is_owned(self)
        return self._get_fallback()._is_owned()

    def _recursion_count(self) -> int:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.rlock_recursion_count(self)
        return self._get_fallback()._recursion_count()

    def _release_save(self) -> Any:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.rlock_release_save(self, loc=_caller_loc(sched))
        return self._get_fallback()._release_save()

    def _acquire_restore(self, state: Any) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.rlock_acquire_restore(self, state, loc=_caller_loc(sched))
            return
        self._get_fallback()._acquire_restore(state)

    def _at_fork_reinit(self) -> None:
        self._fallback = None

    def __enter__(self, *args: Any) -> bool:
        return self.acquire()

    def __exit__(self, *args: Any) -> None:
        self.release()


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
        if isinstance(self._lock, RewindLock):
            return bool(self._lock.locked())
        if self._lock.acquire(False):
            self._lock.release()
            return False
        return True

    def wait(self, timeout: float | None = None) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            if sched._should_bypass_sync():
                return False
            if not self._is_owned():
                raise RuntimeError("cannot wait on un-acquired lock")
            return sched.cond_wait(self, self._lock, timeout=timeout, loc=_caller_loc(sched))
        # Fallback outside active session
        if not self._is_owned():
            raise RuntimeError("cannot wait on un-acquired lock")
        waiter = _orig.orig_Lock()
        waiter.acquire()
        self._fallback_waiters.append(waiter)
        saved = self._lock._release_save() if hasattr(self._lock, "_release_save") else None
        if saved is None:
            self._lock.release()
        gotit = False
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
            if saved is not None:
                self._lock._acquire_restore(saved)
            else:
                self._lock.acquire()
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
        if sched is not None:
            if sched._should_bypass_sync():
                return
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
        if sched is not None:
            if sched._should_bypass_sync():
                return
            if not self._is_owned():
                raise RuntimeError("cannot notify on un-acquired lock")
            sched.cond_notify(self, n=1_000_000_000, loc=_caller_loc(sched))
            return
        self.notify(len(self._fallback_waiters))

    notifyAll = notify_all


class RewindSemaphore:
    """Cooperative replacement for threading.Semaphore."""

    _bounded = False

    def __init__(self, value: int = 1) -> None:
        if value < 0:
            raise ValueError("semaphore initial value must be >= 0")
        self._initial_value = value
        self._fallback: Any = None

    def _get_fallback(self) -> Any:
        if self._fallback is None:
            cls = _orig.orig_BoundedSemaphore if self._bounded else _orig.orig_Semaphore
            self._fallback = cls(self._initial_value)
        return self._fallback

    def acquire(self, blocking: bool = True, timeout: float | None = None) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.sem_acquire(
                self,
                initial_value=self._initial_value,
                bounded=self._bounded,
                blocking=blocking,
                timeout=timeout,
                loc=_caller_loc(sched),
            )
        return self._get_fallback().acquire(blocking=blocking, timeout=timeout)

    def release(self, n: int = 1) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.sem_release(
                self,
                initial_value=self._initial_value,
                bounded=self._bounded,
                n=n,
                loc=_caller_loc(sched),
            )
            return
        self._get_fallback().release(n)

    def _at_fork_reinit(self) -> None:
        self._fallback = None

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

    def _get_fallback(self) -> Any:
        if self._fallback is None:
            self._fallback = _orig.orig_Event()
        return self._fallback

    def is_set(self) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.event_is_set(self, loc=_caller_loc(sched))
        return self._get_fallback().is_set()

    isSet = is_set

    def set(self) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.event_set(self, loc=_caller_loc(sched))
            return
        self._get_fallback().set()

    def clear(self) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.event_clear(self)
            return
        self._get_fallback().clear()

    def wait(self, timeout: float | None = None) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            return sched.event_wait(self, timeout=timeout, loc=_caller_loc(sched))
        return self._get_fallback().wait(timeout=timeout)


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

    def _get_fallback(self) -> Any:
        if self._fallback is None:
            self._fallback = _orig.orig_Barrier(self._parties, self._action, self._timeout)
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
        return self._get_fallback().n_waiting

    @property
    def broken(self) -> bool:
        sched = get_active_scheduler()
        if sched is not None:
            st = sched._barrier_states.get(id(self))
            return st.broken if st is not None else False
        return self._get_fallback().broken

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
        return self._get_fallback().wait(timeout=timeout)

    def reset(self) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.barrier_reset(self, self._parties, self._action, self._timeout)
            return
        self._get_fallback().reset()

    def abort(self) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            sched.barrier_abort(self, self._parties, self._action, self._timeout)
            return
        self._get_fallback().abort()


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

    def _qsize(self) -> int:
        return len(self.queue)

    def _put(self, item: Any) -> None:
        self.queue.append(item)

    def _get(self) -> Any:
        return self.queue.popleft()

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
                elif timeout < 0:
                    raise ValueError("'timeout' must be a non-negative number")
                else:
                    endtime = queue.time() + timeout
                    while self._qsize() >= self.maxsize:
                        remaining = endtime - queue.time()
                        if remaining <= 0.0:
                            raise queue.Full
                        if not self.not_full.wait(remaining) and self._qsize() >= self.maxsize:
                            raise queue.Full
            sched = get_active_scheduler()
            if sched is not None:
                sched.hb_queue_put(self)
            self._put(item)
            self.unfinished_tasks += 1
            self.not_empty.notify()

    def get(self, block: bool = True, timeout: float | None = None) -> Any:
        with self.not_empty:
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
                    if not self.not_empty.wait(remaining) and not self._qsize():
                        raise queue.Empty
            item = self._get()
            sched = get_active_scheduler()
            if sched is not None:
                sched.hb_queue_get(self)
            self.not_full.notify()
            return item

    def put_nowait(self, item: Any) -> None:
        self.put(item, block=False)

    def get_nowait(self) -> Any:
        return self.get(block=False)


class RewindLifoQueue(RewindQueue):
    def _init(self, maxsize: int) -> None:
        self.queue = []

    def _put(self, item: Any) -> None:
        self.queue.append(item)

    def _get(self) -> Any:
        return self.queue.pop()


class RewindPriorityQueue(RewindQueue):
    def _init(self, maxsize: int) -> None:
        self.queue = []

    def _put(self, item: Any) -> None:
        heapq.heappush(self.queue, item)

    def _get(self) -> Any:
        return heapq.heappop(self.queue)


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
# Virtual Time Functions
# ----------------------------------------------------------------------


def _rewind_sleep(seconds: float) -> None:
    sched = get_active_scheduler()
    if sched is not None:
        sched.sleep(seconds, loc=_caller_loc(sched))
        return
    _orig.orig_sleep(seconds)


def _rewind_monotonic_ns() -> int:
    sched = get_active_scheduler()
    if sched is not None:
        return sched.read_monotonic_ns()
    return _orig.orig_monotonic_ns()


def _rewind_monotonic() -> float:
    sched = get_active_scheduler()
    if sched is not None:
        return sched.read_monotonic_ns() / 1_000_000_000.0
    return _orig.orig_monotonic()


def _rewind_perf_counter_ns() -> int:
    sched = get_active_scheduler()
    if sched is not None:
        return sched.read_monotonic_ns()
    return _orig.orig_perf_counter_ns()


def _rewind_perf_counter() -> float:
    sched = get_active_scheduler()
    if sched is not None:
        return sched.read_monotonic_ns() / 1_000_000_000.0
    return _orig.orig_perf_counter()


def _rewind_time_ns() -> int:
    sched = get_active_scheduler()
    if sched is not None:
        loc = _caller_loc(sched) if sched.clock_chaos else ""
        return sched.read_time_ns(loc=loc)
    return _orig.orig_time_ns()


def _rewind_time() -> float:
    sched = get_active_scheduler()
    if sched is not None:
        loc = _caller_loc(sched) if sched.clock_chaos else ""
        return sched.read_time_ns(loc=loc) / 1_000_000_000.0
    return _orig.orig_time()


def _rewind_localtime(secs: float | None = None) -> time.struct_time:
    if secs is None:
        sched = get_active_scheduler()
        if sched is not None:
            loc = _caller_loc(sched) if sched.clock_chaos else ""
            return _orig.orig_localtime(sched.read_time_ns(loc=loc) / 1_000_000_000.0)
    return _orig.orig_localtime(secs)


def _rewind_gmtime(secs: float | None = None) -> time.struct_time:
    if secs is None:
        sched = get_active_scheduler()
        if sched is not None:
            loc = _caller_loc(sched) if sched.clock_chaos else ""
            return _orig.orig_gmtime(sched.read_time_ns(loc=loc) / 1_000_000_000.0)
    return _orig.orig_gmtime(secs)


def _rewind_ctime(secs: float | None = None) -> str:
    if secs is None:
        sched = get_active_scheduler()
        if sched is not None:
            loc = _caller_loc(sched) if sched.clock_chaos else ""
            return _orig.orig_ctime(sched.read_time_ns(loc=loc) / 1_000_000_000.0)
    return _orig.orig_ctime(secs)


# ----------------------------------------------------------------------
# Deterministic Random, UUID, Secrets
# ----------------------------------------------------------------------


class _RewindGlobalRandom(_orig.orig_Random):
    """Routes random module calls through active scheduler user_rng when active."""

    def __init__(self) -> None:
        # Do not advance OS urandom unnecessarily
        super().__init__(0)
        self._explicit_rng: _orig.orig_Random | None = None

    def seed(self, a: Any = None, version: int = 2) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            if a is None:
                setattr(sched, "_explicit_random", None)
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
        if sched is not None:
            exp = getattr(sched, "_explicit_random", None)
            if exp is not None:
                return exp.random()
            val = sched.next_user_u64()
            return (val >> 11) * (1.0 / (1 << 53))
        return _orig.orig_random_inst.random()

    def getrandbits(self, k: int) -> int:
        if k < 0:
            raise ValueError("number of bits must be non-negative")
        sched = get_active_scheduler()
        if sched is not None:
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

    def getstate(self) -> Any:
        sched = get_active_scheduler()
        if sched is not None:
            exp = getattr(sched, "_explicit_random", None)
            if exp is not None:
                return exp.getstate()
            return (3, sched._user_rng.state, None)
        return _orig.orig_random_inst.getstate()

    def setstate(self, state: Any) -> None:
        sched = get_active_scheduler()
        if sched is not None:
            if isinstance(state, tuple) and len(state) == 3 and isinstance(state[1], int):
                sched._user_rng.state = state[1]
                setattr(sched, "_explicit_random", None)
            else:
                exp = getattr(sched, "_explicit_random", None)
                if exp is None:
                    exp = _orig.orig_Random(0)
                    setattr(sched, "_explicit_random", exp)
                exp.setstate(state)
            return
        _orig.orig_random_inst.setstate(state)


_rewind_random_inst = _RewindGlobalRandom()


def _patched_Random_init(self: Any, x: Any = None) -> None:
    if type(self) is _RewindGlobalRandom:
        return
    sched = get_active_scheduler()
    if sched is not None and x is None:
        x = sched.next_user_seed(op="Random.__init__", loc=_caller_loc(sched))
    _orig.orig_Random_init(self, x)


def _rewind_os_urandom(size: int) -> bytes:
    if not isinstance(size, int) or isinstance(size, bool):
        raise TypeError(f"an integer is required (got type {type(size).__name__})")
    if size < 0:
        raise ValueError("negative argument not allowed")
    sched = get_active_scheduler()
    if sched is not None and sched.seed_entropy and not sched._should_bypass_sync():
        data = sched.next_entropy_bytes(size)
        sched.emit_random_event("os.urandom", loc=_caller_loc(sched), detail=f"size={size}")
        return data
    return _orig.orig_os_urandom(size)


def _rewind_uuid4() -> uuid.UUID:
    sched = get_active_scheduler()
    if sched is not None:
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


def _rewind_secrets_token_bytes(nbytes: int | None = None) -> bytes:
    sched = get_active_scheduler()
    if sched is not None:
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
    return _orig.orig_secrets_token_bytes(nbytes)


def _rewind_secrets_token_hex(nbytes: int | None = None) -> str:
    sched = get_active_scheduler()
    if sched is not None:
        return _rewind_secrets_token_bytes(nbytes).hex()
    return _orig.orig_secrets_token_hex(nbytes)


def _rewind_secrets_token_urlsafe(nbytes: int | None = None) -> str:
    sched = get_active_scheduler()
    if sched is not None:
        return base64.urlsafe_b64encode(_rewind_secrets_token_bytes(nbytes)).rstrip(b"=").decode("ascii")
    return _orig.orig_secrets_token_urlsafe(nbytes)


def _rewind_secrets_randbelow(exclusive_upper_bound: int) -> int:
    sched = get_active_scheduler()
    if sched is not None:
        if exclusive_upper_bound <= 0:
            raise ValueError("Upper bound must be positive.")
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
        sched.emit_random_event("secrets.choice", loc=_caller_loc(sched))
        if sched.seed_entropy:
            return seq[sched.next_entropy_bound(len(seq))]
        return seq[sched.next_user_bound(len(seq))]
    return _orig.orig_secrets_choice(seq)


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


def _patched_Future_init(self: Any) -> None:
    _orig.orig_Future_init(self)
    sched = get_active_scheduler()
    self._rewind_id = sched.next_thread_hash_id() if sched is not None else id(self)


def _patched_Future_hash(self: Any) -> int:
    rid = getattr(self, "_rewind_id", None)
    if rid is not None:
        return rid
    return _orig.orig_Future_hash(self)


def _patched_AcquireFutures_init(self: Any, futures: Any) -> None:
    self.futures = sorted(futures, key=lambda f: getattr(f, "_rewind_id", id(f)))


def _patched_Future_invoke_callbacks(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync() or len(self._done_callbacks) <= 1:
        _orig.orig_Future_invoke_callbacks(self)
        return
    rid = getattr(self, "_rewind_id", None)
    res_id = f"fut:{rid}" if rid is not None else "fut"
    ordered = sched.permute_futures(
        list(self._done_callbacks),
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
        fs.sort(key=lambda f: getattr(f, "_rewind_id", id(f)))
        fs[:] = sched.permute_futures(
            fs,
            op="futures.as_completed",
            res_id="as_completed",
            loc=_external_caller_loc(sched),
            label_fn=lambda f: f"fut:{getattr(f, '_rewind_id', id(f))}",
        )
    assert _orig.orig_cf_yield_finished_futures is not None
    return _orig.orig_cf_yield_finished_futures(fs, waiter, ref_collect)  # type: ignore[misc]


def _patched_cf_wait(
    fs: Any,
    timeout: float | None = None,
    return_when: str = concurrent.futures._base.ALL_COMPLETED,
) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_cf_base_wait(fs, timeout=timeout, return_when=return_when)
    fs_list = sorted(fs, key=lambda f: getattr(f, "_rewind_id", id(f)))
    res = _orig.orig_cf_base_wait(fs_list, timeout=timeout, return_when=return_when)
    sched.emit_futures_wait_event(
        done_count=len(res.done),
        total_count=len(res.done) + len(res.not_done),
        loc=_external_caller_loc(sched),
    )
    return res


# ----------------------------------------------------------------------
# External-Boundary Hooks (Network Sockets & Subprocesses)
# ----------------------------------------------------------------------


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
    if sched is not None and sched.check_resource_leaks and not sched._should_bypass_sync():
        sched.register_socket(self, loc=_external_caller_loc(sched))


def _patched_socket_bind(self: Any, address: Any) -> Any:
    sched = get_active_scheduler()
    if sched is not None and sched.external_io_enabled:
        host, port = _extract_host_port(address)
        if isinstance(port, int) and not isinstance(port, bool) and port > 0:
            sched.on_external_net_bind(host=host, port=port, loc=_external_caller_loc(sched))
    return _orig.orig_socket_bind(self, address)


def _patched_socket_connect(self: Any, address: Any) -> Any:
    sched = get_active_scheduler()
    if sched is None or not sched.external_io_enabled:
        return _orig.orig_socket_connect(self, address)
    ident = _orig.orig_get_ident()
    if ident in _IN_CREATE_CONNECTION:
        return _orig.orig_socket_connect(self, address)
    host, port = _extract_host_port(address)
    sched.on_external_net_connect(host=host, port=port, loc=_external_caller_loc(sched))
    return _orig.orig_socket_connect(self, address)


def _patched_socket_accept(self: Any) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched.live_thread_count <= 1:
        return _orig.orig_socket_accept(self)
    orig_timeout = self.gettimeout()
    if orig_timeout is not None and orig_timeout <= 0:
        return _orig.orig_socket_accept(self)

    deadline_ns: int | None = None
    if orig_timeout is not None:
        deadline_ns = sched.virtual_time_ns + max(1, math.ceil(orig_timeout * 1_000_000_000))

    loc = _caller_loc(sched)
    try:
        self.settimeout(0.001)
        while True:
            try:
                return _orig.orig_socket_accept(self)
            except (TimeoutError, socket.timeout):
                if sched.live_thread_count <= 1:
                    if deadline_ns is not None:
                        rem = (deadline_ns - sched.virtual_time_ns) / 1_000_000_000.0
                        if rem <= 0:
                            raise TimeoutError("timed out")
                        self.settimeout(rem)
                    else:
                        self.settimeout(None)
                    return _orig.orig_socket_accept(self)
                if deadline_ns is not None and sched.virtual_time_ns >= deadline_ns:
                    raise TimeoutError("timed out")
                sched.selector_yield(loc=loc, step_ns=1_000_000)
    finally:
        try:
            self.settimeout(orig_timeout)
        except OSError:
            pass


def _cooperative_socket_recv(self: Any, recv_fn: Callable[[], Any]) -> Any:
    sched = get_active_scheduler()
    if sched is None or sched.live_thread_count <= 1:
        return recv_fn()
    orig_timeout = self.gettimeout()
    if orig_timeout is not None and orig_timeout <= 0:
        return recv_fn()

    deadline_ns: int | None = None
    if orig_timeout is not None and math.isfinite(orig_timeout):
        deadline_ns = sched.virtual_time_ns + max(1, math.ceil(orig_timeout * 1_000_000_000))

    loc = _caller_loc(sched)
    poll_timeout = min(0.001, orig_timeout) if orig_timeout is not None else 0.001
    try:
        self.settimeout(poll_timeout)
        while True:
            try:
                return recv_fn()
            except (TimeoutError, socket.timeout):
                if sched.live_thread_count <= 1:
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
                sched.selector_yield(loc=loc, step_ns=step_ns)
    finally:
        try:
            self.settimeout(orig_timeout)
        except OSError:
            pass


def _patched_socket_recv(self: Any, bufsize: int, flags: int = 0) -> bytes:
    eff_bufsize = bufsize
    sched = get_active_scheduler()
    if (
        sched is not None
        and sched.inject_tcp_partial_read
        and (self.type & socket.SOCK_STREAM) == socket.SOCK_STREAM
        and self.type != socket.SOCK_DGRAM
        and flags == 0
        and bufsize > 1
    ):
        eff_bufsize = sched.next_tcp_partial_read_cap(bufsize, loc=_external_caller_loc(sched))
    return _cooperative_socket_recv(self, lambda: _orig.orig_socket_recv(self, eff_bufsize, flags))


def _patched_socket_recv_into(self: Any, buffer: Any, nbytes: int = 0, flags: int = 0) -> int:
    eff_nbytes = nbytes
    sched = get_active_scheduler()
    if (
        sched is not None
        and sched.inject_tcp_partial_read
        and (self.type & socket.SOCK_STREAM) == socket.SOCK_STREAM
        and self.type != socket.SOCK_DGRAM
        and flags == 0
    ):
        req_n = nbytes if nbytes > 0 else memoryview(buffer).nbytes
        if req_n > 1:
            eff_nbytes = sched.next_tcp_partial_read_cap(req_n, loc=_external_caller_loc(sched))
    return _cooperative_socket_recv(
        self, lambda: _orig.orig_socket_recv_into(self, buffer, eff_nbytes, flags)
    )


def _patched_create_connection(
    address: tuple[str, int],
    timeout: Any = _orig.orig_socket_global_default_timeout,
    source_address: tuple[str, int] | None = None,
    **kwargs: Any,
) -> Any:
    sched = get_active_scheduler()
    if sched is None or not sched.external_io_enabled:
        return _orig.orig_create_connection(
            address, timeout=timeout, source_address=source_address, **kwargs
        )
    host, port = _extract_host_port(address)
    sched.on_external_net_connect(host=host, port=port, loc=_external_caller_loc(sched))
    ident = _orig.orig_get_ident()
    _IN_CREATE_CONNECTION.add(ident)
    try:
        return _orig.orig_create_connection(
            address, timeout=timeout, source_address=source_address, **kwargs
        )
    finally:
        _IN_CREATE_CONNECTION.discard(ident)


class _RewindPopen(_orig.orig_Popen):  # type: ignore[type-arg]
    """Audited/fault-injectable wrapper for subprocess.Popen."""

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        self._child_created = False
        sched = get_active_scheduler()
        if sched is None or (not sched.external_io_enabled and not sched.detect_subprocess):
            super().__init__(*args, **kwargs)
            self._waitpid_lock = _orig.orig_Lock()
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
        if sched.detect_external_io or sched.detect_subprocess:
            sched.register_spawned_process(self, cmd=cmd, loc=loc)


# ----------------------------------------------------------------------
# Deterministic Filesystem Ordering & Hermetic Filesystem Auditing
# ----------------------------------------------------------------------


def _is_module_in(mod_name: str, prefixes: tuple[str, ...]) -> bool:
    for p in prefixes:
        if mod_name == p or mod_name.startswith(p + "."):
            return True
    return False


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


def _patched_listdir(path: Any = None) -> list[Any]:
    sched = get_active_scheduler()
    if sched is None or not sched.listdir_shuffle or sched._should_bypass_sync():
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
    skip, loc = _inspect_fs_caller(sched, _FS_WRAPPER_MODULES, _FS_INTERNAL_SKIP_PREFIXES, start_depth=1)
    if skip:
        return _orig.orig_scandir(path)
    with _orig.orig_scandir(path) as it:
        entries = list(it)
    if len(entries) > 1:
        entries.sort(key=lambda e: e.name)
        sched.shuffle_fs_entries(entries, _format_fs_path_for_event(path), loc=loc)
    return _RewindScandirIterator(entries)


def _maybe_check_hermetic_fs(path: Any, op: str) -> None:
    if isinstance(path, int):
        return
    sched = get_active_scheduler()
    if sched is None or not sched.hermetic_fs_active or sched._should_bypass_sync():
        return
    ident = _orig.orig_get_ident()
    if ident in _IN_HERMETIC_FS_HOOK:
        return
    _IN_HERMETIC_FS_HOOK.add(ident)
    try:
        skip, loc = _inspect_fs_caller(
            sched, _HERMETIC_WRAPPER_MODULES, _HERMETIC_INTERNAL_SKIP_PREFIXES, start_depth=2
        )
        if skip:
            return
        sched.check_hermetic_fs(path, op=op, loc=loc)
    finally:
        _IN_HERMETIC_FS_HOOK.discard(ident)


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
    op = "fs.write" if any(c in mode for c in ("w", "a", "x", "+")) else "fs.read"
    _maybe_check_hermetic_fs(file, op)
    return _orig.orig_builtins_open(file, mode, buffering, encoding, errors, newline, closefd, opener)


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
    op = "fs.write" if any(c in mode for c in ("w", "a", "x", "+")) else "fs.read"
    _maybe_check_hermetic_fs(file, op)
    return _orig.orig_io_open(file, mode, buffering, encoding, errors, newline, closefd, opener)


def _patched_os_open(path: Any, flags: int, mode: int = 0o777, *, dir_fd: int | None = None) -> int:
    if not isinstance(path, int) and (dir_fd is None or os.path.isabs(path)):
        write_flags = os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC | os.O_APPEND
        op = "fs.write" if (flags & write_flags) else "fs.read"
        _maybe_check_hermetic_fs(path, op)
    return _orig.orig_os_open(path, flags, mode, dir_fd=dir_fd)


def _patched_os_remove(path: Any, *, dir_fd: int | None = None) -> None:
    if not isinstance(path, int) and (dir_fd is None or os.path.isabs(path)):
        _maybe_check_hermetic_fs(path, "fs.delete")
    _orig.orig_os_remove(path, dir_fd=dir_fd)


def _patched_os_unlink(path: Any, *, dir_fd: int | None = None) -> None:
    if not isinstance(path, int) and (dir_fd is None or os.path.isabs(path)):
        _maybe_check_hermetic_fs(path, "fs.delete")
    _orig.orig_os_unlink(path, dir_fd=dir_fd)


def _patched_os_rmdir(path: Any, *, dir_fd: int | None = None) -> None:
    if not isinstance(path, int) and (dir_fd is None or os.path.isabs(path)):
        _maybe_check_hermetic_fs(path, "fs.delete")
    _orig.orig_os_rmdir(path, dir_fd=dir_fd)


def _patched_os_mkdir(path: Any, mode: int = 0o777, *, dir_fd: int | None = None) -> None:
    if not isinstance(path, int) and (dir_fd is None or os.path.isabs(path)):
        _maybe_check_hermetic_fs(path, "fs.mkdir")
    _orig.orig_os_mkdir(path, mode, dir_fd=dir_fd)


def _patched_os_makedirs(name: Any, mode: int = 0o777, exist_ok: bool = False) -> None:
    _maybe_check_hermetic_fs(name, "fs.mkdir")
    ident = _orig.orig_get_ident()
    if ident in _IN_HERMETIC_FS_HOOK:
        _orig.orig_os_makedirs(name, mode, exist_ok)
        return
    _IN_HERMETIC_FS_HOOK.add(ident)
    try:
        _orig.orig_os_makedirs(name, mode, exist_ok)
    finally:
        _IN_HERMETIC_FS_HOOK.discard(ident)


def _patched_os_rename(
    src: Any, dst: Any, *, src_dir_fd: int | None = None, dst_dir_fd: int | None = None
) -> None:
    if not isinstance(src, int) and (src_dir_fd is None or os.path.isabs(src)):
        _maybe_check_hermetic_fs(src, "fs.write")
    if not isinstance(dst, int) and (dst_dir_fd is None or os.path.isabs(dst)):
        _maybe_check_hermetic_fs(dst, "fs.write")
    _orig.orig_os_rename(src, dst, src_dir_fd=src_dir_fd, dst_dir_fd=dst_dir_fd)


def _patched_os_replace(
    src: Any, dst: Any, *, src_dir_fd: int | None = None, dst_dir_fd: int | None = None
) -> None:
    if not isinstance(src, int) and (src_dir_fd is None or os.path.isabs(src)):
        _maybe_check_hermetic_fs(src, "fs.write")
    if not isinstance(dst, int) and (dst_dir_fd is None or os.path.isabs(dst)):
        _maybe_check_hermetic_fs(dst, "fs.write")
    _orig.orig_os_replace(src, dst, src_dir_fd=src_dir_fd, dst_dir_fd=dst_dir_fd)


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
) -> Any:
    if timeout is not None and timeout <= 0:
        return poll_fn(timeout)
    if sched.live_thread_count <= 1:
        ready = poll_fn(0)
        if is_ready(ready):
            return ready
        if timeout is not None and timeout > 0 and math.isfinite(timeout):
            sched.advance_virtual_time_ns(max(1, int(timeout * 1_000_000_000)))
            return empty_result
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
                return poll_fn(None)
            rem_ns = deadline_ns - sched.virtual_time_ns
            if rem_ns <= 0:
                return empty_result
            sched.advance_virtual_time_ns(rem_ns)
            return empty_result
        if deadline_ns is not None:
            remaining_ns = deadline_ns - sched.virtual_time_ns
            if remaining_ns <= 0:
                return empty_result
            step_ns = min(1_000_000, remaining_ns)
        else:
            step_ns = 1_000_000
        sched.selector_yield(loc=loc, step_ns=step_ns)


def _make_patched_selector_select(orig_select: Any) -> Any:
    def _patched_select(self: Any, timeout: float | None = None) -> Any:
        sched = get_active_scheduler()
        if sched is None:
            return orig_select(self, timeout)
        return _cooperative_select_poll(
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
    if sched is None:
        return _orig.orig_select_select(rlist, wlist, xlist, timeout)
    if timeout is not None and timeout <= 0:
        return _orig.orig_select_select(rlist, wlist, xlist, timeout)
    rlist_seq = list(rlist)
    wlist_seq = list(wlist)
    xlist_seq = list(xlist)
    return _cooperative_select_poll(
        sched=sched,
        timeout=timeout,
        poll_fn=lambda t: _orig.orig_select_select(rlist_seq, wlist_seq, xlist_seq, t),
        is_ready=lambda res: bool(res[0] or res[1] or res[2]),
        empty_result=([], [], []),
    )


def _run_asyncio_handle(loop: Any, handle: Any) -> None:
    sched = get_active_scheduler()
    if sched is not None and sched.check_resource_leaks and not sched._should_bypass_sync():
        cb_self = getattr(getattr(handle, "_callback", None), "__self__", None)
        if isinstance(cb_self, asyncio.Task):
            sched.on_asyncio_task_step_begin(cb_self, loc=_external_caller_loc(sched))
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


def _patched_BaseEventLoop_create_task(
    self: Any,
    coro: Any,
    *,
    name: Any = None,
    context: Any = None,
    **kwargs: Any,
) -> Any:
    if context is not None:
        kwargs["context"] = context
    task = _orig.orig_BaseEventLoop_create_task(self, coro, name=name, **kwargs)
    sched = get_active_scheduler()
    if sched is not None and not sched._should_bypass_sync():
        sched.on_asyncio_task_created(
            task,
            explicit_context=context,
            loc=_external_caller_loc(sched),
        )
    return task


def _patched_asyncio_Lock_wake_up_first(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_asyncio_Lock_wake_up_first(self)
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


def _patched_asyncio_Event_set(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_asyncio_Event_set(self)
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


def _patched_asyncio_Condition_notify(self: Any, n: int) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_asyncio_Condition_notify(self, n)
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
    )
    woken = 0
    for fut in ordered:
        if woken >= n:
            break
        if not fut.done():
            woken += 1
            fut.set_result(False)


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
    return await _orig.orig_asyncio_Condition_wait(self)


def _patched_asyncio_Semaphore_wake_up_next(self: Any) -> bool:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        return _orig.orig_asyncio_Semaphore_wake_up_next(self)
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
        if set_main_task:
            self._rewind_main_task = prev_main_task


def _patched_asyncio_cancel_all_tasks(loop: Any) -> Any:
    sched = get_active_scheduler()
    if sched is not None and sched.cancel_chaos and not sched._should_bypass_sync():
        sched.check_orphan_asyncio_tasks(loop, loc=_external_caller_loc(sched))
    assert _orig.orig_asyncio_cancel_all_tasks is not None
    return _orig.orig_asyncio_cancel_all_tasks(loop)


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


def _patched_BaseEventLoop_close(self: Any) -> Any:
    sched = get_active_scheduler()
    if sched is not None and sched.cancel_chaos and not sched._should_bypass_sync():
        sched.check_orphan_asyncio_tasks(self, loc=_external_caller_loc(sched))
    return _orig.orig_BaseEventLoop_close(self)


def _patched_BaseEventLoop_run_once(self: Any) -> None:
    sched = get_active_scheduler()
    if sched is None or sched._should_bypass_sync():
        _orig.orig_BaseEventLoop_run_once(self)
        return

    sched.register_asyncio_loop(self)

    min_sched = getattr(asyncio.base_events, "_MIN_SCHEDULED_TIMER_HANDLES", 100)
    min_frac = getattr(asyncio.base_events, "_MIN_CANCELLED_TIMER_HANDLES_FRACTION", 0.5)
    max_sel_timeout = getattr(asyncio.base_events, "MAXIMUM_SELECT_TIMEOUT", 86400)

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
            self._timer_cancelled_count -= 1
            handle = heapq.heappop(self._scheduled)
            handle._scheduled = False

    timeout: float | None = None
    if self._ready or self._stopping:
        timeout = 0
    elif self._scheduled:
        timeout = self._scheduled[0]._when - self.time()
        if timeout > max_sel_timeout:
            timeout = max_sel_timeout
        elif timeout < 0:
            timeout = 0

    event_list = self._selector.select(timeout)
    self._process_events(event_list)
    event_list = None

    end_time = self.time() + self._clock_resolution
    while self._scheduled:
        handle = self._scheduled[0]
        if handle._when >= end_time:
            break
        handle = heapq.heappop(self._scheduled)
        handle._scheduled = False
        self._ready.append(handle)

    ready_count = len(self._ready)
    if ready_count > 1:
        for _ in range(ready_count):
            h = self._ready.popleft()
            if not h._cancelled:
                self._ready.append(h)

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
            and not t.done()
            and not (hasattr(t, "cancelling") and t.cancelling() > 0)
            and _is_task_suspended_at_await(t)
        ]
        if candidates:
            candidates.sort(key=lambda t: sched.get_asyncio_task_label(t))
            sched.maybe_asyncio_cancel_chaos(self, candidates, loc=_external_caller_loc(sched))

    ready_len = len(self._ready)
    if ready_len == 0:
        return
    if ready_len == 1:
        handle = self._ready.popleft()
        if not handle._cancelled:
            _run_asyncio_handle(self, handle)
        handle = None
        return

    loc = _external_caller_loc(sched)
    idx = sched.pick_asyncio_ready_index(ready_len, loc=loc)
    if idx == 0:
        handle = self._ready.popleft()
    else:
        self._ready.rotate(-idx)
        handle = self._ready.popleft()
        self._ready.rotate(idx)
    if not handle._cancelled:
        _run_asyncio_handle(self, handle)
    handle = None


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
    global _PATCHED
    if _PATCHED:
        return
    _PATCHED = True

    # threading
    threading.Thread = RewindThread  # type: ignore[misc]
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
    concurrent.futures._base.Future.__init__ = _patched_Future_init  # type: ignore[method-assign]
    concurrent.futures._base.Future.__hash__ = _patched_Future_hash  # type: ignore[method-assign]
    concurrent.futures._base.Future._invoke_callbacks = _patched_Future_invoke_callbacks  # type: ignore[method-assign]
    concurrent.futures._base._AcquireFutures.__init__ = _patched_AcquireFutures_init  # type: ignore[method-assign]
    if _orig.orig_cf_yield_finished_futures is not None:
        concurrent.futures._base._yield_finished_futures = _patched_yield_finished_futures  # type: ignore[attr-defined]
    concurrent.futures.wait = _patched_cf_wait
    concurrent.futures._base.wait = _patched_cf_wait

    # time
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

    # random
    random.Random.__init__ = _patched_Random_init  # type: ignore[method-assign]
    random._inst = _rewind_random_inst  # type: ignore[attr-defined]
    for name in _orig.orig_random_funcs:
        if hasattr(_rewind_random_inst, name):
            setattr(random, name, getattr(_rewind_random_inst, name))

    # uuid, secrets, & os.urandom
    os.urandom = _rewind_os_urandom
    uuid.uuid4 = _rewind_uuid4
    secrets.token_bytes = _rewind_secrets_token_bytes
    secrets.token_hex = _rewind_secrets_token_hex
    secrets.token_urlsafe = _rewind_secrets_token_urlsafe
    secrets.randbelow = _rewind_secrets_randbelow
    secrets.choice = _rewind_secrets_choice

    # socket & subprocess
    socket.socket.__init__ = _patched_socket_init  # type: ignore[method-assign]
    socket.socket.bind = _patched_socket_bind  # type: ignore[method-assign]
    socket.socket.connect = _patched_socket_connect  # type: ignore[method-assign]
    socket.socket.accept = _patched_socket_accept  # type: ignore[method-assign]
    socket.socket.recv = _patched_socket_recv  # type: ignore[method-assign]
    socket.socket.recv_into = _patched_socket_recv_into  # type: ignore[method-assign]
    socket.create_connection = _patched_create_connection  # type: ignore[assignment]
    subprocess.Popen = _RewindPopen  # type: ignore[misc]

    # filesystem ordering & hermetic filesystem auditing
    os.listdir = _patched_listdir  # type: ignore[assignment]
    os.scandir = _patched_scandir  # type: ignore[assignment]
    builtins.open = _patched_builtins_open  # type: ignore[assignment]
    io.open = _patched_io_open  # type: ignore[assignment]
    os.open = _patched_os_open  # type: ignore[assignment]
    os.remove = _patched_os_remove  # type: ignore[assignment]
    os.unlink = _patched_os_unlink  # type: ignore[assignment]
    os.rmdir = _patched_os_rmdir  # type: ignore[assignment]
    os.mkdir = _patched_os_mkdir  # type: ignore[assignment]
    os.makedirs = _patched_os_makedirs  # type: ignore[assignment]
    os.rename = _patched_os_rename  # type: ignore[assignment]
    os.replace = _patched_os_replace  # type: ignore[assignment]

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
    asyncio.BaseEventLoop.create_task = _patched_BaseEventLoop_create_task  # type: ignore[method-assign]
    if _orig.orig_asyncio_cancel_all_tasks is not None:
        asyncio.runners._cancel_all_tasks = _patched_asyncio_cancel_all_tasks  # type: ignore[attr-defined]
    asyncio.wait_for = _patched_asyncio_wait_for  # type: ignore[assignment]
    asyncio.tasks.wait_for = _patched_asyncio_wait_for  # type: ignore[assignment]
    asyncio.locks.Lock._wake_up_first = _patched_asyncio_Lock_wake_up_first  # type: ignore[method-assign]
    asyncio.locks.Event.set = _patched_asyncio_Event_set  # type: ignore[method-assign]
    asyncio.locks.Condition._notify = _patched_asyncio_Condition_notify  # type: ignore[method-assign]
    asyncio.locks.Condition.wait = _patched_asyncio_Condition_wait  # type: ignore[method-assign]
    asyncio.locks.Semaphore._wake_up_next = _patched_asyncio_Semaphore_wake_up_next  # type: ignore[method-assign]
    if _orig.orig_asyncio_Barrier_cls is not None and _orig.orig_asyncio_Barrier_release is not None:
        _orig.orig_asyncio_Barrier_cls._release = _patched_asyncio_Barrier_release  # type: ignore[attr-defined]
    asyncio.queues.Queue._wakeup_next = _patched_asyncio_Queue_wakeup_next  # type: ignore[method-assign]
    if _orig.orig_asyncio_TaskGroup_cls is not None:
        if _orig.orig_asyncio_TaskGroup_create_task is not None:
            _orig.orig_asyncio_TaskGroup_cls.create_task = _patched_asyncio_TaskGroup_create_task  # type: ignore[attr-defined]
        if _orig.orig_asyncio_TaskGroup_abort is not None:
            _orig.orig_asyncio_TaskGroup_cls._abort = _patched_asyncio_TaskGroup_abort  # type: ignore[attr-defined]


def uninstall_patches() -> None:
    """Restore original stdlib primitives previously patched by install_patches()."""
    global _PATCHED
    if not _PATCHED:
        return
    _PATCHED = False

    # threading
    threading.Thread = _orig.orig_Thread  # type: ignore[misc]
    threading.Timer = _orig.orig_Timer  # type: ignore[misc]
    threading.Lock = _orig.orig_Lock  # type: ignore[misc]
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
    concurrent.futures._base.Future.__init__ = _orig.orig_Future_init  # type: ignore[method-assign]
    concurrent.futures._base.Future.__hash__ = _orig.orig_Future_hash  # type: ignore[method-assign]
    concurrent.futures._base.Future._invoke_callbacks = _orig.orig_Future_invoke_callbacks  # type: ignore[method-assign]
    concurrent.futures._base._AcquireFutures.__init__ = _orig.orig_AcquireFutures_init  # type: ignore[method-assign]
    if _orig.orig_cf_yield_finished_futures is not None:
        concurrent.futures._base._yield_finished_futures = _orig.orig_cf_yield_finished_futures  # type: ignore[attr-defined]
    concurrent.futures.wait = _orig.orig_cf_wait
    concurrent.futures._base.wait = _orig.orig_cf_base_wait

    # time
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

    # random
    random.Random.__init__ = _orig.orig_Random_init  # type: ignore[method-assign]
    random._inst = _orig.orig_random_inst  # type: ignore[attr-defined]
    for name, func in _orig.orig_random_funcs.items():
        setattr(random, name, func)

    # uuid, secrets, & os.urandom
    os.urandom = _orig.orig_os_urandom
    uuid.uuid4 = _orig.orig_uuid4
    secrets.token_bytes = _orig.orig_secrets_token_bytes
    secrets.token_hex = _orig.orig_secrets_token_hex
    secrets.token_urlsafe = _orig.orig_secrets_token_urlsafe
    secrets.randbelow = _orig.orig_secrets_randbelow
    secrets.choice = _orig.orig_secrets_choice

    # socket & subprocess
    socket.socket.__init__ = _orig.orig_socket_init  # type: ignore[method-assign]
    socket.socket.bind = _orig.orig_socket_bind  # type: ignore[method-assign]
    socket.socket.connect = _orig.orig_socket_connect  # type: ignore[method-assign]
    socket.socket.accept = _orig.orig_socket_accept  # type: ignore[method-assign]
    socket.socket.recv = _orig.orig_socket_recv  # type: ignore[method-assign]
    socket.socket.recv_into = _orig.orig_socket_recv_into  # type: ignore[method-assign]
    socket.create_connection = _orig.orig_create_connection  # type: ignore[assignment]
    subprocess.Popen = _orig.orig_Popen  # type: ignore[misc]

    # filesystem ordering & hermetic filesystem auditing
    os.listdir = _orig.orig_listdir  # type: ignore[assignment]
    os.scandir = _orig.orig_scandir  # type: ignore[assignment]
    builtins.open = _orig.orig_builtins_open  # type: ignore[assignment]
    io.open = _orig.orig_io_open  # type: ignore[assignment]
    os.open = _orig.orig_os_open  # type: ignore[assignment]
    os.remove = _orig.orig_os_remove  # type: ignore[assignment]
    os.unlink = _orig.orig_os_unlink  # type: ignore[assignment]
    os.rmdir = _orig.orig_os_rmdir  # type: ignore[assignment]
    os.mkdir = _orig.orig_os_mkdir  # type: ignore[assignment]
    os.makedirs = _orig.orig_os_makedirs  # type: ignore[assignment]
    os.rename = _orig.orig_os_rename  # type: ignore[assignment]
    os.replace = _orig.orig_os_replace  # type: ignore[assignment]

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
    asyncio.BaseEventLoop.create_task = _orig.orig_BaseEventLoop_create_task  # type: ignore[method-assign]
    if _orig.orig_asyncio_cancel_all_tasks is not None:
        asyncio.runners._cancel_all_tasks = _orig.orig_asyncio_cancel_all_tasks  # type: ignore[attr-defined]
    asyncio.wait_for = _orig.orig_asyncio_wait_for  # type: ignore[assignment]
    asyncio.tasks.wait_for = _orig.orig_asyncio_tasks_wait_for  # type: ignore[assignment]
    asyncio.locks.Lock._wake_up_first = _orig.orig_asyncio_Lock_wake_up_first  # type: ignore[method-assign]
    asyncio.locks.Event.set = _orig.orig_asyncio_Event_set  # type: ignore[method-assign]
    asyncio.locks.Condition._notify = _orig.orig_asyncio_Condition_notify  # type: ignore[method-assign]
    asyncio.locks.Condition.wait = _orig.orig_asyncio_Condition_wait  # type: ignore[method-assign]
    asyncio.locks.Semaphore._wake_up_next = _orig.orig_asyncio_Semaphore_wake_up_next  # type: ignore[method-assign]
    if _orig.orig_asyncio_Barrier_cls is not None and _orig.orig_asyncio_Barrier_release is not None:
        _orig.orig_asyncio_Barrier_cls._release = _orig.orig_asyncio_Barrier_release  # type: ignore[attr-defined]
    asyncio.queues.Queue._wakeup_next = _orig.orig_asyncio_Queue_wakeup_next  # type: ignore[method-assign]
    if _orig.orig_asyncio_TaskGroup_cls is not None:
        if _orig.orig_asyncio_TaskGroup_create_task is not None:
            _orig.orig_asyncio_TaskGroup_cls.create_task = _orig.orig_asyncio_TaskGroup_create_task  # type: ignore[attr-defined]
        if _orig.orig_asyncio_TaskGroup_abort is not None:
            _orig.orig_asyncio_TaskGroup_cls._abort = _orig.orig_asyncio_TaskGroup_abort  # type: ignore[attr-defined]


def is_patched() -> bool:
    return _PATCHED
